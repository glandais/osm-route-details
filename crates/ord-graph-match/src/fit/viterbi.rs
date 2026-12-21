//! L'appariement de la ligne reçue au réseau : un Viterbi sur des positions (arête, abscisse), sens de circulation
//! **ignorés** (§2 de la note). Il rend des morceaux : des suites de jambes, entières sauf aux deux bouts.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rustc_hash::FxHashMap;

use super::geom::{push_leg, Ctx, Leg, Stopped, Tag, MIN_LEG_M};
use super::{
    BEAM, CANDIDATES_MAX, CANDIDATE_RADIUS_M, EMISSION_SIGMA_M, SPUR_NOISE_M, TRANSITION_CAP_BASE_M,
    TRANSITION_CAP_FACTOR, TRANSITION_SCALE_M,
};
use crate::geo::P2;
use crate::index::{Hit, Near};

/// Un point de la ligne simplifiée, au plus tous les 20 m : sa place, son abscisse sur la ligne simplifiée et le
/// segment de la ligne simplifiée où il se trouve.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sample {
    pub p: P2,
    pub s: f64,
    pub seg: usize,
}

/// Un morceau apparié : ses jambes, et les indices du premier et du dernier point apparié.
#[derive(Debug)]
pub(crate) struct Piece {
    pub legs: Vec<Leg>,
    pub s0: usize,
    pub s1: usize,
}

#[derive(Clone, Copy, Debug)]
struct Cand {
    e: u32,
    off: f64,
    d: f64,
}

/// Le réseau des seules arêtes candidates : voisinage par nœud, sans sens.
struct Net<'a, 'c> {
    ctx: &'a Ctx<'c>,
    adj: FxHashMap<u32, Vec<u32>>,
}

type Dists = FxHashMap<u32, f64>;
type Preds = FxHashMap<u32, (u32, u32)>;

impl Net<'_, '_> {
    /// Distances (sans sens) de la position `x` aux nœuds, jusqu'à `cap` m ; prédécesseurs (nœud, arête).
    fn from(&self, x: Cand, cap: f64, best: &mut Dists, pred: &mut Preds) {
        best.clear();
        pred.clear();
        let g = self.ctx.geom(x.e);
        let mut heap: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::new();
        for (n, c) in [(g.a, x.off), (g.b, g.len - x.off)] {
            if best.get(&n).is_none_or(|b| c < *b) {
                best.insert(n, c);
                heap.push(Reverse(((c * 100.0) as u64, n)));
            }
        }
        while let Some(Reverse((k, u))) = heap.pop() {
            let cu = best[&u];
            if (cu * 100.0) as u64 != k {
                continue;
            }
            if cu > cap {
                break;
            }
            for &e in self.adj.get(&u).map_or(&[][..], |v| v) {
                let eg = self.ctx.geom(e);
                let v = if eg.a == u { eg.b } else { eg.a };
                let nc = cu + eg.len;
                if nc <= cap && best.get(&v).is_none_or(|b| nc < *b) {
                    best.insert(v, nc);
                    pred.insert(v, (u, e));
                    heap.push(Reverse(((nc * 100.0) as u64, v)));
                }
            }
        }
    }

    /// Distance de `x` à `y` d'après les distances de `x`, et le nœud d'entrée sur l'arête de `y` (`None` : même arête).
    fn to(&self, best: &Dists, x: Cand, y: Cand) -> Option<(f64, Option<u32>)> {
        let g = self.ctx.geom(y.e);
        let mut r: Option<(f64, Option<u32>)> = (x.e == y.e).then(|| ((x.off - y.off).abs(), None));
        for (n, c) in [(g.a, y.off), (g.b, g.len - y.off)] {
            if let Some(b) = best.get(&n) {
                if r.is_none_or(|q| b + c < q.0 - 1e-6) {
                    r = Some((b + c, Some(n)));
                }
            }
        }
        r
    }
}

/// Un passage sur une arête : par où on y entre et on en sort, et les abscisses successives des points appariés (dans
/// le repère de l'arête, de `a` vers `b`) : c'est là que se lisent les demi-tours au milieu d'une arête.
#[derive(Clone, Debug)]
struct Visit {
    edge: u32,
    entry: Option<u32>,
    exit: Option<u32>,
    offs: Vec<f64>,
    /// Arête prise entière en chemin (entre deux positions).
    full: Option<bool>,
}

pub(crate) fn run(ctx: &Ctx<'_>, idx: &dyn Near, samples: &[Sample]) -> Result<Vec<Piece>, Stopped> {
    let n = samples.len();
    let sigma = EMISSION_SIGMA_M;
    let em = |c: &Cand| (c.d / sigma).powi(2) / 2.0;
    // Candidats de chaque point.
    let mut cands: Vec<Vec<Cand>> = Vec::with_capacity(n);
    let mut hits: Vec<Hit> = Vec::new();
    let mut known: Vec<u32> = Vec::new();
    for s in samples {
        if ctx.stopped() {
            return Err(Stopped);
        }
        hits.clear();
        let (lat, lon) = ctx.fr.latlon(s.p);
        idx.near(lat, lon, CANDIDATE_RADIUS_M, &mut hits);
        let mut ids: Vec<u32> = hits.iter().map(|h| h.edge).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut cs: Vec<Cand> = ids
            .iter()
            .map(|&e| {
                let (d, off) = ctx.geom(e).project(s.p);
                Cand { e, off, d }
            })
            .filter(|c| c.d <= CANDIDATE_RADIUS_M + 0.1)
            .collect();
        cs.sort_by(|x, y| x.d.total_cmp(&y.d).then(x.e.cmp(&y.e)));
        cs.truncate(CANDIDATES_MAX);
        known.extend(cs.iter().map(|c| c.e));
        cands.push(cs);
    }
    known.sort_unstable();
    known.dedup();
    let mut adj: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    for &e in &known {
        let g = ctx.geom(e);
        adj.entry(g.a).or_default().push(e);
        if g.b != g.a {
            adj.entry(g.b).or_default().push(e);
        }
    }
    let net = Net { ctx, adj };
    let (mut best, mut pred): (Dists, Preds) = (FxHashMap::default(), FxHashMap::default());
    let mut pieces = Vec::new();
    let mut i = 0;
    while i < n {
        if cands[i].is_empty() {
            i += 1;
            continue;
        }
        let start = i;
        let mut cost: Vec<f64> = cands[i].iter().map(em).collect();
        let mut backs: Vec<Vec<u8>> = Vec::new();
        while i + 1 < n && !cands[i + 1].is_empty() {
            if ctx.stopped() {
                return Err(Stopped);
            }
            let ds = samples[i + 1].s - samples[i].s;
            let cap = TRANSITION_CAP_FACTOR * ds + TRANSITION_CAP_BASE_M;
            let mut nc = vec![f64::INFINITY; cands[i + 1].len()];
            let mut bk = vec![0u8; nc.len()];
            let lo = cost.iter().copied().fold(f64::INFINITY, f64::min);
            for (x, cx) in cands[i].iter().enumerate() {
                if !cost[x].is_finite() || cost[x] > lo + BEAM {
                    continue;
                }
                net.from(*cx, cap, &mut best, &mut pred);
                for (y, cy) in cands[i + 1].iter().enumerate() {
                    if let Some((d, _)) = net.to(&best, *cx, *cy) {
                        let c = cost[x] + (d - ds).abs() / TRANSITION_SCALE_M + em(cy);
                        if c < nc[y] {
                            nc[y] = c;
                            bk[y] = x as u8;
                        }
                    }
                }
            }
            if nc.iter().all(|c| !c.is_finite()) {
                break;
            }
            cost = nc;
            backs.push(bk);
            i += 1;
        }
        // Remontée.
        let mut y = (0..cost.len()).min_by(|a, b| cost[*a].total_cmp(&cost[*b])).unwrap_or(0);
        let mut seq = vec![cands[i][y]];
        for k in (1..=backs.len()).rev() {
            y = usize::from(backs[k - 1][y]);
            seq.push(cands[start + k - 1][y]);
        }
        seq.reverse();
        for legs in build_legs(ctx, &net, samples, start, &seq) {
            if !legs.is_empty() {
                pieces.push(Piece { legs, s0: start, s1: i });
            }
        }
        i += 1;
    }
    Ok(pieces)
}

/// Des positions successives aux jambes : par arête, entrée et sortie, avec les allers-retours de moins de
/// [`SPUR_NOISE_M`] écartés. Une remontée qui sauterait coupe le morceau (jamais observé : la continuité est celle du
/// réseau des candidats).
fn build_legs(
    ctx: &Ctx<'_>,
    net: &Net<'_, '_>,
    samples: &[Sample],
    start: usize,
    seq: &[Cand],
) -> Vec<Vec<Leg>> {
    let mut visits: Vec<Visit> = Vec::new();
    let mut cur = Visit { edge: seq[0].e, entry: None, exit: None, offs: vec![seq[0].off], full: None };
    let (mut best, mut pred): (Dists, Preds) = (FxHashMap::default(), FxHashMap::default());
    let mut cut = Vec::new();
    for (k, w) in seq.windows(2).enumerate() {
        let (x, z) = (w[0], w[1]);
        let ds = samples[start + k + 1].s - samples[start + k].s;
        net.from(x, TRANSITION_CAP_FACTOR * ds + TRANSITION_CAP_BASE_M, &mut best, &mut pred);
        let Some((_, via)) = net.to(&best, x, z) else {
            // Rupture inattendue : le morceau s'arrête ici, un autre commence.
            visits.push(cur);
            cut.push(std::mem::take(&mut visits));
            cur = Visit { edge: z.e, entry: None, exit: None, offs: vec![z.off], full: None };
            continue;
        };
        match via {
            None => cur.offs.push(z.off),
            Some(nd) => {
                let mut path: Vec<(u32, u32, u32)> = Vec::new();
                let mut u = nd;
                while let Some(&(q, e)) = pred.get(&u) {
                    path.push((q, e, u));
                    u = q;
                }
                path.reverse();
                cur.exit = Some(u);
                visits.push(cur);
                for (q, e, v) in path {
                    let g = ctx.geom(e);
                    visits.push(Visit {
                        edge: e,
                        entry: Some(q),
                        exit: Some(v),
                        offs: Vec::new(),
                        full: Some(g.b == q && g.a == v && g.a != g.b),
                    });
                }
                cur = Visit { edge: z.e, entry: Some(nd), exit: None, offs: vec![z.off], full: None };
            }
        }
    }
    visits.push(cur);
    cut.push(visits);
    cut.into_iter().map(|vs| visits_to_legs(ctx, &vs)).collect()
}

/// Les abscisses successives d'un passage, sans les demi-tours de moins de [`SPUR_NOISE_M`] : un point n'est gardé que
/// s'il est au bout d'un sens de marche, et un aller-retour dont la partie repassée fait moins que cela disparaît.
fn despur(offs: &[f64]) -> Vec<f64> {
    let mut v: Vec<f64> = Vec::with_capacity(offs.len());
    for &o in offs {
        if v.last().is_none_or(|l| (o - l).abs() > MIN_LEG_M) {
            v.push(o);
        }
    }
    loop {
        // Les sommets : les bouts et les points où le sens change.
        let mut keep: Vec<f64> = Vec::with_capacity(v.len());
        for (k, &o) in v.iter().enumerate() {
            let turn = k == 0 || k + 1 == v.len() || (o - v[k - 1]).signum() != (v[k + 1] - o).signum();
            if turn {
                keep.push(o);
            }
        }
        // Le premier demi-tour trop court est retiré, puis on recommence : il peut en faire apparaître ou disparaître.
        let spur = (1..keep.len().saturating_sub(1))
            .find(|&k| (keep[k] - keep[k - 1]).abs().min((keep[k + 1] - keep[k]).abs()) < SPUR_NOISE_M);
        match spur {
            Some(k) => {
                keep.remove(k);
                v = keep;
            }
            None => return keep,
        }
    }
}

fn visits_to_legs(ctx: &Ctx<'_>, visits: &[Visit]) -> Vec<Leg> {
    let mut legs: Vec<Leg> = Vec::new();
    for v in visits {
        let g = ctx.geom(v.edge);
        if let Some(rev) = v.full {
            push_leg(&mut legs, Leg { edge: v.edge, rev, lo: 0.0, hi: g.len, tag: Tag::None });
            continue;
        }
        if let (Some(en), Some(_)) = (v.entry, v.exit) {
            if g.a == g.b {
                // Boucle sur un nœud : le sens ne s'y lit pas, on la prend entière.
                push_leg(&mut legs, Leg { edge: v.edge, rev: en != g.a, lo: 0.0, hi: g.len, tag: Tag::None });
                continue;
            }
        }
        // Entrée et sortie par le bord de l'arête : leurs abscisses encadrent celles des points appariés.
        let mut offs: Vec<f64> = Vec::with_capacity(v.offs.len() + 2);
        if let Some(en) = v.entry {
            offs.push(if en == g.a { 0.0 } else { g.len });
        }
        offs.extend_from_slice(&v.offs);
        if let Some(ex) = v.exit {
            offs.push(if ex == g.b { g.len } else { 0.0 });
        }
        for w in despur(&offs).windows(2) {
            push_leg(
                &mut legs,
                Leg {
                    edge: v.edge,
                    rev: w[1] < w[0],
                    lo: w[0].min(w[1]),
                    hi: w[0].max(w[1]),
                    tag: Tag::None,
                },
            );
        }
    }
    legs
}
