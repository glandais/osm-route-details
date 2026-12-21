//! Le plus court chemin légal entre deux ancres (nœud ou position au milieu d'une arête), sens ouverts seulement.
//!
//! Déterministe : le tas départage les coûts égaux par l'identifiant du nœud, les tables ne sont jamais parcourues.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use rustc_hash::FxHashMap;

use super::geom::{push_leg, Anchor, Ctx, Leg, Stopped, Tag};
use super::STOP_EVERY_NODES;

/// Coût total ordonné (jamais NaN) pour le tas.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Key(f64);
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Key {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.total_cmp(&o.0)
    }
}

/// D'où un nœud a été atteint.
#[derive(Clone, Copy, Debug)]
enum Pred {
    /// Sorti d'une position : arête, abscisse, sens pris.
    Source(Option<(u32, f64, bool)>),
    /// Atteint depuis un nœud par une arête dans un sens.
    Via { from: u32, edge: u32, rev: bool },
}

/// Un but : coût restant depuis le nœud, et la position à rejoindre (arête, abscisse, sens pris).
type Target = (f64, Option<(u32, f64, bool)>);

type Heap = BinaryHeap<Reverse<(Key, u32)>>;

/// Retient `c` pour le nœud `n` s'il améliore ce qu'on a.
fn relax(
    dist: &mut FxHashMap<u32, f64>,
    pred: &mut FxHashMap<u32, Pred>,
    heap: &mut Heap,
    n: u32,
    c: f64,
    p: Pred,
) {
    if dist.get(&n).is_none_or(|d| c < *d - 1e-9) {
        dist.insert(n, c);
        pred.insert(n, p);
        heap.push(Reverse((Key(c), n)));
    }
}

/// Un chemin trouvé : ses jambes (partielles aux bouts qui sont des positions) et sa longueur, m.
#[derive(Debug)]
pub(crate) struct Found {
    pub legs: Vec<Leg>,
    pub len_m: f64,
}

/// `cost(arête, sens)` : le coût de l'arête dans ce sens, ou `None` si elle est interdite. Les arêtes de sens fermé
/// sont refusées par la recherche elle-même. `cap` borne le coût total.
pub(crate) fn route(
    ctx: &Ctx<'_>,
    from: Anchor,
    to: Anchor,
    cost: &dyn Fn(u32, bool) -> Option<f64>,
    cap: f64,
) -> Result<Option<Found>, Stopped> {
    let mut dist: FxHashMap<u32, f64> = FxHashMap::default();
    let mut pred: FxHashMap<u32, Pred> = FxHashMap::default();
    let mut heap: Heap = BinaryHeap::new();
    // Sources : un nœud, ou les sorties légales d'une position.
    match from {
        Anchor::Node(n) => relax(&mut dist, &mut pred, &mut heap, n, 0.0, Pred::Source(None)),
        Anchor::Pos { edge, off } => {
            let g = ctx.geom(edge);
            if g.open(false) {
                relax(
                    &mut dist,
                    &mut pred,
                    &mut heap,
                    g.b,
                    g.len - off,
                    Pred::Source(Some((edge, off, false))),
                );
            }
            if g.open(true) {
                relax(&mut dist, &mut pred, &mut heap, g.a, off, Pred::Source(Some((edge, off, true))));
            }
        }
    }
    // Buts : un nœud, ou les entrées légales d'une position (nœud, coût restant, arête, abscisse, sens pris).
    let mut targets: FxHashMap<u32, Target> = FxHashMap::default();
    match to {
        Anchor::Node(n) => {
            targets.insert(n, (0.0, None));
        }
        Anchor::Pos { edge, off } => {
            let g = ctx.geom(edge);
            if g.open(false) {
                targets.insert(g.a, (off, Some((edge, off, false))));
            }
            if g.open(true) {
                let c = g.len - off;
                if targets.get(&g.b).is_none_or(|t| c < t.0) {
                    targets.insert(g.b, (c, Some((edge, off, true))));
                }
            }
        }
    }
    // Les deux positions sur la même arête : directement, si le sens est ouvert.
    let mut best: Option<(f64, Option<u32>)> = None;
    if let (Anchor::Pos { edge: e1, off: o1 }, Anchor::Pos { edge: e2, off: o2 }) = (from, to) {
        if e1 == e2 {
            let g = ctx.geom(e1);
            if (o2 >= o1 && g.open(false)) || (o2 <= o1 && g.open(true)) {
                best = Some(((o2 - o1).abs(), None));
            }
        }
    }
    let mut popped = 0usize;
    while let Some(Reverse((Key(c), u))) = heap.pop() {
        if dist.get(&u).is_some_and(|d| *d < c - 1e-9) {
            continue;
        }
        if best.is_some_and(|b| c >= b.0) || c > cap {
            break;
        }
        popped += 1;
        if popped.is_multiple_of(STOP_EVERY_NODES) && ctx.stopped() {
            return Err(Stopped);
        }
        if let Some(t) = targets.get(&u) {
            let total = c + t.0;
            if best.is_none_or(|b| total < b.0) {
                best = Some((total, Some(u)));
            }
        }
        let ci = ctx.gf.node_cell(u);
        let cell = ctx.gf.cell(ci);
        let first = ctx.gf.cell_info(ci).first_node;
        for d in cell.out((u - first) as usize) {
            let (e, rev) = (d.edge_id(), !d.forward());
            if !ctx.geom(e).open(rev) {
                continue;
            }
            let Some(k) = cost(e, rev) else { continue };
            let nc = c + k;
            if nc <= cap {
                relax(&mut dist, &mut pred, &mut heap, d.target(), nc, Pred::Via { from: u, edge: e, rev });
            }
        }
    }
    let Some((_, end)) = best else { return Ok(None) };
    let mut legs: Vec<Leg> = Vec::new();
    let Some(end) = end else {
        // Directement sur la même arête.
        let (Anchor::Pos { edge, off: o1 }, Anchor::Pos { off: o2, .. }) = (from, to) else {
            return Ok(None);
        };
        push_leg(&mut legs, Leg { edge, rev: o2 < o1, lo: o1.min(o2), hi: o1.max(o2), tag: Tag::None });
        let len_m = legs.iter().map(Leg::len).sum();
        return Ok(Some(Found { legs, len_m }));
    };
    // Remontée des prédécesseurs : de la fin vers la source.
    let mut back: Vec<Leg> = Vec::new();
    let mut n = end;
    let source = loop {
        match pred[&n] {
            Pred::Source(s) => break s,
            Pred::Via { from, edge, rev } => {
                let len = ctx.geom(edge).len;
                back.push(Leg { edge, rev, lo: 0.0, hi: len, tag: Tag::None });
                n = from;
            }
        }
    };
    back.reverse();
    if let Some((edge, off, rev)) = source {
        let len = ctx.geom(edge).len;
        let (lo, hi) = if rev { (0.0, off) } else { (off, len) };
        push_leg(&mut legs, Leg { edge, rev, lo, hi, tag: Tag::None });
    }
    for l in back {
        push_leg(&mut legs, l);
    }
    if let Some((edge, off, rev)) = targets[&end].1 {
        let len = ctx.geom(edge).len;
        let (lo, hi) = if rev { (off, len) } else { (0.0, off) };
        push_leg(&mut legs, Leg { edge, rev, lo, hi, tag: Tag::None });
    }
    let len_m = legs.iter().map(Leg::len).sum();
    Ok(Some(Found { legs, len_m }))
}
