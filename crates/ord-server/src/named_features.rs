//! Objets nommés le long d'un parcours (`options.named_features`, api 1.18, ledger tribly `OPS-84`) : cols, selles
//! et sommets, lieux et stations, lus dans la table `.ordn` d'`ord-graph-build named`, chargée en entier au
//! démarrage, et cherchés autour de la trace de chaque requête.
//!
//! L'altitude MNT de chaque objet rendu (`ele_dem`) est lue **à la requête**, sur le terrain du profil de la requête :
//! celui de `points[].ele`, donc comparable à l'altitude du haut d'une montée, et dans les tuiles que la requête vient
//! de lire. La lire à l'extraction demanderait des millions de tuiles Mapterhorn en ligne pour la planète.
//!
//! Licence : la table est une base dérivée ODbL ; elle reste dans le service. Une réponse ne rend que les objets
//! proches du parcours (200 km au plus), comme un résultat de géocodage, sous l'attribution OpenStreetMap que
//! `/v1/attribution` porte déjà.

use std::path::Path;
use std::sync::Arc;

use ord_domain::catalog::{DataVersion, SourceRole};
use ord_domain::ctx::RequestCtx;
use ord_domain::elevation::TerrainReader;
use ord_domain::LatLon;
use ord_graph::named::{NamedIndex, NamedKind, OsmType};

use crate::config::GeneratorConfig;
use crate::dto::{NamedFeatureTypeV1, NamedFeatureV1, OsmTypeV1};
use crate::generator::iso8601;

/// Écart au plus, en mètres, d'un objet posé sur une voie du graphe pour qu'il soit dit sur le parcours
/// (`on_route`) : la tolérance d'une trace dessinée sur la route ou d'un GPS.
pub const ON_ROUTE_M: f64 = 25.0;
/// Nom de la source dans `meta.data_versions.named_features`.
pub const SOURCE: &str = "osm-named-features";

pub fn type_v1(kind: NamedKind) -> NamedFeatureTypeV1 {
    match kind {
        NamedKind::Pass => NamedFeatureTypeV1::Pass,
        NamedKind::Saddle => NamedFeatureTypeV1::Saddle,
        NamedKind::Peak => NamedFeatureTypeV1::Peak,
        NamedKind::WinterSports => NamedFeatureTypeV1::WinterSports,
        NamedKind::Town => NamedFeatureTypeV1::Town,
        NamedKind::Village => NamedFeatureTypeV1::Village,
        NamedKind::Hamlet => NamedFeatureTypeV1::Hamlet,
        NamedKind::Locality => NamedFeatureTypeV1::Locality,
    }
}

/// La table chargée et sa version.
#[derive(Debug)]
pub struct NamedFeatures {
    index: NamedIndex,
    version: DataVersion,
}

impl NamedFeatures {
    pub fn from_index(index: NamedIndex) -> Self {
        let h = *index.header();
        let version = DataVersion {
            source: SOURCE,
            id: Some(format!("{:016x}", index.digest())),
            date: (h.replication_timestamp > 0).then(|| iso8601(h.replication_timestamp)),
            zoom: None,
            products: Vec::new(),
            role: SourceRole::Primary,
            indicative: false,
        };
        Self { index, version }
    }

    pub fn open(path: &Path) -> Result<Self, ord_graph::named::NamedError> {
        NamedIndex::open(path).map(Self::from_index)
    }

    /// La table de la configuration : `generator.named_features`, sinon le graphe avec l'extension `.ordn`. Un
    /// fichier déduit du graphe et absent n'est pas une erreur ; un fichier illisible éteint l'option (journal
    /// d'erreur), jamais le service.
    pub fn load(config: &GeneratorConfig) -> Option<Arc<Self>> {
        let path = config.named_features_path()?;
        if config.named_features.is_none() && !path.exists() {
            tracing::info!(path = %path.display(), "pas de table des objets nommés : option named_features éteinte");
            return None;
        }
        match Self::open(&path) {
            Ok(t) => {
                tracing::info!(
                    path = %path.display(),
                    features = t.index.features().len(),
                    data_date = t.version.date.as_deref().unwrap_or("?"),
                    "table des objets nommés chargée"
                );
                Some(Arc::new(t))
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "table des objets nommés illisible : option named_features éteinte");
                None
            }
        }
    }

    pub fn version(&self) -> &DataVersion {
        &self.version
    }

    pub fn len(&self) -> usize {
        self.index.features().len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.features().is_empty()
    }

    /// Les objets dans le rayon de leur type autour du parcours `points` (ordre du client), un par passage, par
    /// distance le long du parcours, sans altitude MNT (`with_dem`). Les distances suivent la préparation du
    /// pipeline : doublons consécutifs écartés, somme des distances orthodromiques (l'échelle de `points[].d_m`).
    pub fn along(&self, points: &[LatLon]) -> Vec<NamedFeatureV1> {
        let prepared = ord_core::prepare::prepare(points, f64::INFINITY);
        let pts: Vec<(f64, f64)> = prepared.samples.iter().map(|s| (s.at.lat, s.at.lon)).collect();
        let d: Vec<f64> = prepared.samples.iter().map(|s| s.d_m).collect();
        let round = |v: f64, k: f64| (v * k).round() / k;
        self.index
            .along(&pts, &d)
            .into_iter()
            .map(|p| {
                let f = &self.index.features()[p.feature];
                NamedFeatureV1 {
                    kind: type_v1(f.kind),
                    name: f.name.clone(),
                    name_fr: f.name_fr.clone(),
                    ele: f.ele_m(),
                    ele_dem: None,
                    ele_dem_origin: None,
                    osm_type: match f.osm_type {
                        OsmType::Node => OsmTypeV1::Node,
                        OsmType::Way => OsmTypeV1::Way,
                        OsmType::Relation => OsmTypeV1::Relation,
                    },
                    osm_id: f.id,
                    wikidata: f.wikidata.clone(),
                    lat: f.lat_deg(),
                    lon: f.lon_deg(),
                    d_m: round(p.d_m, 100.0),
                    offset_m: round(p.offset_m, 10.0),
                    on_way: f.on_way,
                    on_route: f.on_way && p.offset_m <= ON_ROUTE_M,
                }
            })
            .collect()
    }
}

/// Lit l'altitude MNT de chaque objet sur `terrain` (le lecteur du profil de la requête), au décimètre. Une tuile en
/// échec ou sans donnée laisse `ele_dem` absent ; jamais une erreur.
pub async fn with_dem(features: &mut [NamedFeatureV1], terrain: &dyn TerrainReader, ctx: &RequestCtx) {
    if features.is_empty() {
        return;
    }
    let pts: Vec<LatLon> = features.iter().map(|f| LatLon::new(f.lat, f.lon)).collect();
    let samples = terrain.sample_terrain(&pts, ctx).await;
    for (f, s) in features.iter_mut().zip(samples) {
        if let Some(e) = s.ele {
            f.ele_dem = Some((f64::from(e) * 10.0).round() / 10.0);
            f.ele_dem_origin = Some(s.origin);
        }
    }
}
