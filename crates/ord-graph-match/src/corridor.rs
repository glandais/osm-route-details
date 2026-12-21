//! Index spatial d'**une** ligne : les segments du graphe proches d'elle, et rien d'autre.
//!
//! [`crate::CellIndex`] bâtit l'arbre de cellules entières (≈ 13 km de côté, chacune depuis ses neuf voisines) : bien pour
//! un dépôt de milliers de traces, 1,6 s pour une seule ligne de 50 km. Ici, une arête n'est décodée que si l'un de ses bouts
//! est assez près de la ligne pour qu'elle puisse la toucher, et ses segments ne sont gardés que dans les cases que la ligne
//! traverse. Autour de la ligne, il rend les mêmes arêtes que les deux autres (`tests/index.rs`) ; ailleurs, rien.

use ord_graph::grid::tile_of_deg;
use ord_graph::mmap::MappedGraph;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::geo::EARTH_R;
use crate::index::{edge_points_e7, Hit, Near, WideEdge};

const M_PER_DEG: f64 = EARTH_R * std::f64::consts::PI / 180.0;
/// Côté des cases fines, qui portent les segments.
const FINE_M: f64 = 60.0;
/// Une arête plus courte que cela qui touche la ligne a ses bouts à moins de [`COARSE_M`] d'elle.
const SHORT_M: f64 = 500.0;
/// Côté des cases grossières du premier tri : `SHORT_M`, le rayon, et une marge.
const COARSE_M: f64 = 600.0;
/// Pas des points semés le long de la ligne : sous le côté d'une case fine.
const SEED_M: f64 = 20.0;

type Pt = (f64, f64);

/// Une grille régulière en degrés, dont les cases font au moins `m` mètres partout sous la latitude `lat_abs_max`.
#[derive(Clone, Copy, Debug)]
struct Grid {
    dlat: f64,
    dlon: f64,
}

impl Grid {
    fn new(m: f64, lat_abs_max: f64) -> Self {
        Self { dlat: m / M_PER_DEG, dlon: m / (M_PER_DEG * lat_abs_max.to_radians().cos().max(0.01)) }
    }
    fn of(&self, p: Pt) -> (i32, i32) {
        ((p.0 / self.dlat).floor() as i32, (p.1 / self.dlon).floor() as i32)
    }
}

fn deg(p: (i32, i32)) -> Pt {
    (f64::from(p.0) * 1e-7, f64::from(p.1) * 1e-7)
}

/// L'index d'une ligne, pour des requêtes à `radius_m` au plus autour d'elle.
#[derive(Debug)]
pub struct LineIndex {
    grid: Grid,
    segs: Vec<(u32, Pt, Pt)>,
    cells: FxHashMap<(i32, i32), Vec<u32>>,
}

impl LineIndex {
    /// Bâtit l'index de `line` (`(lat, lon)` en degrés) ; `wide` : les arêtes plus larges qu'une cellule
    /// ([`crate::CellIndex::wide_list`]). `stop` est lu à chaque cellule du graphe ; `None` : arrêté.
    pub fn build(
        gf: &MappedGraph,
        wide: &[WideEdge],
        line: &[Pt],
        radius_m: f64,
        stop: &dyn Fn() -> bool,
    ) -> Option<Self> {
        let lat_abs = line.iter().map(|p| p.0.abs()).fold(0.0, f64::max).min(89.0);
        let (fine, coarse) = (
            Grid::new(FINE_M.max(radius_m), lat_abs),
            Grid::new(COARSE_M.max(SHORT_M + 2.0 * radius_m), lat_abs),
        );
        let (mut near_fine, mut near_coarse) = (FxHashSet::default(), FxHashSet::default());
        let zoom = gf.header().zoom;
        let mut tiles: FxHashSet<(u32, u32)> = FxHashSet::default();
        let mut seed = |p: Pt| {
            let (a, b) = (fine.of(p), coarse.of(p));
            for i in -1..=1 {
                for j in -1..=1 {
                    near_fine.insert((a.0 + i, a.1 + j));
                    near_coarse.insert((b.0 + i, b.1 + j));
                }
            }
            // Les tuiles à portée d'une arête courte : les coins de la case grossière dilatée.
            for (i, j) in [(-1.0, -1.0), (-1.0, 1.0), (1.0, -1.0), (1.0, 1.0)] {
                tiles.insert(tile_of_deg(p.0 + i * coarse.dlat, p.1 + j * coarse.dlon, zoom));
            }
        };
        for (k, w) in line.windows(2).enumerate() {
            if k % 64 == 0 && stop() {
                return None;
            }
            let (dy, dx) = ((w[1].0 - w[0].0) * M_PER_DEG, (w[1].1 - w[0].1) * M_PER_DEG);
            let n = (dy.hypot(dx) / SEED_M).ceil().max(1.0) as usize;
            for i in 0..=n {
                let t = i as f64 / n as f64;
                seed((w[0].0 + (w[1].0 - w[0].0) * t, w[0].1 + (w[1].1 - w[0].1) * t));
            }
        }
        let mut out = Self { grid: fine, segs: Vec::new(), cells: FxHashMap::default() };
        // Ordre fixe : les arêtes sont rendues dans le même ordre à chaque exécution.
        let mut around: Vec<(u32, u32)> = tiles
            .iter()
            .flat_map(|&(x, y)| {
                (x.saturating_sub(1)..=x + 1)
                    .flat_map(move |a| (y.saturating_sub(1)..=y + 1).map(move |b| (a, b)))
            })
            .collect();
        around.sort_unstable();
        around.dedup();
        let short_dm = (SHORT_M * 10.0) as u32;
        for &(x, y) in &around {
            if stop() {
                return None;
            }
            let Some(ci) = gf.find_cell(x, y) else { continue };
            let info = gf.cell_info(ci);
            let cv = gf.cell(ci);
            // Une cellule voisine sans la ligne à portée ne peut la toucher que par une arête longue.
            let close = tiles.contains(&(x, y));
            for k in 0..info.n_edges {
                let short = cv.owned(k as usize).len_dm <= short_dm;
                if short && !close {
                    continue;
                }
                let edge = info.first_edge + k;
                if short {
                    let a = gf.edge_ends(edge).0;
                    let local = a.wrapping_sub(info.first_node);
                    let p = if local < info.n_nodes { cv.node(local as usize) } else { gf.node_pos(a) };
                    if !near_coarse.contains(&coarse.of(deg(p))) {
                        continue;
                    }
                }
                out.add(edge, &edge_points_e7(gf, edge), &near_fine);
            }
        }
        for w in wide {
            if around.binary_search(&w.owner()).is_err() {
                out.add(w.edge(), w.points(), &near_fine);
            }
        }
        Some(out)
    }

    fn add(&mut self, edge: u32, pts: &[(i32, i32)], keep: &FxHashSet<(i32, i32)>) {
        for w in pts.windows(2) {
            let (p, q) = (deg(w[0]), deg(w[1]));
            let (a, b) = (self.grid.of(p), self.grid.of(q));
            let (y0, y1, x0, x1) = (a.0.min(b.0), a.0.max(b.0), a.1.min(b.1), a.1.max(b.1));
            let id = self.segs.len() as u32;
            let mut used = false;
            let boxes = (i64::from(y1 - y0) + 1) * (i64::from(x1 - x0) + 1);
            if boxes <= keep.len() as i64 {
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        if keep.contains(&(y, x)) {
                            self.cells.entry((y, x)).or_default().push(id);
                            used = true;
                        }
                    }
                }
            } else {
                for &(y, x) in keep {
                    if (y0..=y1).contains(&y) && (x0..=x1).contains(&x) {
                        self.cells.entry((y, x)).or_default().push(id);
                        used = true;
                    }
                }
            }
            if used {
                self.segs.push((edge, p, q));
            }
        }
    }

    /// Nombre de segments gardés.
    pub fn segments(&self) -> usize {
        self.segs.len()
    }
}

impl Near for LineIndex {
    fn near(&self, lat: f64, lon: f64, radius_m: f64, out: &mut Vec<Hit>) {
        let kx = M_PER_DEG * lat.to_radians().cos().max(0.01);
        let (dlat, dlon) = (radius_m / M_PER_DEG, radius_m / kx);
        let (a, b) = (self.grid.of((lat - dlat, lon - dlon)), self.grid.of((lat + dlat, lon + dlon)));
        let xy = |p: Pt| [(p.1 - lon) * kx, (p.0 - lat) * M_PER_DEG];
        let mut seen: Vec<u32> = Vec::new();
        for y in a.0..=b.0 {
            for x in a.1..=b.1 {
                for &id in self.cells.get(&(y, x)).map_or(&[][..], Vec::as_slice) {
                    if seen.contains(&id) {
                        continue;
                    }
                    seen.push(id);
                    let (edge, p, q) = self.segs[id as usize];
                    let (d, _) = crate::geo::seg_project([0.0, 0.0], xy(p), xy(q));
                    if d <= radius_m {
                        out.push(Hit { edge, dist: d as f32 });
                    }
                }
            }
        }
    }
}
