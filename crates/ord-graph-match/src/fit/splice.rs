//! Les raccords entre morceaux (§3) et le contournement des sens interdits (§4).
//!
//! Chaque suite de jambes est reprise en quatre passes : on repère les suites de jambes interdites, on en fait des
//! fenêtres, et chaque fenêtre est remplacée par le plus court chemin légal, au plus près de la ligne reçue.

use std::cell::RefCell;

use ord_graph::attrs::Access;
use rustc_hash::{FxHashMap, FxHashSet};

use super::geom::{push_leg, simplify, Anchor, Ctx, Leg, Stopped, Tag, Tags};
use super::route::{route, Found};
use super::viterbi::{Piece, Sample};
use super::{
    COST_FAR, COST_NEAR, COST_OUT_OF_VIEW, DETOUR_ADDED_M, DETOUR_DEVIATION_M, FOOT_MAX_FORBIDDEN_M,
    FOOT_MIN_ADDED_M, FOOT_RATIO, JOIN_BASE_M, JOIN_FACTOR, JOIN_STRAY_M, PASSES, SEARCH_CAP_BASE_M,
    SEARCH_CAP_FACTOR, TUBE_NEAR_M, TUBE_SIMPLIFY_M,
};
use crate::geo::{densify, dist, dist_to_polyline, P2};

/// Une suite de jambes continue, et les points appariés qu'elle couvre.
#[derive(Debug)]
pub(crate) struct Chain {
    pub legs: Vec<Leg>,
    pub s0: usize,
    pub s1: usize,
}

/// Coût d'une arête hors de la trace, pour un raccord : sa longueur, ×3 hors de la vue ; jamais un accès fermé.
fn outside_cost(ctx: &Ctx<'_>, e: u32) -> Option<f64> {
    let g = ctx.geom(e);
    if matches!(g.attrs.access(), Access::No | Access::Private) {
        return None;
    }
    Some(g.len * if ctx.view.keep(g.attrs) { 1.0 } else { COST_OUT_OF_VIEW })
}

/// Le raccord `f` ressemble-t-il à la portion reçue entre les points d'appariement `s0` et `s1` ? Il ne la remplace que
/// si elle n'est ni beaucoup plus longue (une boucle hors réseau qui revient près de son départ) ni loin de lui.
fn resembles(
    ctx: &Ctx<'_>,
    samples: &[Sample],
    a: Anchor,
    b: Anchor,
    f: &Found,
    s0: usize,
    s1: usize,
) -> bool {
    let received = samples[s1].s - samples[s0].s;
    if received > JOIN_FACTOR * f.len_m + JOIN_BASE_M {
        return false;
    }
    let mut pts: Vec<P2> = vec![ctx.anchor_xy(a)];
    for l in &f.legs {
        ctx.leg_points(l, &mut pts);
    }
    pts.push(ctx.anchor_xy(b));
    samples[s0..=s1].iter().all(|s| dist_to_polyline(s.p, &pts) <= JOIN_STRAY_M)
}

/// Relie les morceaux voisins par le plus court chemin légal quand il ne dépasse pas `1,5 × vol d'oiseau + 300 m` et
/// qu'il ressemble à la portion reçue entre eux ; sinon la portion reste telle que reçue (`off_network`).
pub(crate) fn join(ctx: &Ctx<'_>, pieces: Vec<Piece>, samples: &[Sample]) -> Result<Vec<Chain>, Stopped> {
    let mut chains: Vec<Chain> = Vec::new();
    for p in pieces {
        if let Some(c) = chains.last_mut() {
            let (a, b) = (ctx.exit_anchor(&c.legs[c.legs.len() - 1]), ctx.entry_anchor(&p.legs[0]));
            let crow = dist(ctx.anchor_xy(a), ctx.anchor_xy(b));
            let limit = JOIN_FACTOR * crow + JOIN_BASE_M;
            let cost = |e: u32, _rev: bool| outside_cost(ctx, e);
            if let Some(f) = route(ctx, a, b, &cost, limit * COST_OUT_OF_VIEW)? {
                if f.len_m <= limit && resembles(ctx, samples, a, b, &f, c.s1, p.s0) {
                    for l in f.legs.into_iter().chain(p.legs.iter().copied()) {
                        push_leg(&mut c.legs, l);
                    }
                    c.s1 = p.s1;
                    continue;
                }
            }
        }
        chains.push(Chain { legs: p.legs, s0: p.s0, s1: p.s1 });
    }
    Ok(chains)
}

/// La fenêtre autour de la suite interdite `[s, k)` : étendue de `margin` m de chaque côté, mais jamais au-delà d'un
/// demi-tour, et jamais en coupant une boucle (un nœud déjà vu) : un chemin qui remplacerait la fenêtre couperait le
/// demi-tour ou la boucle. Une boucle entamée par la marge est laissée tout entière hors de la fenêtre.
fn extend(ctx: &Ctx<'_>, legs: &[Leg], s: usize, k: usize, margin: f64) -> (usize, usize) {
    // Le nœud de la frontière `t` : l'entrée de la jambe `t`, ou la sortie de la dernière.
    let node = |t: usize| -> Option<u32> {
        let a = if t < legs.len() { ctx.entry_anchor(&legs[t]) } else { ctx.exit_anchor(&legs[t - 1]) };
        match a {
            Anchor::Node(n) => Some(n),
            Anchor::Pos { .. } => None,
        }
    };
    // Par nœud : la première et la dernière frontière de la fenêtre où il se trouve.
    let mut seen: FxHashMap<u32, (usize, usize)> = FxHashMap::default();
    for t in s..=k {
        if let Some(n) = node(t) {
            seen.entry(n).and_modify(|e| e.1 = t).or_insert((t, t));
        }
    }
    let (mut i, mut m) = (s, 0.0);
    while i > 0 && m < margin {
        if uturn(Some(&legs[i - 1]), Some(&legs[i])) {
            break;
        }
        if let Some(n) = node(i - 1) {
            if let Some(&(first, _)) = seen.get(&n) {
                i = first.min(s);
                break;
            }
            seen.insert(n, (i - 1, i - 1));
        }
        i -= 1;
        m += legs[i].len();
    }
    let (mut j, mut m) = (k, 0.0);
    while j < legs.len() && m < margin {
        if uturn(Some(&legs[j - 1]), Some(&legs[j])) {
            break;
        }
        if let Some(n) = node(j + 1) {
            if let Some(&(_, last)) = seen.get(&n) {
                j = last.max(k);
                break;
            }
            seen.insert(n, (j + 1, j + 1));
        }
        m += legs[j].len();
        j += 1;
    }
    (i, j)
}

/// Les quatre passes sur une suite de jambes.
pub(crate) fn splice(ctx: &Ctx<'_>, mut legs: Vec<Leg>, tags: &mut Tags) -> Result<Vec<Leg>, Stopped> {
    for (k, &(margin, cap)) in PASSES.iter().enumerate() {
        legs = pass(ctx, legs, margin, cap, k + 1 == PASSES.len(), tags)?;
    }
    Ok(legs)
}

struct Pass {
    cap_add: f64,
    last: bool,
}

fn pass(
    ctx: &Ctx<'_>,
    legs: Vec<Leg>,
    margin: f64,
    cap_add: f64,
    last: bool,
    tags: &mut Tags,
) -> Result<Vec<Leg>, Stopped> {
    let forb: Vec<bool> = legs.iter().map(|l| ctx.forbidden(l)).collect();
    // Fenêtres : chaque suite interdite, étendue de `margin` m de chaque côté (jambes entières), puis fusion.
    let mut wins: Vec<(usize, usize)> = Vec::new();
    let mut k = 0;
    while k < legs.len() {
        if !forb[k] {
            k += 1;
            continue;
        }
        let s = k;
        while k < legs.len() && forb[k] {
            k += 1;
        }
        let (i, j) = extend(ctx, &legs, s, k, margin);
        match wins.last_mut() {
            Some(w) if i <= w.1 => w.1 = w.1.max(j),
            _ => wins.push((i, j)),
        }
    }
    if wins.is_empty() {
        return Ok(legs);
    }
    let ps = Pass { cap_add, last };
    let mut out: Vec<Leg> = Vec::with_capacity(legs.len());
    let mut at = 0;
    for (i, j) in wins {
        for l in &legs[at..i] {
            push_leg(&mut out, *l);
        }
        at = j;
        let fixed = solve(ctx, &legs[i..j], out.last().copied(), legs.get(j).copied(), &ps, tags)?;
        for l in fixed {
            push_leg(&mut out, l);
        }
    }
    for l in &legs[at..] {
        push_leg(&mut out, *l);
    }
    Ok(out)
}

/// La ligne de la fenêtre simplifiée, et la mémoire des arêtes proches d'elle.
struct Tube {
    line: Vec<P2>,
    cache: RefCell<FxHashMap<u32, bool>>,
}

impl Tube {
    fn new(ctx: &Ctx<'_>, w: &[Leg]) -> Self {
        let mut pts: Vec<P2> = Vec::new();
        for l in w {
            ctx.leg_points(l, &mut pts);
        }
        pts.dedup();
        let line = simplify(&pts, TUBE_SIMPLIFY_M).into_iter().map(|i| pts[i]).collect();
        Self { line, cache: RefCell::new(FxHashMap::default()) }
    }

    /// Tous les points de l'arête sont à `TUBE_NEAR_M` ou moins de la fenêtre.
    fn near(&self, ctx: &Ctx<'_>, e: u32) -> bool {
        if let Some(b) = self.cache.borrow().get(&e) {
            return *b;
        }
        let b = ctx.geom(e).pts.iter().all(|p| dist_to_polyline(*p, &self.line) <= TUBE_NEAR_M);
        self.cache.borrow_mut().insert(e, b);
        b
    }
}

fn uturn(x: Option<&Leg>, y: Option<&Leg>) -> bool {
    matches!((x, y), (Some(x), Some(y)) if x.edge == y.edge && x.rev != y.rev)
}

fn same_anchor(a: Anchor, b: Anchor) -> bool {
    match (a, b) {
        (Anchor::Node(x), Anchor::Node(y)) => x == y,
        (Anchor::Pos { edge: e1, off: o1 }, Anchor::Pos { edge: e2, off: o2 }) => {
            e1 == e2 && (o1 - o2).abs() < 0.05
        }
        _ => false,
    }
}

/// Marque chaque suite de jambes interdites de la fenêtre (`make` donne la marque de l'identifiant).
fn mark_forbidden(ctx: &Ctx<'_>, w: &[Leg], tags: &mut Tags, added: f64, make: fn(u32) -> Tag) -> Vec<Leg> {
    let mut out = w.to_vec();
    let mut id: Option<u32> = None;
    for l in &mut out {
        if ctx.forbidden(l) {
            let i = *id.get_or_insert_with(|| tags.fresh(added));
            l.tag = make(i);
        } else {
            id = None;
        }
    }
    out
}

/// La fenêtre telle quelle : aux premières passes on la laisse pour la suivante ; à la dernière, sans chemin légal, un
/// passage de [`FOOT_MAX_FORBIDDEN_M`] au plus se fait à pied (sans détour à annoncer), un plus long est à contresens.
fn keep(ctx: &Ctx<'_>, w: &[Leg], ps: &Pass, tags: &mut Tags) -> Vec<Leg> {
    if ps.last {
        let forb_m: f64 = w.iter().filter(|l| ctx.forbidden(l)).map(Leg::len).sum();
        let make = if forb_m <= FOOT_MAX_FORBIDDEN_M { Tag::OnFoot } else { Tag::Wrong };
        mark_forbidden(ctx, w, tags, 0.0, make)
    } else {
        w.to_vec()
    }
}

/// Le nœud où couper une fenêtre fermée sur elle-même : le plus éloigné du début parmi ceux que ne touche aucune
/// jambe interdite ; son rang parmi les jambes.
fn cut_point(ctx: &Ctx<'_>, w: &[Leg]) -> Option<usize> {
    let origin = ctx.anchor_xy(ctx.entry_anchor(&w[0]));
    let mut best: Option<(f64, usize)> = None;
    for k in 1..w.len() {
        if ctx.forbidden(&w[k - 1]) || ctx.forbidden(&w[k]) {
            continue;
        }
        let a = ctx.exit_anchor(&w[k - 1]);
        if !matches!(a, Anchor::Node(_)) {
            continue;
        }
        let d = dist(origin, ctx.anchor_xy(a));
        if best.is_none_or(|b| d > b.0) {
            best = Some((d, k));
        }
    }
    best.map(|b| b.1)
}

fn solve(
    ctx: &Ctx<'_>,
    w: &[Leg],
    prev: Option<Leg>,
    next: Option<Leg>,
    ps: &Pass,
    tags: &mut Tags,
) -> Result<Vec<Leg>, Stopped> {
    let win_len: f64 = w.iter().map(Leg::len).sum();
    let forb_m: f64 = w.iter().filter(|l| ctx.forbidden(l)).map(Leg::len).sum();
    if forb_m == 0.0 {
        return Ok(w.to_vec());
    }
    let (src, dst) = (ctx.entry_anchor(&w[0]), ctx.exit_anchor(&w[w.len() - 1]));
    if same_anchor(src, dst) {
        // Fenêtre fermée sur elle-même : coupée en deux, sinon gardée.
        let Some(k) = cut_point(ctx, w) else { return Ok(keep(ctx, w, ps, tags)) };
        let mut left = solve(ctx, &w[..k], prev, Some(w[k]), ps, tags)?;
        let right = solve(ctx, &w[k..], left.last().copied().or(prev), next, ps, tags)?;
        for l in right {
            push_leg(&mut left, l);
        }
        return Ok(left);
    }
    let on: FxHashSet<(u32, bool)> = w.iter().map(|l| (l.edge, l.rev)).collect();
    let tube = Tube::new(ctx, w);
    let cost = |e: u32, rev: bool| -> Option<f64> {
        if on.contains(&(e, rev)) {
            return Some(ctx.geom(e).len);
        }
        let near = if tube.near(ctx, e) { COST_NEAR } else { COST_FAR };
        outside_cost(ctx, e).map(|c| c * near)
    };
    let cap = SEARCH_CAP_FACTOR * win_len + SEARCH_CAP_BASE_M;
    let Some(f) = route(ctx, src, dst, &cost, cap)? else { return Ok(keep(ctx, w, ps, tags)) };
    let added = f.len_m - win_len;
    let mut pts: Vec<P2> = Vec::new();
    for l in &f.legs {
        ctx.leg_points(l, &mut pts);
    }
    // Écart du chemin à la fenêtre (le chemin s'éloigne-t-il de la ligne ?) et de la fenêtre au chemin (le chemin
    // en coupe-t-il un morceau ?).
    let dev = pts.iter().map(|p| dist_to_polyline(*p, &tube.line)).fold(0.0, f64::max);
    let mut back_dev = 0.0f64;
    densify(&tube.line, (win_len / 300.0).max(10.0), |p| back_dev = back_dev.max(dist_to_polyline(p, &pts)));
    // Passage court au détour trop long : jamais accepté par une première passe, la dernière tranche avec sa marge.
    let foot = forb_m <= FOOT_MAX_FORBIDDEN_M && added > FOOT_MIN_ADDED_M && added > FOOT_RATIO * forb_m;
    if !ps.last {
        if foot
            || added > ps.cap_add
            || back_dev > DETOUR_DEVIATION_M
            || uturn(prev.as_ref(), f.legs.first())
            || uturn(f.legs.last(), next.as_ref())
        {
            return Ok(w.to_vec());
        }
    } else if foot {
        return Ok(mark_forbidden(ctx, w, tags, added, Tag::OnFoot));
    }
    // Un détour déjà marqué par une passe précédente et repris dans cette fenêtre : ses mètres s'ajoutent.
    let mut seen: Vec<u32> = Vec::new();
    for l in w {
        if let Tag::Detour(id) = l.tag {
            if !seen.contains(&id) {
                seen.push(id);
            }
        }
    }
    let inherited: f64 = seen.iter().map(|id| tags.added[*id as usize]).sum();
    let mut legs = f.legs;
    if added + inherited > DETOUR_ADDED_M
        || dev > DETOUR_DEVIATION_M
        || back_dev > DETOUR_DEVIATION_M
        || !seen.is_empty()
    {
        let id = tags.fresh(added + inherited);
        for l in &mut legs {
            l.tag = Tag::Detour(id);
        }
    }
    Ok(legs)
}
