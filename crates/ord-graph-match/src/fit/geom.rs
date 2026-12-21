//! Les briques communes de l'ajustement : le contexte (graphe, repère plan, cache de géométries), les jambes (une arête
//! parcourue sur une portion de sa longueur), les ancres (un nœud ou une position au milieu d'une arête) et la
//! simplification de Douglas-Peucker.

use std::cell::RefCell;
use std::rc::Rc;

use ord_graph::attrs::Attrs;
use ord_graph::mmap::MappedGraph;
use ord_graph::view::ViewKind;
use rustc_hash::FxHashMap;

use crate::geo::{dist, seg_project, Frame, P2};
use crate::index::edge_points_e7;

/// Une position à moins de cela d'un bout d'arête est ce bout (un nœud), m.
pub(crate) const NODE_EPS_M: f64 = 0.05;
/// Une jambe plus courte que cela est écartée, m.
pub(crate) const MIN_LEG_M: f64 = 0.01;

/// L'appelant a demandé l'arrêt.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stopped;

/// Ce qu'une jambe porte pour les drapeaux : l'identifiant renvoie à la table des mètres ajoutés ([`Tags`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Tag {
    None,
    Detour(u32),
    OnFoot(u32),
    Wrong(u32),
}

/// Mètres ajoutés de chaque marque posée (un identifiant par marque).
#[derive(Debug, Default)]
pub(crate) struct Tags {
    pub added: Vec<f64>,
}

impl Tags {
    pub fn fresh(&mut self, added: f64) -> u32 {
        self.added.push(added);
        (self.added.len() - 1) as u32
    }
}

/// Une arête de base parcourue sur `[lo, hi]` mètres (abscisse de `a` vers `b`), de `b` vers `a` si `rev`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Leg {
    pub edge: u32,
    pub rev: bool,
    pub lo: f64,
    pub hi: f64,
    pub tag: Tag,
}

impl Leg {
    pub fn len(&self) -> f64 {
        self.hi - self.lo
    }
    pub fn entry_off(&self) -> f64 {
        if self.rev {
            self.hi
        } else {
            self.lo
        }
    }
    pub fn exit_off(&self) -> f64 {
        if self.rev {
            self.lo
        } else {
            self.hi
        }
    }
}

/// Ajoute une jambe en fusionnant avec la précédente quand elles se prolongent (même arête, même sens, même marque).
pub(crate) fn push_leg(out: &mut Vec<Leg>, leg: Leg) {
    if leg.len() < MIN_LEG_M {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.edge == leg.edge
            && last.rev == leg.rev
            && last.tag == leg.tag
            && (last.exit_off() - leg.entry_off()).abs() < NODE_EPS_M
        {
            if leg.rev {
                last.lo = leg.lo;
            } else {
                last.hi = leg.hi;
            }
            return;
        }
    }
    out.push(leg);
}

/// Un bout de jambe : un nœud, ou une position au milieu d'une arête.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Anchor {
    Node(u32),
    Pos { edge: u32, off: f64 },
}

/// Une arête de base : ses extrémités, ses points dans le repère plan, leurs abscisses (mises à l'échelle de la
/// longueur du graphe), sa longueur et ses attributs.
#[derive(Debug)]
pub(crate) struct EdgeGeom {
    pub a: u32,
    pub b: u32,
    pub pts: Vec<P2>,
    pub cum: Vec<f64>,
    pub len: f64,
    pub attrs: Attrs,
}

impl EdgeGeom {
    /// Le sens est-il ouvert aux vélos ? `rev` : de `b` vers `a`.
    pub fn open(&self, rev: bool) -> bool {
        if rev {
            self.attrs.bwd_ok()
        } else {
            self.attrs.fwd_ok()
        }
    }

    /// Le point à l'abscisse `off`.
    pub fn at(&self, off: f64) -> P2 {
        let n = self.pts.len();
        if n == 1 || off <= 0.0 {
            return self.pts[0];
        }
        if off >= self.len {
            return self.pts[n - 1];
        }
        let k = self.cum.partition_point(|c| *c < off).clamp(1, n - 1);
        let (c0, c1) = (self.cum[k - 1], self.cum[k]);
        let t = if c1 > c0 { (off - c0) / (c1 - c0) } else { 0.0 };
        let (p, q) = (self.pts[k - 1], self.pts[k]);
        [p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t]
    }

    /// Distance d'un point à l'arête, et abscisse du pied.
    pub fn project(&self, p: P2) -> (f64, f64) {
        let mut best = (f64::INFINITY, 0.0);
        for i in 1..self.pts.len() {
            let (d, t) = seg_project(p, self.pts[i - 1], self.pts[i]);
            if d < best.0 {
                let span = self.cum[i] - self.cum[i - 1];
                let raw = dist(self.pts[i - 1], self.pts[i]);
                let off = self.cum[i - 1] + if raw > 0.0 { t * span / raw } else { 0.0 };
                best = (d, off);
            }
        }
        best
    }

    /// Points de la portion `[lo, hi]`, dans le sens de la marche.
    pub fn points_between(&self, lo: f64, hi: f64, rev: bool, out: &mut Vec<P2>) {
        let start = out.len();
        out.push(self.at(lo));
        for (p, c) in self.pts.iter().zip(&self.cum) {
            if *c > lo + MIN_LEG_M && *c < hi - MIN_LEG_M {
                out.push(*p);
            }
        }
        out.push(self.at(hi));
        if rev {
            out[start..].reverse();
        }
    }
}

/// Le contexte d'un ajustement.
pub(crate) struct Ctx<'a> {
    pub gf: &'a MappedGraph,
    pub view: ViewKind,
    pub fr: Frame,
    stop: &'a dyn Fn() -> bool,
    geoms: RefCell<FxHashMap<u32, Rc<EdgeGeom>>>,
}

impl<'a> Ctx<'a> {
    pub fn new(gf: &'a MappedGraph, view: ViewKind, fr: Frame, stop: &'a dyn Fn() -> bool) -> Self {
        Self { gf, view, fr, stop, geoms: RefCell::new(FxHashMap::default()) }
    }

    pub fn stopped(&self) -> bool {
        (self.stop)()
    }

    pub fn geom(&self, e: u32) -> Rc<EdgeGeom> {
        if let Some(g) = self.geoms.borrow().get(&e) {
            return Rc::clone(g);
        }
        let pts: Vec<P2> = edge_points_e7(self.gf, e).iter().map(|q| self.fr.xy_e7(q.0, q.1)).collect();
        let mut cum = vec![0.0];
        for w in pts.windows(2) {
            cum.push(cum[cum.len() - 1] + dist(w[0], w[1]));
        }
        let raw = cum[cum.len() - 1];
        let ev = self.gf.edge(e);
        let len = f64::from(ev.len_dm) / 10.0;
        let scale = if raw > 0.0 { len / raw } else { 0.0 };
        for c in &mut cum {
            *c *= scale;
        }
        let (a, b) = self.gf.edge_ends(e);
        let g = Rc::new(EdgeGeom { a, b, pts, cum, len, attrs: ev.attrs });
        self.geoms.borrow_mut().insert(e, Rc::clone(&g));
        g
    }

    pub fn node_xy(&self, n: u32) -> P2 {
        let p = self.gf.node_pos(n);
        self.fr.xy_e7(p.0, p.1)
    }

    pub fn anchor_xy(&self, a: Anchor) -> P2 {
        match a {
            Anchor::Node(n) => self.node_xy(n),
            Anchor::Pos { edge, off } => self.geom(edge).at(off),
        }
    }

    /// Ancre à l'entrée d'une jambe : le nœud si elle y commence, sinon une position.
    pub fn entry_anchor(&self, l: &Leg) -> Anchor {
        self.anchor_of(l.edge, l.entry_off())
    }

    pub fn exit_anchor(&self, l: &Leg) -> Anchor {
        self.anchor_of(l.edge, l.exit_off())
    }

    pub fn anchor_of(&self, edge: u32, off: f64) -> Anchor {
        let g = self.geom(edge);
        if off <= NODE_EPS_M {
            Anchor::Node(g.a)
        } else if off >= g.len - NODE_EPS_M {
            Anchor::Node(g.b)
        } else {
            Anchor::Pos { edge, off }
        }
    }

    /// La jambe est-elle contre un sens interdit aux vélos ?
    pub fn forbidden(&self, l: &Leg) -> bool {
        !self.geom(l.edge).open(l.rev)
    }

    /// Points de la jambe, dans le sens de la marche.
    pub fn leg_points(&self, l: &Leg, out: &mut Vec<P2>) {
        self.geom(l.edge).points_between(l.lo, l.hi, l.rev, out);
    }
}

impl std::fmt::Debug for Ctx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx").finish_non_exhaustive()
    }
}

/// Douglas-Peucker : les indices des points gardés (les deux bouts toujours), à `tol` mètres près.
pub(crate) fn simplify(p: &[P2], tol: f64) -> Vec<usize> {
    if p.len() <= 2 {
        return (0..p.len()).collect();
    }
    let mut keep = vec![false; p.len()];
    keep[0] = true;
    keep[p.len() - 1] = true;
    let mut st = vec![(0, p.len() - 1)];
    while let Some((a, b)) = st.pop() {
        let (mut m, mut k) = (tol, 0);
        for i in a + 1..b {
            let d = seg_project(p[i], p[a], p[b]).0;
            if d > m {
                m = d;
                k = i;
            }
        }
        if k > 0 {
            keep[k] = true;
            st.push((a, k));
            st.push((k, b));
        }
    }
    (0..p.len()).filter(|i| keep[*i]).collect()
}
