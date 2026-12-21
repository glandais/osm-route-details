//! Tests de l'ajustement sur de petits graphes faits à la main (mètres : x vers l'est, y vers le nord).

use ord_graph::build::{build_graph, BuildOptions, MemSource};
use ord_graph::format::write_graph;
use ord_graph::mmap::MappedGraph;
use ord_graph::view::ViewKind;

use super::*;
use crate::index::SegIndex;

const LAT0: f64 = 47.0;
const LON0: f64 = -1.80;
const M_LAT: f64 = 111_194.926_6;

fn ll(x: f64, y: f64) -> (f64, f64) {
    (LAT0 + y / M_LAT, LON0 + x / (M_LAT * LAT0.to_radians().cos()))
}

fn xy(p: (f64, f64)) -> (f64, f64) {
    ((p.1 - LON0) * M_LAT * LAT0.to_radians().cos(), (p.0 - LAT0) * M_LAT)
}

type Tags = &'static [(&'static str, &'static str)];

const RES: Tags = &[("highway", "residential")];
const ONEWAY: Tags = &[("highway", "residential"), ("oneway", "yes")];

/// Un graphe : des nœuds `(id, x, y)` et des ways `(nœuds, étiquettes)`.
struct Map {
    nodes: Vec<(i64, f64, f64)>,
    ways: Vec<(Vec<i64>, Tags)>,
}

impl Map {
    fn new() -> Self {
        Self { nodes: Vec::new(), ways: Vec::new() }
    }
    fn node(&mut self, id: i64, x: f64, y: f64) -> &mut Self {
        self.nodes.push((id, x, y));
        self
    }
    fn way(&mut self, refs: &[i64], tags: Tags) -> &mut Self {
        self.ways.push((refs.to_vec(), tags));
        self
    }
    fn build(&self, dir: &std::path::Path) -> MappedGraph {
        let mut s = MemSource::default();
        for (id, x, y) in &self.nodes {
            let (lat, lon) = ll(*x, *y);
            s.node(*id, lat, lon);
        }
        for (i, (refs, tags)) in self.ways.iter().enumerate() {
            s.way(i as i64 + 1, refs, tags);
        }
        let mut data = build_graph(&mut s, &BuildOptions { zoom: 11 }, "test", &mut |_| {}).unwrap();
        let path = dir.join("g.ordg");
        write_graph(&path, &mut data, "test", 1_700_000_000).unwrap();
        MappedGraph::open_mmap(&path).unwrap()
    }
}

/// La ligne en mètres, densifiée tous les `step` m.
fn line(pts: &[(f64, f64)], step: f64) -> Vec<(f64, f64)> {
    let mut out = vec![ll(pts[0].0, pts[0].1)];
    for w in pts.windows(2) {
        let l = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
        let n = (l / step).ceil().max(1.0) as usize;
        for k in 1..=n {
            let t = k as f64 / n as f64;
            out.push(ll(w[0].0 + (w[1].0 - w[0].0) * t, w[0].1 + (w[1].1 - w[0].1) * t));
        }
    }
    out
}

fn fit(gf: &MappedGraph, view: ViewKind, l: &[(f64, f64)]) -> FitOutcome {
    let idx = SegIndex::build(gf);
    fit_line(gf, &idx, view, l, &|| false)
}

fn fitted(gf: &MappedGraph, l: &[(f64, f64)]) -> Fitted {
    match fit(gf, ViewKind::Road, l) {
        FitOutcome::Fitted(f) => f,
        other => panic!("{other:?}"),
    }
}

fn pts_m(f: &Fitted) -> Vec<(f64, f64)> {
    f.points.iter().map(|p| xy(*p)).collect()
}

fn dist_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Distance d'un point à une polyligne en mètres.
fn to_line(p: (f64, f64), l: &[(f64, f64)]) -> f64 {
    l.windows(2)
        .map(|w| crate::geo::seg_project([p.0, p.1], [w[0].0, w[0].1], [w[1].0, w[1].1]).0)
        .fold(f64::INFINITY, f64::min)
}

/// Plus grand écart des points rendus à la polyligne `l` (m).
fn max_off(f: &Fitted, l: &[(f64, f64)]) -> f64 {
    // Les sommets seuls ne suffisent pas sur un long segment : on échantillonne.
    let p = pts_m(f);
    let mut worst = 0.0f64;
    crate::geo::densify(&p.iter().map(|q| [q.0, q.1]).collect::<Vec<_>>(), 2.0, |q| {
        worst = worst.max(to_line((q[0], q[1]), l))
    });
    worst
}

/// Les invariants de toute réponse : continue, sans doublon, drapeaux triés et cohérents avec les longueurs.
fn check_invariants(f: &Fitted) {
    let p = pts_m(f);
    assert!(p.len() >= 2);
    for w in p.windows(2) {
        assert!(dist_m(w[0], w[1]) > 0.005, "doublon");
    }
    let total: f64 =
        f.points.windows(2).map(|w| crate::geo::haversine([w[0].0, w[0].1], [w[1].0, w[1].1])).sum();
    assert!((total - f.distance_m).abs() < 1e-6 * total.max(1.0), "{total} contre {}", f.distance_m);
    let mut last = 0;
    for fl in &f.flags {
        assert!(fl.from < fl.to && (fl.to as usize) < f.points.len(), "{fl:?}");
        assert!(fl.from >= last, "drapeaux non triés");
        last = fl.from;
        let want: f64 = f.points[fl.from as usize..=fl.to as usize]
            .windows(2)
            .map(|w| crate::geo::haversine([w[0].0, w[0].1], [w[1].0, w[1].1]))
            .sum();
        assert!((want - fl.length_m).abs() < 1e-6 * want.max(1.0), "{want} contre {}", fl.length_m);
    }
    for s in &f.unpaved {
        assert!(s[0] < s[1] && (s[1] as usize) < f.points.len());
    }
}

fn kinds(f: &Fitted) -> Vec<FlagKind> {
    f.flags.iter().map(|x| x.kind).collect()
}

/// Une grille 3 × 3 de rues à double sens, pas de `step` m. Nœud `(r, c)` : `r * 10 + c + 1`.
fn grid(step: f64, tags: Tags) -> Map {
    let mut m = Map::new();
    for r in 0..3 {
        for c in 0..3 {
            m.node(r * 10 + c + 1, c as f64 * step, r as f64 * step);
        }
    }
    for r in 0..3 {
        for c in 0..3 {
            if c + 1 < 3 {
                m.way(&[r * 10 + c + 1, r * 10 + c + 2], tags);
            }
            if r + 1 < 3 {
                m.way(&[r * 10 + c + 1, (r + 1) * 10 + c + 1], tags);
            }
        }
    }
    m
}

#[test]
fn a_line_along_two_way_streets_comes_back_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let gf = grid(200.0, RES).build(dir.path());
    let l = line(&[(0.0, 0.0), (400.0, 0.0), (400.0, 400.0)], 25.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 800.0).abs() < 3.0, "{}", f.distance_m);
    assert!(max_off(&f, &[(0.0, 0.0), (400.0, 0.0), (400.0, 400.0)]) < 1.0);
    let p = pts_m(&f);
    assert!(dist_m(p[0], (0.0, 0.0)) < 1.5 && dist_m(p[p.len() - 1], (400.0, 400.0)) < 1.5);
}

#[test]
fn a_noisy_line_gives_the_clean_result() {
    let dir = tempfile::tempdir().unwrap();
    let gf = grid(200.0, RES).build(dir.path());
    let path = [(0.0, 0.0), (400.0, 0.0), (400.0, 400.0)];
    let clean = line(&path, 10.0);
    // Un bruit déterministe de 3 m au plus, corrélé.
    let noisy: Vec<(f64, f64)> = clean
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let (x, y) = xy(*p);
            ll(x + 3.0 * (i as f64 * 0.7).sin(), y + 3.0 * (i as f64 * 0.45).cos())
        })
        .collect();
    let f = fitted(&gf, &noisy);
    check_invariants(&f);
    assert!(f.flags.is_empty());
    assert!(max_off(&f, &path) < 1.0, "{}", max_off(&f, &path));
    assert!((f.distance_m - 800.0).abs() < 8.0, "{}", f.distance_m);
}

#[test]
fn a_one_way_street_taken_against_is_rerouted_by_the_parallel_street() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    // Rue à sens unique vers l'est (y = 0), rue parallèle à double sens (y = 100), traverses en 0, 200 et 400.
    for (i, x) in [0.0, 200.0, 400.0].iter().enumerate() {
        m.node(1 + i as i64, *x, 0.0).node(11 + i as i64, *x, 100.0);
        m.way(&[1 + i as i64, 11 + i as i64], RES);
    }
    m.way(&[1, 2], ONEWAY).way(&[2, 3], ONEWAY).way(&[11, 12], RES).way(&[12, 13], RES);
    let gf = m.build(dir.path());
    let l = line(&[(400.0, 0.0), (0.0, 0.0)], 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!((f.distance_m - 600.0).abs() < 4.0, "{}", f.distance_m);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    let p = pts_m(&f);
    assert!(p.windows(2).all(|w| {
        let mid = ((w[0].0 + w[1].0) / 2.0, (w[0].1 + w[1].1) / 2.0);
        !(mid.1.abs() < 1.0 && mid.0 > 5.0 && mid.0 < 395.0)
    }));
    assert!(p.iter().any(|q| (q.1 - 100.0).abs() < 1.0 && q.0 > 100.0 && q.0 < 300.0));
}

#[test]
fn a_roundabout_is_taken_the_right_way_round() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    let r = 30.0;
    // Huit nœuds, sens inverse des aiguilles d'une montre : 0° (est), 45°, ... 315°.
    for k in 0..8 {
        let a = (k as f64 * 45.0).to_radians();
        m.node(1 + k, r * a.cos(), r * a.sin());
    }
    let ring: Vec<i64> = (1..=8).chain([1]).collect();
    m.way(&ring, &[("highway", "residential"), ("oneway", "yes"), ("junction", "roundabout")]);
    // Branches de 100 m : ouest (nœud 5), nord (nœud 3), est (nœud 1), sud (nœud 7).
    m.node(21, -130.0, 0.0).node(22, 0.0, 130.0).node(23, 130.0, 0.0).node(24, 0.0, -130.0);
    m.way(&[21, 5], RES).way(&[22, 3], RES).way(&[23, 1], RES).way(&[24, 7], RES);
    let gf = m.build(dir.path());
    // Ouest vers nord par le court chemin (dans le sens des aiguilles d'une montre) : à contresens.
    let l = line(&[(-130.0, 0.0), (-30.0, 0.0), (0.0, 30.0), (0.0, 130.0)], 10.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    let p = pts_m(&f);
    // Il fait trois quarts de tour : il passe par l'est et par le sud du rond-point.
    assert!(p.iter().any(|q| dist_m(*q, (30.0, 0.0)) < 3.0), "pas par l'est");
    assert!(p.iter().any(|q| dist_m(*q, (0.0, -30.0)) < 3.0), "pas par le sud");
    let want = 200.0 + 0.75 * 2.0 * std::f64::consts::PI * r;
    assert!((f.distance_m - want).abs() < 8.0, "{} contre {want}", f.distance_m);
    assert!(!kinds(&f).contains(&FlagKind::WrongWay) && !kinds(&f).contains(&FlagKind::OnFoot));
}

/// Deux chaussées à sens unique opposés, à 15 m l'une de l'autre, jointes seulement à leurs bouts ; une rue à double
/// sens loin au sud, plus courte que le tour par les bouts.
fn dual_carriageway() -> Map {
    let mut m = Map::new();
    for (i, x) in [0.0, 100.0, 900.0, 1000.0].iter().enumerate() {
        m.node(1 + i as i64, *x, 0.0).node(11 + i as i64, *x, 15.0);
    }
    // Chaussée du sud, vers l'est ; chaussée du nord, vers l'ouest.
    m.way(&[1, 2], ONEWAY).way(&[2, 3], ONEWAY).way(&[3, 4], ONEWAY);
    m.way(&[14, 13], &[("highway", "residential"), ("oneway", "yes")]);
    m.way(&[13, 12], ONEWAY).way(&[12, 11], ONEWAY);
    // Retournements aux deux bouts.
    m.way(&[4, 14], RES).way(&[11, 1], RES);
    // La rue lointaine : de (900, 0) à (100, 0) par y = -100.
    m.node(21, 900.0, -100.0).node(22, 100.0, -100.0);
    m.way(&[3, 21], RES).way(&[21, 22], RES).way(&[22, 2], RES);
    m
}

#[test]
fn a_dual_carriageway_is_resolved_to_the_opposite_carriageway_not_a_distant_road() {
    let dir = tempfile::tempdir().unwrap();
    let gf = dual_carriageway().build(dir.path());
    // La trace vient vers l'ouest sur la chaussée du sud, qui va vers l'est.
    let l = line(&[(900.0, 0.0), (100.0, 0.0)], 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    let p = pts_m(&f);
    assert!(p.iter().all(|q| q.1 > -50.0), "la rue lointaine a été prise");
    let mut on_b = 0;
    crate::geo::densify(&p.iter().map(|q| [q.0, q.1]).collect::<Vec<_>>(), 10.0, |q| {
        on_b += usize::from((q[1] - 15.0).abs() < 1.5 && q[0] > 300.0 && q[0] < 700.0);
    });
    assert!(on_b > 10, "pas sur la chaussée d'en face");
    assert!(!kinds(&f).contains(&FlagKind::WrongWay) && !kinds(&f).contains(&FlagKind::OffNetwork));
    // Le tour par les bouts ajoute 430 m : c'est un détour, signalé.
    assert!(kinds(&f).contains(&FlagKind::Detour), "{:?}", f.flags);
}

#[test]
fn a_deliberate_loop_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let gf = grid(300.0, RES).build(dir.path());
    // Un tour de pâté de maisons, puis le retour au départ par le même chemin que l'aller.
    let path = [(0.0, 0.0), (300.0, 0.0), (300.0, 300.0), (0.0, 300.0), (0.0, 0.0), (300.0, 0.0)];
    let f = fitted(&gf, &line(&path, 15.0));
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 1500.0).abs() < 6.0, "{}", f.distance_m);
    assert!(max_off(&f, &path) < 1.0);
}

/// P(0,0)-Q(100,0) à sens unique vers l'est, des rues à double sens de part et d'autre, et un tour de 2 300 m.
fn short_one_way(around: bool) -> Map {
    let mut m = Map::new();
    m.node(1, -300.0, 0.0).node(2, 0.0, 0.0).node(3, 100.0, 0.0).node(4, 400.0, 0.0);
    m.way(&[1, 2], RES).way(&[2, 3], ONEWAY).way(&[3, 4], RES);
    if around {
        m.node(5, -300.0, -800.0).node(6, 400.0, -800.0);
        m.way(&[1, 5], RES).way(&[5, 6], RES).way(&[6, 4], RES);
    }
    m
}

#[test]
fn a_short_forbidden_stretch_with_a_long_detour_is_kept_and_flagged_on_foot() {
    let dir = tempfile::tempdir().unwrap();
    let gf = short_one_way(true).build(dir.path());
    let path = [(400.0, 0.0), (-300.0, 0.0)];
    let f = fitted(&gf, &line(&path, 20.0));
    check_invariants(&f);
    assert_eq!(kinds(&f), vec![FlagKind::OnFoot], "{:?}", f.flags);
    let fl = &f.flags[0];
    assert!((fl.length_m - 100.0).abs() < 3.0, "{}", fl.length_m);
    assert!(fl.added_m.unwrap() > 1500.0, "{:?}", fl.added_m);
    assert!(max_off(&f, &path) < 1.0);
    assert!((f.distance_m - 700.0).abs() < 4.0);
}

#[test]
fn without_any_legal_path_a_short_stretch_is_on_foot_with_no_detour_to_tell() {
    let dir = tempfile::tempdir().unwrap();
    let gf = short_one_way(false).build(dir.path());
    let path = [(400.0, 0.0), (-300.0, 0.0)];
    let f = fitted(&gf, &line(&path, 20.0));
    check_invariants(&f);
    assert_eq!(kinds(&f), vec![FlagKind::OnFoot], "{:?}", f.flags);
    assert!((f.flags[0].length_m - 100.0).abs() < 3.0);
    assert!(f.flags[0].added_m.is_none());
    assert!(max_off(&f, &path) < 1.0);
}

#[test]
fn without_any_legal_path_a_long_stretch_is_flagged_wrong_way() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, -300.0, 0.0).node(2, 0.0, 0.0).node(3, 300.0, 0.0).node(4, 600.0, 0.0);
    m.way(&[1, 2], RES).way(&[2, 3], ONEWAY).way(&[3, 4], RES);
    let gf = m.build(dir.path());
    let path = [(600.0, 0.0), (-300.0, 0.0)];
    let f = fitted(&gf, &line(&path, 20.0));
    check_invariants(&f);
    assert_eq!(kinds(&f), vec![FlagKind::WrongWay], "{:?}", f.flags);
    assert!((f.flags[0].length_m - 300.0).abs() < 3.0);
    assert!(f.flags[0].added_m.is_none());
    assert!(max_off(&f, &path) < 1.0);
}

/// Le détour (≈ 400 m ajoutés) passerait à la troisième passe : la règle « à pied » l'emporte.
#[test]
fn a_medium_detour_around_a_short_forbidden_stretch_is_on_foot_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, -300.0, 0.0).node(2, 0.0, 0.0).node(3, 60.0, 0.0).node(4, 360.0, 0.0);
    m.node(5, 0.0, 200.0).node(6, 60.0, 200.0);
    m.way(&[1, 2], RES).way(&[2, 3], ONEWAY).way(&[3, 4], RES).way(&[3, 6, 5, 2], RES);
    let gf = m.build(dir.path());
    let path = [(360.0, 0.0), (-300.0, 0.0)];
    let f = fitted(&gf, &line(&path, 20.0));
    check_invariants(&f);
    assert_eq!(kinds(&f), vec![FlagKind::OnFoot], "{:?}", f.flags);
    let added = f.flags[0].added_m.unwrap();
    assert!((added - 400.0).abs() < 10.0, "{added}");
    assert!(max_off(&f, &path) < 1.0);
}

#[test]
fn a_line_across_the_antimeridian_matches_nothing_and_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let gf = short_one_way(false).build(dir.path());
    let idx = SegIndex::build(&gf);
    let l: Vec<(f64, f64)> = (0..10_000).map(|i| (47.0, if i % 2 == 0 { 179.99 } else { -179.99 })).collect();
    let out = fit_line(&gf, &idx, ViewKind::Road, &l, &|| false);
    assert!(matches!(out, FitOutcome::NothingMatched));
}

#[test]
fn a_gap_without_any_road_is_rendered_as_received_and_flagged_off_network() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, 0.0, 0.0).node(2, 500.0, 0.0).node(3, 3000.0, 0.0).node(4, 3500.0, 0.0);
    m.way(&[1, 2], RES).way(&[3, 4], RES);
    let gf = m.build(dir.path());
    let path = [(0.0, 0.0), (3500.0, 0.0)];
    let f = fitted(&gf, &line(&path, 50.0));
    check_invariants(&f);
    assert_eq!(kinds(&f), vec![FlagKind::OffNetwork], "{:?}", f.flags);
    assert!((f.flags[0].length_m - 2500.0).abs() < 45.0, "{}", f.flags[0].length_m);
    assert!((f.distance_m - 3500.0).abs() < 5.0);
    assert!(max_off(&f, &path) < 1.0);
}

#[test]
fn a_line_with_dangling_ends_is_rendered_as_received_there() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, 1000.0, 0.0).node(2, 1500.0, 0.0);
    m.way(&[1, 2], RES);
    let gf = m.build(dir.path());
    let path = [(0.0, 0.0), (2500.0, 0.0)];
    let f = fitted(&gf, &line(&path, 50.0));
    check_invariants(&f);
    assert_eq!(kinds(&f), vec![FlagKind::OffNetwork, FlagKind::OffNetwork]);
    assert!((f.distance_m - 2500.0).abs() < 5.0);
    // Le premier point est celui de la ligne reçue.
    assert!(dist_m(pts_m(&f)[0], (0.0, 0.0)) < 0.1);
}

#[test]
fn a_line_starting_and_ending_inside_an_edge_ends_where_the_line_does() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, 0.0, 0.0).node(2, 300.0, 0.0).node(3, 600.0, 0.0);
    m.way(&[1, 2], RES).way(&[2, 3], RES);
    let gf = m.build(dir.path());
    let f = fitted(&gf, &line(&[(150.0, 0.0), (450.0, 0.0)], 20.0));
    check_invariants(&f);
    let p = pts_m(&f);
    assert!(
        dist_m(p[0], (150.0, 0.0)) < 1.0 && dist_m(p[p.len() - 1], (450.0, 0.0)) < 1.0,
        "{:?}",
        (p[0], p[p.len() - 1])
    );
    assert!((f.distance_m - 300.0).abs() < 2.0);
    assert!(f.flags.is_empty());
    // Une ligne contenue dans une seule arête.
    let f = fitted(&gf, &line(&[(50.0, 0.0), (250.0, 0.0)], 20.0));
    check_invariants(&f);
    assert!((f.distance_m - 200.0).abs() < 2.0);
}

#[test]
fn a_line_starting_and_ending_inside_a_one_way_edge_stays_legal() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    for (i, x) in [0.0, 300.0, 600.0].iter().enumerate() {
        m.node(1 + i as i64, *x, 0.0).node(11 + i as i64, *x, 100.0);
        m.way(&[1 + i as i64, 11 + i as i64], RES);
    }
    m.way(&[1, 2], ONEWAY).way(&[2, 3], ONEWAY).way(&[11, 12], RES).way(&[12, 13], RES);
    let gf = m.build(dir.path());
    // Vers l'ouest, d'un point au milieu d'une arête à un point au milieu d'une autre : tout à contresens.
    let f = fitted(&gf, &line(&[(450.0, 0.0), (150.0, 0.0)], 20.0));
    check_invariants(&f);
    let p = pts_m(&f);
    assert!(
        dist_m(p[0], (450.0, 0.0)) < 1.0 && dist_m(p[p.len() - 1], (150.0, 0.0)) < 1.0,
        "{:?}",
        (p[0], p[p.len() - 1])
    );
    // 150 jusqu'en 600, 100 en haut, 600 vers l'ouest, 100 en bas, 150 vers l'est.
    assert!((f.distance_m - 1100.0).abs() < 6.0, "{}", f.distance_m);
    assert!(p.iter().any(|q| dist_m(*q, (0.0, 100.0)) < 1.5));
    assert_eq!(kinds(&f), vec![FlagKind::Detour]);
}

#[test]
fn a_private_or_closed_way_is_never_added() {
    for closed in [
        &[("highway", "residential"), ("access", "private")][..],
        &[("highway", "residential"), ("bicycle", "no")][..],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Map::new();
        for (i, x) in [0.0, 200.0, 400.0].iter().enumerate() {
            m.node(1 + i as i64, *x, 0.0).node(11 + i as i64, *x, 100.0);
            m.way(&[1 + i as i64, 11 + i as i64], closed);
        }
        m.way(&[1, 2], ONEWAY).way(&[2, 3], ONEWAY).way(&[11, 12], closed).way(&[12, 13], closed);
        let gf = m.build(dir.path());
        let path = [(400.0, 0.0), (0.0, 0.0)];
        let f = fitted(&gf, &line(&path, 20.0));
        check_invariants(&f);
        assert!(pts_m(&f).iter().all(|q| q.1 < 20.0), "{closed:?} : voie fermée ajoutée");
        assert_eq!(kinds(&f), vec![FlagKind::WrongWay]);
    }
}

#[test]
fn two_runs_give_the_same_answer() {
    let dir = tempfile::tempdir().unwrap();
    let gf = dual_carriageway().build(dir.path());
    let l = line(&[(900.0, 0.0), (100.0, 0.0)], 13.0);
    let (a, b) = (fitted(&gf, &l), fitted(&gf, &l));
    assert_eq!(a.points, b.points);
    assert_eq!(a.flags, b.flags);
    assert_eq!(a.distance_m, b.distance_m);
}

#[test]
fn stop_returns_stopped_and_a_far_line_matches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let gf = grid(200.0, RES).build(dir.path());
    let idx = SegIndex::build(&gf);
    let l = line(&[(0.0, 0.0), (400.0, 0.0)], 20.0);
    assert!(matches!(fit_line(&gf, &idx, ViewKind::Road, &l, &|| true), FitOutcome::Stopped));
    let far = line(&[(5000.0, 5000.0), (5400.0, 5000.0)], 20.0);
    assert!(matches!(fit_line(&gf, &idx, ViewKind::Road, &far, &|| false), FitOutcome::NothingMatched));
    assert!(matches!(fit_line(&gf, &idx, ViewKind::Road, &l[..1], &|| false), FitOutcome::NothingMatched));
    assert!(matches!(
        fit_line(&gf, &idx, ViewKind::Road, &[l[0], l[0]], &|| false),
        FitOutcome::NothingMatched
    ));
}

#[test]
fn a_track_is_unpaved_for_the_road_rules_and_its_indices_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, 0.0, 0.0).node(2, 200.0, 0.0).node(3, 400.0, 0.0);
    m.way(&[1, 2], RES).way(&[2, 3], &[("highway", "track"), ("surface", "gravel")]);
    let gf = m.build(dir.path());
    let idx = SegIndex::build(&gf);
    let l = line(&[(0.0, 0.0), (400.0, 0.0)], 20.0);
    let FitOutcome::Fitted(f) = fit_line(&gf, &idx, ViewKind::Gravel, &l, &|| false) else { panic!() };
    check_invariants(&f);
    assert_eq!(f.unpaved.len(), 1, "{:?}", f.unpaved);
    assert!((f.offroad_m - 200.0).abs() < 2.0, "{}", f.offroad_m);
    let p = pts_m(&f);
    let [a, b] = f.unpaved[0];
    assert!((p[a as usize].0 - 200.0).abs() < 1.0 && (p[b as usize].0 - 400.0).abs() < 1.0);
}

/// Une échelle de 500 colonnes (50 km) : deux rues à double sens reliées tous les 100 m.
fn ladder() -> Map {
    let mut m = Map::new();
    for c in 0..=500 {
        m.node(c + 1, c as f64 * 100.0, 0.0).node(1001 + c, c as f64 * 100.0, 60.0);
        m.way(&[c + 1, 1001 + c], RES);
        if c > 0 {
            m.way(&[c, c + 1], RES).way(&[1000 + c, 1001 + c], RES);
        }
    }
    m
}

#[test]
fn a_fifty_kilometre_line_is_fitted() {
    let dir = tempfile::tempdir().unwrap();
    let gf = ladder().build(dir.path());
    let idx = SegIndex::build(&gf);
    // Un bruit de 3 m, un point tous les 10 m : 5 000 points.
    let l: Vec<(f64, f64)> = (0..=5000).map(|i| ll(i as f64 * 10.0, 3.0 * (i as f64 * 0.37).sin())).collect();
    let t = std::time::Instant::now();
    let FitOutcome::Fitted(f) = fit_line(&gf, &idx, ViewKind::Road, &l, &|| false) else { panic!() };
    // Mesure indicative (`cargo test --release -- --nocapture`) : l'objectif est de l'ordre de 100 ms.
    eprintln!("50 km : {:?}", t.elapsed());
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 50_000.0).abs() < 100.0, "{}", f.distance_m);
}

/// Tous les points de la ligne reçue sont à `tol` m au plus du résultat.
fn covered(f: &Fitted, l: &[(f64, f64)], tol: f64) -> bool {
    let res = pts_m(f);
    let mut worst = 0.0f64;
    let rec: Vec<[f64; 2]> = l.iter().map(|p| xy(*p)).map(|q| [q.0, q.1]).collect();
    crate::geo::densify(&rec, 2.0, |q| worst = worst.max(to_line((q[0], q[1]), &res)));
    worst <= tol
}

/// Le résultat passe à moins de `tol` m du point.
fn passes_by(f: &Fitted, at: (f64, f64), tol: f64) -> bool {
    let p = pts_m(f);
    let mut best = f64::INFINITY;
    crate::geo::densify(&p.iter().map(|q| [q.0, q.1]).collect::<Vec<_>>(), 1.0, |q| {
        best = best.min(dist_m((q[0], q[1]), at))
    });
    best <= tol
}

/// Une arête de 500 m, puis une de 5 km, à double sens : le décalage 0 de la grande est en `x = 500`.
fn long_edge() -> Map {
    let mut m = Map::new();
    m.node(1, 0.0, 0.0).node(2, 500.0, 0.0).node(3, 5500.0, 0.0);
    m.way(&[1, 2], RES).way(&[2, 3], RES);
    m
}

#[test]
fn a_round_trip_inside_one_edge_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let gf = long_edge().build(dir.path());
    // Aller-retour de 1 km sur une arête de 5 km, du décalage 100 à 1 100 et retour.
    let path = [(600.0, 0.0), (1600.0, 0.0), (600.0, 0.0)];
    let l = line(&path, 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 2000.0).abs() < 4.0, "{}", f.distance_m);
    assert!(passes_by(&f, (1600.0, 0.0), 2.0));
    assert!(covered(&f, &l, 1.0));
    // Le premier et le dernier point sont ceux de la ligne.
    let p = pts_m(&f);
    assert!(dist_m(p[0], (600.0, 0.0)) < 1.5 && dist_m(p[p.len() - 1], (600.0, 0.0)) < 1.5);
}

#[test]
fn a_round_trip_turning_a_hundred_metres_into_a_long_edge_is_not_lengthened() {
    let dir = tempfile::tempdir().unwrap();
    let gf = long_edge().build(dir.path());
    // Elle vient de l'arête voisine, entre 100 m dans la grande et revient : 1 000 m, demi-tour à 100 m du nœud.
    let path = [(100.0, 0.0), (600.0, 0.0), (100.0, 0.0)];
    let l = line(&path, 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 1000.0).abs() < 4.0, "{}", f.distance_m);
    assert!(passes_by(&f, (600.0, 0.0), 2.0));
    assert!(covered(&f, &l, 1.0));
    // Et dans l'autre sens : elle entre par le bout lointain de l'arête.
    let path = [(5100.0, 0.0), (5400.0, 0.0), (5100.0, 0.0)];
    let l = line(&path, 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!((f.distance_m - 600.0).abs() < 4.0, "{}", f.distance_m);
}

#[test]
fn a_u_turn_at_the_start_or_the_end_of_a_piece_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let gf = long_edge().build(dir.path());
    // Départ au décalage 1 000, tour à 2 500, retour jusqu'à 400 m dans l'arête voisine : 4 400 m.
    let path = [(1500.0, 0.0), (3000.0, 0.0), (100.0, 0.0)];
    let l = line(&path, 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 4400.0).abs() < 4.0, "{}", f.distance_m);
    assert!(passes_by(&f, (3000.0, 0.0), 2.0));
    assert!(covered(&f, &l, 1.0));
    // Entrée par l'arête voisine, tour à 3 000, arrivée à 500 du nœud.
    let path = [(0.0, 0.0), (3500.0, 0.0), (1000.0, 0.0)];
    let l = line(&path, 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!(f.flags.is_empty(), "{:?}", f.flags);
    assert!((f.distance_m - 6000.0).abs() < 4.0, "{}", f.distance_m);
    assert!(passes_by(&f, (3500.0, 0.0), 2.0));
    assert!(covered(&f, &l, 1.0));
}

#[test]
fn a_tiny_spur_inside_an_edge_is_still_noise() {
    let dir = tempfile::tempdir().unwrap();
    let gf = long_edge().build(dir.path());
    // Un recul de 8 m au milieu d'une trace : du bruit, pas un demi-tour.
    let path = [(600.0, 0.0), (1600.0, 0.0), (1592.0, 0.0), (2600.0, 0.0)];
    let f = fitted(&gf, &line(&path, 4.0));
    check_invariants(&f);
    assert!((f.distance_m - 2000.0).abs() < 4.0, "{}", f.distance_m);
}

/// Une rue de blocs de 90 m (`y = 0`, de 0 à 990), une rue parallèle à 60 m (`y = 60`), des traverses à chaque nœud ;
/// le bloc de 720 à 810 est à sens unique vers l'est.
fn one_way_near_the_turn() -> Map {
    let mut m = Map::new();
    for c in 0..=11 {
        m.node(1 + c, c as f64 * 90.0, 0.0).node(101 + c, c as f64 * 90.0, 60.0);
        m.way(&[1 + c, 101 + c], RES);
        if c > 0 {
            m.way(&[c, c + 1], if c == 9 { ONEWAY } else { RES }).way(&[100 + c, 101 + c], RES);
        }
    }
    m
}

#[test]
fn an_out_and_back_with_a_one_way_block_near_the_turn_still_reaches_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let gf = one_way_near_the_turn().build(dir.path());
    let path = [(0.0, 0.0), (990.0, 0.0), (0.0, 0.0)];
    let l = line(&path, 15.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    // Le retour contourne le bloc par la rue parallèle : 120 m de plus, sans drapeau.
    assert!((f.distance_m - 2100.0).abs() < 8.0, "{}", f.distance_m);
    assert!(passes_by(&f, (990.0, 0.0), 2.0), "le demi-tour a été coupé");
    assert!(covered(&f, &l, 65.0));
    assert!(!kinds(&f).contains(&FlagKind::WrongWay), "{:?}", f.flags);
    // Même chose avec une ligne qui n'attend pas le dernier carrefour pour tourner : au milieu d'un bloc.
    let path = [(0.0, 0.0), (945.0, 0.0), (0.0, 0.0)];
    let f = fitted(&gf, &line(&path, 15.0));
    check_invariants(&f);
    assert!(passes_by(&f, (945.0, 0.0), 2.0), "le demi-tour a été coupé");
}

#[test]
fn a_loop_inside_the_margin_of_a_forbidden_stretch_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    // Deux rues à 90 m l'une de l'autre, jointes à chaque nœud ; le bloc de 990 à 1 080 est à sens unique vers l'ouest.
    for c in 0..=16 {
        m.node(1 + c, c as f64 * 90.0, 0.0).node(101 + c, c as f64 * 90.0, 90.0);
        m.way(&[1 + c, 101 + c], RES);
        if c > 0 {
            let south: Tags = if c == 12 { &[("highway", "residential"), ("oneway", "-1")] } else { RES };
            m.way(&[c, c + 1], south).way(&[100 + c, 101 + c], RES);
        }
    }
    let gf = m.build(dir.path());
    // Vers l'est, un tour de pâté à 900, puis tout de suite le bloc interdit : la boucle est dans la marge.
    let path = [
        (0.0, 0.0),
        (900.0, 0.0),
        (990.0, 0.0),
        (990.0, 90.0),
        (900.0, 90.0),
        (900.0, 0.0),
        (990.0, 0.0),
        (1440.0, 0.0),
    ];
    let l = line(&path, 15.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!(passes_by(&f, (990.0, 90.0), 2.0) && passes_by(&f, (900.0, 90.0), 2.0), "la boucle a été coupée");
    assert!(f.distance_m > 1440.0 + 360.0 - 10.0, "{}", f.distance_m);
    assert!(covered(&f, &l, 95.0));
}

#[test]
fn an_excursion_off_the_network_that_comes_back_near_its_start_is_kept_as_received() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Map::new();
    m.node(1, 0.0, 0.0).node(2, 1000.0, 0.0).node(3, 1100.0, 0.0).node(4, 2000.0, 0.0);
    m.way(&[1, 2], RES).way(&[2, 3], RES).way(&[3, 4], RES);
    let gf = m.build(dir.path());
    // Elle quitte la route à 1 000, fait une boucle de 1,7 km dans un champ et la retrouve à 1 100.
    let path = [(0.0, 0.0), (1000.0, 0.0), (1000.0, 800.0), (1100.0, 800.0), (1100.0, 0.0), (2000.0, 0.0)];
    let l = line(&path, 20.0);
    let f = fitted(&gf, &l);
    check_invariants(&f);
    assert!((f.distance_m - 3600.0).abs() < 8.0, "{}", f.distance_m);
    assert_eq!(kinds(&f), vec![FlagKind::OffNetwork], "{:?}", f.flags);
    assert!((f.flags[0].length_m - 1700.0).abs() < 30.0, "{}", f.flags[0].length_m);
    assert!(covered(&f, &l, 1.0));
}
