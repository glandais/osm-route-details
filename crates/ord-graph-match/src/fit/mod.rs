//! Recaler une ligne quelconque sur le graphe vélo, dans le sens où elle est donnée (`POST /v1/router/match`, note
//! `docs/design/technique/ord-match-lot1.md`, §2 à §5).
//!
//! Trois temps : un Viterbi apparie la ligne à des arêtes **sans tenir compte du sens de circulation** (§2) ; les
//! morceaux sont reliés entre eux quand un chemin légal court existe (§3) ; chaque suite d'arêtes à contresens est
//! remplacée par le plus court chemin légal qui reste près de la ligne (§4). Ce qui n'a pas de voie dessous est rendu
//! tel que reçu et marqué.
//!
//! Déterministe : aucune itération sur une table de hachage, des identifiants triés, des égalités départagées par
//! l'identifiant. Les points de la ligne ne sont jamais journalisés.

mod emit;
mod geom;
mod route;
mod splice;
#[cfg(test)]
mod tests;
mod viterbi;

use ord_graph::mmap::MappedGraph;
use ord_graph::view::ViewKind;

use crate::geo::{dist, seg_project, Frame, P2};
use crate::index::Near;
use emit::Prep;
use geom::{simplify, Ctx, Tags};
use viterbi::Sample;

// --- Constantes de la note (mesurées sur 807 traces, 49 909 km ; voir le dépôt Pédalons, API-317) ------------------

/// Pas des points d'appariement le long de la ligne simplifiée, au plus, m : assez fin pour suivre un carrefour, assez
/// large pour tenir 100 ms sur 50 km.
pub const SAMPLE_STEP_M: f64 = 20.0;
/// Tolérance de la simplification de Douglas-Peucker de la ligne reçue, m : sous le bruit d'une trace GPS.
pub const SIMPLIFY_M: f64 = 5.0;
/// Candidats gardés par point : les plus proches. Au-delà, ce ne sont que des voies parallèles.
pub const CANDIDATES_MAX: usize = 8;
/// Rayon de recherche des candidats, m : la largeur d'un carrefour, pas plus (une autre rue n'est plus candidate).
pub const CANDIDATE_RADIUS_M: f64 = 15.0;
/// Écart-type de l'émission, m : `(d / σ)² / 2`.
pub const EMISSION_SIGMA_M: f64 = 4.5;
/// Échelle de la transition : `|réseau − ligne| / 5` : un mètre d'écart coûte moins qu'un écart de voie.
pub const TRANSITION_SCALE_M: f64 = 5.0;
/// Plafond de la distance réseau entre deux points : `3 × pas + 60 m` (coefficient du pas).
pub const TRANSITION_CAP_FACTOR: f64 = 3.0;
/// Plafond de la distance réseau entre deux points, partie fixe, m.
pub const TRANSITION_CAP_BASE_M: f64 = 60.0;
/// Les états au-delà de `meilleur + 60` sont abandonnés : le faisceau qui tient la durée sans changer le résultat.
pub const BEAM: f64 = 60.0;
/// Un aller-retour sur une arête de moins de cela est du bruit et disparaît, m.
pub const SPUR_NOISE_M: f64 = 15.0;
/// Raccord entre deux morceaux : au plus `1,5 × vol d'oiseau + 300 m` (coefficient).
pub const JOIN_FACTOR: f64 = 1.5;
/// Raccord entre deux morceaux, partie fixe, m.
pub const JOIN_BASE_M: f64 = 300.0;
/// Raccord entre deux morceaux : la portion reçue entre eux ne s'en écarte pas de plus que cela, m ; sinon elle reste
/// telle que reçue (une boucle hors réseau qui revient près de son départ).
pub const JOIN_STRAY_M: f64 = 200.0;
/// Les quatre passes du contournement : marge de chaque côté des interdits (m) et ajout accepté (m, infini : sans
/// seuil). Doublent environ à chaque passe : on règle d'abord le local, on n'élargit que si nécessaire.
pub const PASSES: [(f64, f64); 4] = [(30.0, 60.0), (100.0, 150.0), (300.0, 500.0), (600.0, f64::INFINITY)];
/// Une arête dont tous les points sont à cela de la fenêtre est « près » (la chaussée d'en face), m.
pub const TUBE_NEAR_M: f64 = 40.0;
/// Simplification de la ligne de la fenêtre pour mesurer la proximité, m.
pub const TUBE_SIMPLIFY_M: f64 = 2.0;
/// Coût d'une arête près de la fenêtre.
pub const COST_NEAR: f64 = 1.2;
/// Coût d'une arête loin de la fenêtre : on ne part pas à l'aventure.
pub const COST_FAR: f64 = 5.0;
/// Coût supplémentaire d'une arête que la vue du type de sortie refuse.
pub const COST_OUT_OF_VIEW: f64 = 3.0;
/// Plafond du coût d'une recherche : `3 × fenêtre + 12 km` (coefficient de la fenêtre).
pub const SEARCH_CAP_FACTOR: f64 = 3.0;
/// Plafond du coût d'une recherche, partie fixe, m.
pub const SEARCH_CAP_BASE_M: f64 = 12_000.0;
/// À pied : la fenêtre a au plus cela d'interdit, m (3,9 % des traces mesurées).
pub const FOOT_MAX_FORBIDDEN_M: f64 = 200.0;
/// À pied : le contournement ajouterait plus que cela, m.
pub const FOOT_MIN_ADDED_M: f64 = 300.0;
/// À pied : et plus que cela fois l'interdit.
pub const FOOT_RATIO: f64 = 3.0;
/// Détour : plus de cela d'ajout, m.
pub const DETOUR_ADDED_M: f64 = 300.0;
/// Détour : ou plus de cela d'écart à la ligne reçue, m.
pub const DETOUR_DEVIATION_M: f64 = 200.0;
/// Le drapeau d'arrêt est lu tous les `1 024` nœuds d'un Dijkstra.
pub const STOP_EVERY_NODES: usize = 1024;

/// Sorte d'un drapeau (liste ouverte côté contrat).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagKind {
    /// Passage à contresens gardé, parce que le contourner coûterait trop.
    OnFoot,
    /// Passage à contresens gardé faute de tout chemin légal.
    WrongWay,
    /// Aucune voie sous la ligne, ou morceaux impossibles à relier : la portion est rendue telle que reçue.
    OffNetwork,
    /// Chemin légal nettement plus long ou éloigné.
    Detour,
}

impl FlagKind {
    /// Le nom du contrat.
    pub fn name(self) -> &'static str {
        match self {
            Self::OnFoot => "on_foot",
            Self::WrongWay => "wrong_way",
            Self::OffNetwork => "off_network",
            Self::Detour => "detour",
        }
    }
}

/// Un passage à signaler : points `from` à `to` de la ligne rendue, bornes comprises.
#[derive(Clone, Debug, PartialEq)]
pub struct FitFlag {
    pub kind: FlagKind,
    pub from: u32,
    pub to: u32,
    /// Longueur du passage dans la ligne rendue, m.
    pub length_m: f64,
    /// Longueur ajoutée (`Detour`) ou détour évité (`OnFoot`, absent s'il n'y a pas de chemin légal), m ; absent sinon.
    pub added_m: Option<f64>,
}

/// Une ligne recalée.
#[derive(Clone, Debug)]
pub struct Fitted {
    /// Points rendus `(lat, lon)` en degrés : continus, sans doublon.
    pub points: Vec<(f64, f64)>,
    /// Longueur de la ligne rendue, m.
    pub distance_m: f64,
    /// Longueur hors revêtement, m (même règle que `/v1/router/route`).
    pub offroad_m: f64,
    /// Plages d'indices de points hors revêtement (même règle que `/v1/router/route`).
    pub unpaved: Vec<[u32; 2]>,
    /// Triés par `from`.
    pub flags: Vec<FitFlag>,
}

/// Rayon à donner à un [`crate::LineIndex`] bâti sur la ligne **reçue** : l'appariement cherche autour de la ligne
/// simplifiée, à [`SIMPLIFY_M`] d'elle au plus.
pub const INDEX_RADIUS_M: f64 = CANDIDATE_RADIUS_M + SIMPLIFY_M;

/// Issue d'un ajustement.
#[derive(Clone, Debug)]
pub enum FitOutcome {
    /// L'appelant a demandé l'arrêt.
    Stopped,
    /// Aucune arête appariée (ou ligne de moins de deux points distincts).
    NothingMatched,
    Fitted(Fitted),
}

/// Recale `line` (`(lat, lon)` en degrés, déjà dans le sens voulu) sur le graphe. `view` est la vue du type de sortie,
/// `stop` est lu à chaque point apparié et tous les [`STOP_EVERY_NODES`] nœuds d'un Dijkstra.
pub fn fit_line(
    gf: &MappedGraph,
    idx: &dyn Near,
    view: ViewKind,
    line: &[(f64, f64)],
    stop: &dyn Fn() -> bool,
) -> FitOutcome {
    match fit_inner(gf, idx, view, line, stop) {
        Ok(Some(f)) => FitOutcome::Fitted(f),
        Ok(None) => FitOutcome::NothingMatched,
        Err(geom::Stopped) => FitOutcome::Stopped,
    }
}

fn fit_inner(
    gf: &MappedGraph,
    idx: &dyn Near,
    view: ViewKind,
    line: &[(f64, f64)],
    stop: &dyn Fn() -> bool,
) -> Result<Option<Fitted>, geom::Stopped> {
    if line.len() < 2 {
        return Ok(None);
    }
    // Repère plan centré sur la boîte de la ligne.
    let (mut lat0, mut lat1, mut lon0, mut lon1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for p in line {
        lat0 = lat0.min(p.0);
        lat1 = lat1.max(p.0);
        lon0 = lon0.min(p.1);
        lon1 = lon1.max(p.1);
    }
    // Une ligne à cheval sur l'antiméridien n'a pas de repère plan : l'étaler demanderait des milliards de points.
    if lon1 - lon0 > 180.0 {
        return Ok(None);
    }
    let fr = Frame::new((lat0 + lat1) / 2.0, (lon0 + lon1) / 2.0);
    let mut pts: Vec<P2> = line.iter().map(|p| fr.xy(p.0, p.1)).collect();
    pts.dedup();
    if pts.len() < 2 {
        return Ok(None);
    }
    let prep = prepare(&pts);
    let ctx = Ctx::new(gf, view, fr, stop);
    let pieces = viterbi::run(&ctx, idx, &prep.samples)?;
    if pieces.is_empty() {
        return Ok(None);
    }
    let mut tags = Tags::default();
    let mut chains = splice::join(&ctx, pieces, &prep.samples)?;
    for c in &mut chains {
        c.legs = splice::splice(&ctx, std::mem::take(&mut c.legs), &mut tags)?;
    }
    chains.retain(|c| !c.legs.is_empty());
    if chains.is_empty() {
        return Ok(None);
    }
    Ok(Some(emit::emit(&ctx, &prep, &chains, &tags)))
}

/// La ligne simplifiée à 5 m et ses points d'appariement, un tous les 20 m au plus.
fn prepare(line: &[P2]) -> Prep {
    let kept = simplify(line, SIMPLIFY_M);
    let mut samples = vec![Sample { p: line[kept[0]], s: 0.0, seg: 0 }];
    let mut seg_start = vec![0.0];
    let mut acc = 0.0;
    for (k, w) in kept.windows(2).enumerate() {
        let (a, b) = (line[w[0]], line[w[1]]);
        let l = dist(a, b);
        let n = (l / SAMPLE_STEP_M).ceil().max(1.0) as usize;
        for i in 1..=n {
            let t = i as f64 / n as f64;
            samples.push(Sample {
                p: [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t],
                s: acc + l * t,
                seg: k,
            });
        }
        acc += l;
        seg_start.push(acc);
    }
    // Abscisse de chaque point reçu sur la ligne simplifiée.
    let mut orig_s = vec![0.0; line.len()];
    for (k, w) in kept.windows(2).enumerate() {
        orig_s[w[0]] = seg_start[k];
        for j in w[0] + 1..w[1] {
            orig_s[j] = seg_start[k] + seg_project(line[j], line[w[0]], line[w[1]]).1;
        }
        orig_s[w[1]] = seg_start[k + 1];
    }
    Prep { line: line.to_vec(), kept, orig_s, samples }
}
