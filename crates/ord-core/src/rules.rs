//! Règles versionnées (T01 §9) : tout paramètre qui change une sortie vit ici, sérialisable, haché
//! par l'empreinte des règles et publié dans `/v1/capabilities`.
//!
//! Incrément 2 : règles d'élévation du MNT seul (pas des stations, presets de D+, adaptation du
//! seuil sur GLO-30) et du référentiel de couverture (couture). Incrément 3 : typologie
//! (paramètres du HMM, couloir, chaînes et segments) ; les tables de la classification sont des
//! constantes (`classification::tables`), couvertes par la même empreinte. Incrément 4 : ouvrages
//! (extension, doutes), correction des ouvrages, constructeur de tablier, comblement. Incrément 5 :
//! sélection des points de rupture.

use ord_domain::elevation::Plausibility;
use ord_domain::request::GainPreset;
use serde::Serialize;

/// Version des règles (`AAAA.MM.n`, doc 02 §6), montée à la main à chaque changement de règle.
// 2026.10.2 : IGN LiDAR HD et repli, adaptation du seuil de D+ sur GLO-30, couture de 150 m.
// 2026.10.3 : typologie (classification v1, HMM tiles-only, segments homogènes).
// 2026.10.4 : ouvrages OSM (graphe des ouvrages, extension, tablier MNS, interpolation, tunnels,
// comblement des trous courts).
// 2026.10.5 : ouvrage apparié à contre-cap rejeté (passages supérieurs croisés).
// 2026.10.6 : état « hors graphe » des routes motorisées fermées au vélo dans le HMM.
// 2026.10.7 : prolongement du tablier jugé sur un MNS de sonde qui ne retombe pas (test unilatéral).
// 2026.10.8 : saut court à une culée, qui n'est pas un saut dans l'ouvrage.
// 2026.10.9 : sélection des points de rupture du mode `input_with_breakpoints` (T04 §6).
// 2026.10.10 : tunnels OSM en série (balcons de moins de 120 m), droite entre portails extérieurs.
// 2026.11.1 : état « hors graphe » rendu avec la typologie de la route fermée au vélo suivie
// (`bicycle_forbidden`, api 1.1).
// 2026.11.2 : heuristiques V1 (MNS sur l'enveloppe LiDAR, détecteurs de tablier et de tunnel,
// ouvrages `heuristic` corrigés, `structure_untagged`).
// 2026.11.3 : rampe d'un pont OSM reprise par le tablier détecté qui le prolonge.
// 2026.11.4 : détecteur de galeries couvertes (plateau bas du MNT, MNS ≈ MNT), ouvrages
// `heuristic` de nature tunnel.
// 2026.11.5 : couvertures lues dans le MNT corrigées en altitude seule (`gap_filled`,
// `elevation_cover_corrected`), sans ouvrage ; passages OSM prioritaires.
// 2026.11.6 : pont des tuiles au-dessus de la trace au sol, bosse du MNT LiDAR (tablier
// interpolé) remplacée par la droite entre les approches (`gap_filled`,
// `elevation_overpass_corrected`, api 1.3).
// 2026.11.7 : garde-fou de plausibilité des valeurs IGN (MNT et MNS) : plancher −50 m et pixels
// mêlés de no-data par le WMS lus comme du no-data, repli comme sur un vrai no-data.
// 2026.11.8 : point de rupture `overpass_crossing` au croisement d'un pont qui enjambe la trace
// au sol (mode `input_with_breakpoints`, api 1.4).
// 2026.11.9 : `surface` brut des tuiles VersaTiles shortbread@1.1 rangé par la table de Valhalla
// (`classification::tables::RAW_SURFACE`, source `tagged`) ; `bicycle` normalisé yes/limited/no.
// 2026.11.10 : `bicycle=no` ne ferme plus que les routes motorisées ; sur une voie non routière
// (track, path, cycleway, footway, steps…), accès par défaut de la classe.
// 2026.11.11 : tunnel heuristique gardé seulement si le MNT, lu en travers de l'axe, est au-dessus
// de la route des deux côtés ; correction sous un pont au-dessus de la trace étendue au terrain
// Mapterhorn mesuré (sonde de 28 m) ; fenêtre de cette correction rognée à la rampe d'un ouvrage
// emprunté au lieu d'être rejetée.
// 2026.11.12 : ouvrage croisé et non suivi seulement si le cap du parcours s'écarte de celui de
// l'ouvrage des deux côtés de l'observation : à une culée, le parcours qui quitte le pont en
// tournant reste apparié (plus de plage non appariée ni de doute `UnmatchedAdjacent`).
// 2026.11.13 : revêtement fin `surface.detail` (api 1.6), troisième colonne de `RAW_SURFACE` ;
// entrées `woodchips` et `fine_gravel` devant `wood` et `gravel`, surface Valhalla inchangée.
// 2026.12.1 : classe de route `road_class` (api 1.20) ; les segments se coupent aussi sur elle, en
// dernier : revêtement, ouvrages et points de rupture inchangés.
pub const RULES_VERSION: &str = "2026.12.1";

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Rules {
    pub elevation: ElevationRules,
    pub coverage: CoverageRules,
    pub typology: TypologyRules,
}

/// Paramètres du map-matching HMM (T03 §5.2), repris d'osm-surface (`src/matcher.rs`) sauf
/// `min_chain_m` [à calibrer].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MatchParams {
    /// Rayon de recherche des candidats.
    pub search_radius_m: f64,
    pub max_candidates: usize,
    /// Écart type de la distance observation–rue (émission `0,5·(d/σ)²`).
    pub sigma_z: f64,
    /// Échelle de la transition `|d_réseau − d_obs| / β`.
    pub beta: f64,
    /// Pas des observations le long du parcours.
    pub step_m: f64,
    /// Coût d'un saut en ligne droite entre deux rues que le réseau ne relie pas.
    pub jump_cost: f64,
    /// Coût d'un passage entre le graphe vélo et l'état « hors graphe » d'une voie fermée au vélo
    /// (autoroute, trunk, `bicycle=no`…), dans un sens ou dans l'autre [à calibrer].
    pub closed_way_cost: f64,
    pub max_jump_m: f64,
    /// Malus d'émission d'un trottoir, d'un escalier ou d'une rue piétonne.
    pub footway_cost: f64,
    /// Chaîne plus courte rejetée en non appariée.
    pub min_chain_m: f64,
    /// Demi-fenêtre du cap du parcours comparé à celui d'un ouvrage apparié.
    pub heading_window_m: f64,
    /// Un ouvrage apparié dont le cap s'écarte davantage de celui du parcours est croisé, pas
    /// suivi : observation non appariée [à calibrer].
    pub max_structure_heading_deg: f64,
}

impl Default for MatchParams {
    fn default() -> Self {
        Self {
            search_radius_m: 40.0,
            max_candidates: 8,
            sigma_z: 5.0,
            beta: 3.0,
            step_m: 10.0,
            jump_cost: 12.0,
            closed_way_cost: 12.0,
            max_jump_m: 60.0,
            footway_cost: 0.75,
            min_chain_m: 50.0,
            heading_window_m: 20.0,
            max_structure_heading_deg: 60.0,
        }
    }
}

/// Règles de la typologie (T03 §4–§8).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TypologyRules {
    pub matcher: MatchParams,
    /// Marge du couloir au-delà du rayon de recherche (`search_radius_m + 60 m`, osm-surface).
    pub corridor_margin_m: f64,
    /// Tronçon au sol apparié plus court absorbé par son voisin le plus long (`MIN_SPAN_M` de tribly).
    pub min_segment_m: f64,
    pub structures: StructureRules,
}

impl Default for TypologyRules {
    fn default() -> Self {
        Self {
            matcher: MatchParams::default(),
            corridor_margin_m: 60.0,
            min_segment_m: 20.0,
            structures: StructureRules::default(),
        }
    }
}

/// Ouvrages et extrémités (T03 §6.2–§6.3).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StructureRules {
    /// Longueur maximale d'un ouvrage suivi dans le graphe des ouvrages (Fréjus routier 12,9 km)
    /// [à calibrer].
    pub max_structure_extent_m: f64,
    /// Tours de lecture de tuiles voisines au plus [à calibrer].
    pub max_extension_rounds: u32,
    /// Tuiles voisines lues au plus, tous tours confondus [à calibrer].
    pub max_extension_tiles: usize,
    /// Voie au sol suivie au-delà d'une culée (marge de vcyclist autour d'un portail).
    pub approach_m: f64,
    /// Une continuation d'ouvrage ou de voie d'approche plus coudée n'est pas suivie [à calibrer].
    pub max_turn_deg: f64,
    /// Portion non appariée à moins de cette distance d'un passage : doute [à calibrer].
    pub doubt_guard_m: f64,
    /// Distance moyenne observation–axe au-delà de laquelle le passage est douteux (3·σ).
    pub far_from_axis_m: f64,
    /// Saut plus long à la culée : doute [à calibrer].
    pub max_end_jump_m: f64,
    /// Un passage atteint une extrémité à moins de cette distance d'axe.
    pub end_reached_m: f64,
    /// Avancée minimale le long de l'axe, en part de la longueur du passage sur le parcours :
    /// en deçà, le parcours croise l'ouvrage au lieu de le suivre (doute) [à calibrer].
    pub min_axis_progress: f64,
}

impl Default for StructureRules {
    fn default() -> Self {
        Self {
            max_structure_extent_m: 20_000.0,
            max_extension_rounds: 4,
            max_extension_tiles: 32,
            approach_m: 100.0,
            max_turn_deg: 60.0,
            doubt_guard_m: 20.0,
            far_from_axis_m: 15.0,
            max_end_jump_m: 20.0,
            end_reached_m: 15.0,
            min_axis_progress: 0.5,
        }
    }
}

impl TypologyRules {
    /// Rayon du couloir de tuiles et de cellules.
    pub fn corridor_radius_m(&self) -> f64 {
        self.matcher.search_radius_m + self.corridor_margin_m
    }
}

/// Règles du référentiel de couverture (T02 §7.3).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CoverageRules {
    /// Couture : point de MNT national à moins de cette distance d'une plage GLO-30 [mesuré :
    /// bande de mélange de Mapterhorn, `MACROTILE_BUFFER_3857`, exploration 05 §1.3].
    pub seam_m: f64,
}

impl Default for CoverageRules {
    fn default() -> Self {
        Self { seam_m: 150.0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ElevationRules {
    /// Pas des stations internes, en mètres (T04 §2.1, `stepM` de vcyclist).
    pub station_step_m: f64,
    /// Heuristiques V1 (T04 §4) : MNS sur l'enveloppe LiDAR, détecteurs de tablier et de tunnel,
    /// ouvrages `heuristic` corrigés (`structure_untagged`).
    pub heuristics: bool,
    /// Détecteur de tablier (LiDAR seul, T04 §4.1), `DeckDetectorOptions.DEFAULT` de vcyclist.
    pub deck_detector: crate::elevation::heuristics::DeckDetectorOptions,
    /// Détecteur de tunnel (profil MNT, T04 §4.2), `TunnelDetectorOptions.DEFAULT` de vcyclist.
    pub tunnel_detector: crate::elevation::heuristics::TunnelDetectorOptions,
    /// Profil en travers d'un tunnel détecté (T04 §4.2, règles 2026.11.11) : MNT lu de part et
    /// d'autre de l'axe, tunnel gardé si le terrain est au-dessus de la route des deux côtés.
    pub tunnel_cross: TunnelCrossRules,
    /// Détecteur de couvertures (galeries, passages inférieurs lus dans le MNT : plateau bas du
    /// MNT, MNS ≈ MNT, T04 §4.2 bis), altitude seule.
    pub gallery_detector: crate::elevation::heuristics::GalleryDetectorOptions,
    pub gain: GainRules,
    pub structures: CorrectionRules,
    pub deck: DeckBuilderRules,
    /// Suite de stations sans altitude comblée linéairement jusqu'à cette longueur (T04 §5.1)
    /// [à calibrer].
    pub gap_fill_max_m: f64,
    pub breakpoints: BreakpointRules,
    /// Garde-fou de plausibilité des valeurs IGN LiDAR HD (T02 §6.2, règles 2026.11.7).
    pub ign_plausibility: IgnPlausibilityRules,
}

/// Garde-fou de plausibilité des couches IGN (décision de l'utilisateur, 2026-11-02 ; T02 §6.2) :
/// une valeur rejetée est lue comme du no-data et se replie comme lui.
///
/// - Plancher −50 m, MNT et MNS : le terrain le plus bas de la couverture LiDAR HD (France
///   métropolitaine) est de l'ordre de −3 m (Moëres, polders, Camargue) ; −50 m laisse de la marge
///   aux carrières et au bruit sans laisser passer un pixel mêlé de no-data (`−9999`) au-delà
///   d'environ 0,5 % de mélange sur un terrain au niveau de la mer.
/// - Pixel mêlé au-dessus du plancher : le carré des 4 voisins s'écarte de plus de
///   `mixed_spread_m` (plus haut − plus bas) **et** un no-data est à moins de 2 pixels du carré.
///   Mesuré sur le cache de banc (11 892 tuiles MNT, 11 693 MNS, 2026-11-02) : tous les carrés
///   d'écart > 20 m (MNT) ou > 50 m (MNS) proches d'un no-data en sont à 1 ou 2 pixels (563 MNT,
///   522 MNS), aucun à 3–6 pixels ; les falaises, toits et arbres (écart > 20 m : 98 104 carrés
///   MNT) en sont loin. Le MNS garde un seuil plus haut : bâti et arbres au bord de l'eau
///   (no-data du MNS) y font des écarts de 20 à 50 m à 2–6 pixels du no-data.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IgnPlausibilityRules {
    pub dtm: Plausibility,
    pub dsm: Plausibility,
}

impl Default for IgnPlausibilityRules {
    fn default() -> Self {
        Self {
            dtm: Plausibility { floor_m: -50.0, mixed_spread_m: 20.0, mixed_ring_px: 2 },
            dsm: Plausibility { floor_m: -50.0, mixed_spread_m: 50.0, mixed_ring_px: 2 },
        }
    }
}

impl ElevationRules {
    /// Fenêtres des détecteurs en nombres entiers (et impairs) de stations, vérifiées au démarrage
    /// (T04 §4.1).
    pub fn validate(&self) -> Result<(), String> {
        self.deck_detector.validate()?;
        self.tunnel_detector.validate()?;
        self.gallery_detector.validate()?;
        if (self.deck_detector.step_m - self.station_step_m).abs() > 1e-9 {
            return Err("deck detector step differs from the station step".into());
        }
        if (self.gallery_detector.step_m - self.station_step_m).abs() > 1e-9 {
            return Err("gallery detector step differs from the station step".into());
        }
        let o = &self.structures.overpass;
        let valid = o.min_angle_deg > 0.0 && o.min_angle_deg <= 90.0 && o.deck_half_width_m > 0.0;
        if !valid {
            return Err("overpass angle must be in (0, 90] degrees and deck half width positive".into());
        }
        if o.mapterhorn_probe_m.is_nan() || o.mapterhorn_probe_m < self.structures.abutment_probe_min_m {
            return Err("overpass Mapterhorn probe must be at least the abutment probe".into());
        }
        let x = &self.tunnel_cross;
        let stride = x.step_m / self.station_step_m;
        if !(x.step_m > 0.0 && (stride - stride.round()).abs() < 1e-9) {
            return Err("tunnel cross step must be a positive whole number of stations".into());
        }
        if x.offsets_m.is_empty() || x.offsets_m.iter().any(|o| o.is_nan() || *o <= 0.0) {
            return Err("tunnel cross offsets must be positive".into());
        }
        if !(x.min_readable_share > 0.0 && x.min_readable_share <= 1.0) {
            return Err("tunnel cross readable share must be in (0, 1]".into());
        }
        Ok(())
    }
}

impl Default for ElevationRules {
    fn default() -> Self {
        Self {
            station_step_m: 5.0,
            heuristics: true,
            deck_detector: Default::default(),
            tunnel_detector: Default::default(),
            tunnel_cross: TunnelCrossRules::default(),
            gallery_detector: Default::default(),
            gain: GainRules::default(),
            structures: CorrectionRules::default(),
            deck: DeckBuilderRules::default(),
            gap_fill_max_m: 100.0,
            breakpoints: BreakpointRules::default(),
            ign_plausibility: IgnPlausibilityRules::default(),
        }
    }
}

/// Profil en travers d'un tunnel détecté sur le MNT (T04 §4.2 ; décision de l'utilisateur,
/// 2026-11-03, après le jugement V1.1). Le détecteur lit une bosse sur l'axe ; au pied d'une
/// falaise, d'un talus ou sous un surplomb, le MNT remonte d'un seul côté de la route, et la bosse
/// n'est pas une montagne au-dessus d'un tunnel. Un tunnel est sous le terrain des deux côtés :
/// tunnel gardé seulement si, de chaque côté, le MNT lu en travers de l'axe dépasse la droite entre
/// les portails (la route) d'au moins `min_height_m`. Bornes physiques, jamais tirées des cas du banc.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TunnelCrossRules {
    /// Distances à l'axe des lectures, de chaque côté : 10 m dépasse la demi-largeur d'un tube
    /// bidirectionnel (≈ 5 m) et l'écart de position de la ligne OSM ; 30 m reste dans la
    /// couverture d'un tunnel que le détecteur exige (15 m au-dessus de la corde dès 100 m des
    /// portails, flancs à 30 %).
    pub offsets_m: Vec<f64>,
    /// Pas des stations lues le long du tunnel, entre ses portails (nombre entier de stations).
    pub step_m: f64,
    /// Hauteur minimale de la médiane d'un côté (MNT − droite entre portails) : gabarit routier
    /// (4,5 m) et voûte, soit le terrain au-dessus de la clé d'un tube ; une route au pied d'un
    /// versant ou d'une falaise a, du côté aval, un terrain au niveau de la route ou plus bas.
    pub min_height_m: f64,
    /// Part minimale de lectures avec altitude de chaque côté ; en deçà, le profil en travers est
    /// illisible et le tunnel n'est pas gardé.
    pub min_readable_share: f64,
}

impl Default for TunnelCrossRules {
    fn default() -> Self {
        Self { offsets_m: vec![10.0, 20.0, 30.0], step_m: 10.0, min_height_m: 5.0, min_readable_share: 0.5 }
    }
}

/// Sélection des points de rupture du mode `input_with_breakpoints` (T04 §6.2) ; toutes les
/// valeurs sont des points de départ [à calibrer].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BreakpointRules {
    /// Événements plus proches fusionnés en un point.
    pub merge_m: f64,
    /// Événement rattaché au point d'entrée le plus proche, sans créer de point.
    pub snap_m: f64,
    /// Rattachement d'un croisement sous un pont (`overpass_crossing`, règles 2026.11.8) : un
    /// point d'entrée à 5 m peut lire une autre altitude que le croisement (bosse ou cuvette du
    /// MNT sous le tablier, `nv-423`) ; seul un point presque confondu le porte.
    pub overpass_snap_m: f64,
    /// Extremum ou rupture de pente abandonné à moins de cette distance d'un point retenu
    /// (entrée, ouvrage, trou, terrain, revêtement). Calibré à 5 m sur `test1..4` (point de
    /// départ de T04 : 20 m) : à 20 m, un sommet remplacé par un point d'entrée voisin fausse
    /// le D+ des points (test1 − 6 %, test2 − 2 %).
    pub min_spacing_m: f64,
    /// Points insérés au plus sur toute fenêtre glissante d'un km.
    pub max_inserted_per_km: usize,
    /// Points insérés au plus sur tout le parcours (borne d'entrée, doc 02 §7).
    pub max_inserted_total: usize,
    /// Tolérance verticale du Douglas-Peucker des ruptures de pente.
    pub grade_tolerance_m: f64,
    /// Longueur minimale de chacune des deux pièces d'une rupture de pente.
    pub grade_min_run_m: f64,
    /// Écart minimal de pente entre les deux pièces, en points de pourcentage.
    pub grade_min_delta_pct: f64,
}

impl Default for BreakpointRules {
    fn default() -> Self {
        Self {
            merge_m: 5.0,
            snap_m: 5.0,
            overpass_snap_m: 0.5,
            min_spacing_m: 5.0,
            max_inserted_per_km: 20,
            max_inserted_total: 16_000,
            grade_tolerance_m: 2.0,
            grade_min_run_m: 50.0,
            grade_min_delta_pct: 2.0,
        }
    }
}

/// Correction des ouvrages OSM (T04 §3.1, §3.3).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CorrectionRules {
    /// Sonde de culée et de portail au-delà de chaque extrémité : `max(min, pixels × pixel lu)`
    /// [à calibrer] (10 m sur IGN z15, ≈ 30 m sur Mapterhorn z12 ; `refreshM` de vcyclist).
    pub abutment_probe_min_m: f64,
    pub abutment_probe_pixels: f64,
    /// Pente au-delà de laquelle la droite d'un tunnel est signalée (`maxChordGrade` de vcyclist).
    pub max_tunnel_chord_grade: f64,
    /// Pente au-delà de laquelle la droite d'un pont est signalée (`maxSlopeP95` de vcyclist).
    pub max_bridge_chord_grade: f64,
    /// Tunnels OSM consécutifs séparés par un tronçon à l'air libre plus court (balcon non tagué
    /// d'une route en falaise, où le MNT lit la paroi) : une série, droite entre ses portails
    /// extérieurs (T04 §3.1 ; décision de l'utilisateur, 2026-11-01 ; spans de vcyclist).
    pub tunnel_series_gap_m: f64,
    /// Pont des tuiles au-dessus de la trace au sol (T04 §3.4, règles 2026.11.6) : le MNT LiDAR,
    /// interpolé sous le tablier, y lit une bosse, remplacée par la droite entre les approches.
    pub overpass: OverpassRules,
}

/// Pont au-dessus de la trace (T04 §3.4) : bornes tirées de la géométrie d'un ouvrage, jamais des
/// cas du banc.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OverpassRules {
    /// Demi-largeur maximale d'un tablier porté par une seule ligne OSM : 2 × 3 voies, bandes
    /// d'arrêt et trottoirs ≈ 30 m (une chaussée séparée est cartographiée par deux lignes).
    pub deck_half_width_m: f64,
    /// Angle minimal entre la trace et le pont : en deçà, la trace longe le pont (ou est dessus) ;
    /// un pont qui enjambe une voie la croise franchement. Emprise sur la trace bornée à
    /// `deck_half_width_m / sin(angle)`, ≈ 44 m à 20°.
    pub min_angle_deg: f64,
    /// Un croisement plus proche d'une extrémité réelle de la ligne du pont est sa culée : la trace
    /// y rejoint le pont ou le frôle, elle ne passe pas dessous. Moitié de la plus petite ouverture
    /// sous tablier d'une voie cyclable (≈ 2 m de piste ; le way du pont peut n'être pas plus long
    /// que l'ouverture).
    pub end_clearance_m: f64,
    /// Bosse minimale au-dessus de la droite entre approches pour corriger : rugosité du MNT LiDAR
    /// sur une chaussée (≈ 1 m, comme l'approche lisse du détecteur de couverture, T04 §4.2 bis).
    pub min_bump_m: f64,
    /// Sonde au-delà de l'emprise sur le terrain Mapterhorn mesuré (règles 2026.11.11) : le MNT
    /// de Mapterhorn (z12, pixel de 12 à 14 m en France métropolitaine) étale la bosse d'un pixel
    /// de part et d'autre par l'interpolation bilinéaire ; sonde de `abutment_probe_pixels` (2)
    /// pixels de 14 m, comme les culées (`max(min, pixels × pixel lu)`, T04 §3.1).
    pub mapterhorn_probe_m: f64,
}

impl Default for OverpassRules {
    fn default() -> Self {
        Self {
            deck_half_width_m: 15.0,
            min_angle_deg: 20.0,
            end_clearance_m: 1.0,
            min_bump_m: 1.0,
            mapterhorn_probe_m: 28.0,
        }
    }
}

impl Default for CorrectionRules {
    fn default() -> Self {
        Self {
            abutment_probe_min_m: 10.0,
            abutment_probe_pixels: 2.0,
            max_tunnel_chord_grade: 0.12,
            max_bridge_chord_grade: 0.10,
            tunnel_series_gap_m: 120.0,
            overpass: OverpassRules::default(),
        }
    }
}

/// Constructeur de tablier (T04 §3.2), portage de `DeckProfileBuilder` de vcyclist ; valeurs de
/// `DeckDetectorOptions.DEFAULT` sauf mention.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeckBuilderRules {
    /// MNH au-dessus duquel une station a un sursol (`deckMnhM`).
    pub deck_mnh_m: f64,
    /// Part minimale de stations avec sursol pour lire un tablier [à calibrer].
    pub min_deck_presence: f64,
    /// Creux du MNT sous l'axe, sous la plus basse des sondes, qui fait un canyon (`minCanyonDropM`).
    pub min_canyon_drop_m: f64,
    /// Tolérance de `MNT > MNS` (station traitée comme haute ; `mntAboveMnsToleranceM`).
    pub mnt_above_mns_tolerance_m: f64,
    /// Fenêtre de la médiane du MNS (`surfaceMedianWindowM`).
    pub surface_median_window_m: f64,
    /// Fenêtre de la rugosité, RMS de `MNS − médiane` (`roughnessWindowM`).
    pub roughness_window_m: f64,
    /// Station propre : rugosité maximale sur la fenêtre sous ce seuil (`maxRoughnessM`).
    pub max_roughness_m: f64,
    /// Plafond de pente du profil (`maxSlopeP95`).
    pub max_slope: f64,
    /// Rampe sonde–ancre plus raide : profil abandonné [à calibrer].
    pub max_ramp_grade: f64,
    /// Part maximale de stations dont le tablier passe sous `MNT − tolérance` [à calibrer].
    pub max_below_ground_share: f64,
}

impl Default for DeckBuilderRules {
    fn default() -> Self {
        Self {
            deck_mnh_m: 1.0,
            min_deck_presence: 0.30,
            min_canyon_drop_m: 3.0,
            mnt_above_mns_tolerance_m: 0.5,
            surface_median_window_m: 25.0,
            roughness_window_m: 35.0,
            max_roughness_m: 0.8,
            max_slope: 0.10,
            max_ramp_grade: 0.15,
            max_below_ground_share: 0.10,
        }
    }
}

/// Seuil d'hystérésis et demi-largeur du lissage privé de chaque preset (T04 §5.4,
/// `ElevationGainOptions.kt` de vcyclist).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct PresetParams {
    pub threshold_m: f64,
    pub smoothing_m: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GainRules {
    pub raw: PresetParams,
    pub dem: PresetParams,
    pub barometric: PresetParams,
    pub gps: PresetParams,
    /// Seuil sur GLO-30, un MNS (BRouter ≈ 10 m sur SRTM, exploration 04 §5) [à calibrer].
    pub glo30_threshold_m: f64,
    /// Plages GLO-30 : trous plus courts fermés, plages plus courtes écartées [à calibrer].
    pub glo30_min_range_m: f64,
}

impl Default for GainRules {
    fn default() -> Self {
        Self {
            raw: PresetParams { threshold_m: 0.0, smoothing_m: 0.0 },
            dem: PresetParams { threshold_m: 3.0, smoothing_m: 30.0 },
            barometric: PresetParams { threshold_m: 2.0, smoothing_m: 15.0 },
            gps: PresetParams { threshold_m: 10.0, smoothing_m: 50.0 },
            glo30_threshold_m: 10.0,
            glo30_min_range_m: 200.0,
        }
    }
}

impl GainRules {
    pub fn preset(&self, preset: GainPreset) -> PresetParams {
        match preset {
            GainPreset::Raw => self.raw,
            GainPreset::Dem => self.dem,
            GainPreset::Barometric => self.barometric,
            GainPreset::Gps => self.gps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Empreinte des règles et des tables de classification : une modification sans changement de
    /// `RULES_VERSION` casse ce test (T03 §7). Mettre à jour les deux dans le même commit.
    #[test]
    fn default_detector_windows_are_valid() {
        assert_eq!(Rules::default().elevation.validate(), Ok(()));
    }

    #[test]
    fn rules_fingerprint() {
        let text = format!("{:?}|{}", Rules::default(), crate::classification::tables::canonical());
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in text.bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!((RULES_VERSION, format!("{hash:016x}")), ("2026.12.1", "c5317be6d314b645".to_owned()));
    }
}
