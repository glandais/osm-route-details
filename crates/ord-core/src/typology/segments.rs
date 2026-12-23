//! Segments homogènes du contrat (T03 §8). Les verdicts de `reconcile` fixent la source d'un
//! ouvrage : au MVP, tout ouvrage est `osm` ; un verdict `osm_heuristic` (V1) change seulement la
//! source sur sa plage.

use ord_domain::route::PreparedRoute;

use super::graph::{ClassId, EdgeClass, LineId};
use super::{RunMatch, StructureKind, TypedRun};
use crate::classification::{
    Classified, RoadClass, StructureClass, StructureSource, StructureVerdict, SurfaceClass, SurfaceDetail,
    SurfaceSource, WayKind,
};

/// Pourquoi un segment n'est pas apparié (api 1.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmatchedReason {
    /// Route fermée au vélo suivie (état « hors graphe »).
    ClosedToBicycles,
    /// Pas de rue du graphe vélo à portée (voie absente des tuiles, trace aberrante).
    OffNetwork,
    /// Pas de donnée : tuile absente de l'emprise ou en panne.
    NoData,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TypedSegment {
    pub from_m: f64,
    pub to_m: f64,
    pub from_index: u32,
    pub to_index: u32,
    pub structure: StructureClass,
    pub structure_source: Option<StructureSource>,
    pub surface_class: SurfaceClass,
    pub surface_source: SurfaceSource,
    /// Revêtement fin (api 1.6), coupe aussi les segments.
    pub surface_detail: Option<SurfaceDetail>,
    pub way_kind: WayKind,
    /// Classe de la route (api 1.20). Coupe aussi les segments, mais **après** tout le reste
    /// ([`split_road_classes`]) : elle n'entre pas dans la clé de fusion.
    pub road_class: Option<RoadClass>,
    pub matched: bool,
    /// Route fermée au vélo suivie (état « hors graphe », T03 §5.3) : `matched = false`, mais
    /// `structure`, revêtement et `way_kind` de cette route ; avertissement `bicycle_forbidden`.
    pub off_graph: bool,
    /// Seulement si `matched = false` ; coupe aussi les segments (api 1.7).
    pub unmatched_reason: Option<UnmatchedReason>,
    /// Élément d'ouvrage (deux ponts contigus restent deux segments).
    pub element: Option<LineId>,
    /// Classe du premier tronçon (attributs bruts de `debug`).
    pub class: Option<ClassId>,
}

impl TypedSegment {
    pub fn len(&self) -> f64 {
        self.to_m - self.from_m
    }

    pub fn is_empty(&self) -> bool {
        self.len() <= 0.0
    }

    fn same_key(&self, o: &Self) -> bool {
        (
            self.structure,
            self.structure_source,
            self.surface_class,
            self.surface_source,
            self.surface_detail,
            self.way_kind,
            self.matched,
            self.off_graph,
            self.unmatched_reason,
            self.element,
        ) == (
            o.structure,
            o.structure_source,
            o.surface_class,
            o.surface_source,
            o.surface_detail,
            o.way_kind,
            o.matched,
            o.off_graph,
            o.unmatched_reason,
            o.element,
        )
    }

    /// Tronçon au sol apparié : seul cas absorbable, et seul voisin qui absorbe.
    fn ground_matched(&self) -> bool {
        self.matched && self.structure == StructureClass::Ground
    }
}

fn merge(segs: Vec<TypedSegment>) -> Vec<TypedSegment> {
    let mut out: Vec<TypedSegment> = Vec::with_capacity(segs.len());
    for s in segs {
        match out.last_mut() {
            Some(last) if last.same_key(&s) => last.to_m = s.to_m,
            _ => out.push(s),
        }
    }
    out
}

/// Portion du parcours et la classe de sa route (`None` : pas une route).
#[derive(Clone, Copy, Debug, PartialEq)]
struct RoadPiece {
    from_m: f64,
    to_m: f64,
    class: Option<RoadClass>,
}

impl RoadPiece {
    fn len(&self) -> f64 {
        self.to_m - self.from_m
    }
}

fn merge_roads(pieces: &mut Vec<RoadPiece>) {
    pieces.dedup_by(|next, last| {
        let same = last.class == next.class;
        if same {
            last.to_m = next.to_m;
        }
        same
    });
}

/// Coupe les segments de route aux changements de classe (api 1.20), en dernier : recoller les
/// segments qui ne diffèrent que par `road_class` redonne exactement ceux d'avant, donc ni le
/// revêtement ni les ouvrages ne dépendent de ce découpage. Un ouvrage n'est jamais coupé. Une portion de moins de
/// `min_segment_m`, ou qui n'est pas une route (voie courte absorbée par le segment), prend la
/// classe de sa voisine la plus longue. `roads` est trié et couvre tout le parcours.
fn split_road_classes(segs: Vec<TypedSegment>, roads: &[RoadPiece], min_segment_m: f64) -> Vec<TypedSegment> {
    let mut out = Vec::with_capacity(segs.len());
    for mut s in segs {
        if !matches!(s.way_kind, WayKind::MajorRoad | WayKind::MinorRoad) {
            s.road_class = None;
            out.push(s);
            continue;
        }
        let first = roads.partition_point(|r| r.to_m <= s.from_m);
        let mut pieces: Vec<RoadPiece> = roads[first..]
            .iter()
            .take_while(|r| r.from_m < s.to_m)
            .map(|r| RoadPiece { from_m: r.from_m.max(s.from_m), to_m: r.to_m.min(s.to_m), ..*r })
            .collect();
        merge_roads(&mut pieces);
        while pieces.len() > 1 {
            let weak = (0..pieces.len())
                .filter(|&i| pieces[i].class.is_none() || pieces[i].len() < min_segment_m)
                .min_by(|&a, &b| pieces[a].len().total_cmp(&pieces[b].len()).then(a.cmp(&b)));
            let Some(i) = weak else { break };
            // La voisine la plus longue, celle de gauche à égalité ; une route avant une non-route.
            let host = [i.checked_sub(1), (i + 1 < pieces.len()).then_some(i + 1)]
                .into_iter()
                .flatten()
                .min_by(|&a, &b| {
                    let key = |k: usize| (pieces[k].class.is_none(), -pieces[k].len());
                    let (ka, kb) = (key(a), key(b));
                    ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1))
                });
            let Some(host) = host else { break };
            pieces[i].class = pieces[host].class;
            merge_roads(&mut pieces);
        }
        // Un ouvrage reste un seul segment : la classe dominante, la première à égalité.
        if s.structure != StructureClass::Ground {
            let length = |c: Option<RoadClass>| -> f64 {
                pieces.iter().filter(|p| p.class == c).map(RoadPiece::len).sum()
            };
            s.road_class = pieces
                .iter()
                .map(|p| p.class)
                .reduce(|best, c| if length(c) > length(best) { c } else { best })
                .flatten();
            out.push(s);
            continue;
        }
        for p in pieces {
            let mut part = s.clone();
            part.from_m = p.from_m;
            part.to_m = p.to_m;
            part.road_class = p.class;
            out.push(part);
        }
    }
    out
}

/// Segments contigus couvrant `[0, L]`, coupés sur chaque attribut du contrat et sur l'élément
/// d'ouvrage ; un tronçon au sol apparié de moins de `min_segment_m` est absorbé par son voisin au
/// sol apparié le plus long (jamais un ouvrage, jamais un changement de `matched`).
pub fn build_segments(
    runs: &[TypedRun],
    classes: &[EdgeClass],
    verdicts: &[StructureVerdict],
    route: &PreparedRoute,
    min_segment_m: f64,
) -> Vec<TypedSegment> {
    // Ouvrages `heuristic` (V1, T03 §8 étape 1) : tronçons coupés à leurs bornes, puis `structure`
    // et `structure_source` imposés sur leur plage, revêtement, `way_kind` et `matched` gardés.
    let heuristic: Vec<&StructureVerdict> =
        verdicts.iter().filter(|v| v.source == StructureSource::Heuristic).collect();
    let mut cut: Vec<TypedRun> = Vec::with_capacity(runs.len());
    for r in runs {
        let mut bounds: Vec<f64> = heuristic
            .iter()
            .flat_map(|v| [v.from_m, v.to_m])
            .filter(|&x| x > r.from_m + 1e-9 && x < r.to_m - 1e-9)
            .collect();
        bounds.sort_by(f64::total_cmp);
        let mut at = r.from_m;
        for x in bounds.into_iter().chain(std::iter::once(r.to_m)) {
            if x > at {
                cut.push(TypedRun { from_m: at, to_m: x, matched: r.matched });
                at = x;
            }
        }
    }
    let raw: Vec<TypedSegment> = cut
        .iter()
        .map(|r| {
            let (c, matched, element, class) = match r.matched {
                RunMatch::Matched { class, element } => {
                    (classes[class as usize].classified, true, element, Some(class))
                }
                // Route fermée au vélo : sa typologie, sans appariement au graphe vélo.
                RunMatch::OffGraph { class } => {
                    (classes[class as usize].classified, false, None, Some(class))
                }
                RunMatch::Unmatched | RunMatch::NoData { .. } => (Classified::UNMATCHED, false, None, None),
            };
            let off_graph = matches!(r.matched, RunMatch::OffGraph { .. });
            let unmatched_reason = match r.matched {
                RunMatch::Matched { .. } => None,
                RunMatch::OffGraph { .. } => Some(UnmatchedReason::ClosedToBicycles),
                RunMatch::Unmatched => Some(UnmatchedReason::OffNetwork),
                RunMatch::NoData { .. } => Some(UnmatchedReason::NoData),
            };
            let mid = 0.5 * (r.from_m + r.to_m);
            let source = verdicts
                .iter()
                .find(|v| v.passage.is_some() && v.from_m <= mid && mid <= v.to_m)
                .map_or(StructureSource::Osm, |v| v.source);
            let structure_source =
                matches!(c.structure, StructureClass::Bridge | StructureClass::Tunnel).then_some(source);
            let mut structure = if matched || off_graph { c.structure } else { StructureClass::Unknown };
            let mut structure_source = structure_source;
            let mut element = element;
            if let Some(h) = heuristic.iter().find(|v| v.from_m <= mid && mid <= v.to_m) {
                structure = match h.kind {
                    StructureKind::Bridge => StructureClass::Bridge,
                    StructureKind::Tunnel => StructureClass::Tunnel,
                };
                structure_source = Some(StructureSource::Heuristic);
                element = None;
            }
            TypedSegment {
                from_m: r.from_m,
                to_m: r.to_m,
                from_index: 0,
                to_index: 0,
                structure,
                structure_source,
                surface_class: c.surface_class,
                surface_source: c.surface_source,
                surface_detail: c.surface_detail,
                way_kind: c.way_kind,
                road_class: c.road_class,
                matched,
                off_graph,
                unmatched_reason,
                element,
                class,
            }
        })
        .collect();
    // Classe de route tronçon par tronçon, relue une fois les segments arrêtés.
    let roads: Vec<RoadPiece> =
        raw.iter().map(|s| RoadPiece { from_m: s.from_m, to_m: s.to_m, class: s.road_class }).collect();
    let mut segs = merge(raw);
    loop {
        let short = (0..segs.len())
            .filter(|&i| segs[i].ground_matched() && segs[i].len() < min_segment_m)
            .filter(|&i| {
                (i > 0 && segs[i - 1].ground_matched())
                    || (i + 1 < segs.len() && segs[i + 1].ground_matched())
            })
            .min_by(|&a, &b| segs[a].len().total_cmp(&segs[b].len()).then(a.cmp(&b)));
        let Some(i) = short else { break };
        let prev = (i > 0 && segs[i - 1].ground_matched()).then(|| i - 1);
        let next = (i + 1 < segs.len() && segs[i + 1].ground_matched()).then_some(i + 1);
        let host = match (prev, next) {
            (Some(p), Some(n)) => {
                if segs[n].len() > segs[p].len() {
                    n
                } else {
                    p
                }
            }
            (Some(p), None) => p,
            (None, Some(n)) => n,
            (None, None) => break,
        };
        let (from, to) = (segs[i].from_m, segs[i].to_m);
        let mut absorbed = segs[host].clone();
        absorbed.from_m = from;
        absorbed.to_m = to;
        segs[i] = absorbed;
        segs = merge(segs);
    }
    let mut segs = split_road_classes(segs, &roads, min_segment_m);
    // Indices client des points d'entrée qui encadrent chaque segment.
    let inputs = InputIndex::new(route);
    for s in &mut segs {
        if let Some((from, to)) = inputs.bracket(s.from_m, s.to_m) {
            s.from_index = from;
            s.to_index = to;
        }
    }
    segs
}

/// Distances des points d'entrée et leurs indices client.
#[derive(Debug)]
pub struct InputIndex(Vec<(f64, u32)>);

impl InputIndex {
    pub fn new(route: &PreparedRoute) -> Self {
        Self(
            route
                .input_pos
                .iter()
                .filter_map(|&i| route.samples.get(i as usize))
                .map(|s| (s.d_m, s.input_index.unwrap_or(s.prev_input)))
                .collect(),
        )
    }

    /// Dernier point d'entrée à `from_m` ou avant, premier à `to_m` ou après.
    pub fn bracket(&self, from_m: f64, to_m: f64) -> Option<(u32, u32)> {
        let inputs = &self.0;
        if inputs.is_empty() {
            return None;
        }
        let last = inputs.len() - 1;
        let k = inputs.partition_point(|(d, _)| *d <= from_m + 1e-6);
        let from = inputs[k.saturating_sub(1).min(last)].1;
        let k = inputs.partition_point(|(d, _)| *d < to_m - 1e-6);
        Some((from, inputs[k.min(last)].1))
    }
}
