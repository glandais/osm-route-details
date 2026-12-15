//! Objets nommés le long d'un parcours (`.ordn`, ledger tribly `OPS-84`) : cols, selles et sommets (`API-281`),
//! lieux et stations (`API-282`). Ils nomment une montée là où l'auteur du parcours n'a posé aucun waypoint : au
//! sommet (« Col du Galibier », « Montée de L'Alpe d'Huez ») et au pied (le versant, « par Luz-Saint-Sauveur »).
//!
//! Objets retenus, s'ils portent un `name` :
//! - nœuds `mountain_pass=yes`, `natural=saddle` (et l'ancien `natural=col`), `natural=peak` ;
//! - nœuds `place=town|village|hamlet|locality` (le nœud est au centre du bourg) ;
//! - stations : `landuse=winter_sports` (nœud, way ou relation) et relations `site=piste`, une way ou une relation
//!   réduite au centre de ses nœuds.
//!
//! Avec `name:fr` (s'il diffère), `ele`, `wikidata` et l'identifiant OSM (type et numéro). Un nœud qui porte
//! plusieurs de ces étiquettes prend le premier type de `NamedKind` (un col étiqueté aussi `place=locality` est un
//! col).
//!
//! Le fichier est **commun à toutes les vues** : il ne dépend que de l'extrait (taille, empreinte et date de
//! réplication recopiées dans l'en-tête), pas d'un graphe ni d'une vue. Un nœud y est marqué `on_way` quand une
//! way gardée par le graphe vélo (`attrs::classify`) le référence : un `mountain_pass` est d'ordinaire posé sur la
//! route à son point haut, mais certains sont sur un sentier ou dessinés à côté.
//!
//! Licence : la table complète est une base dérivée ODbL. Le service ne la rend jamais en bloc : seulement les
//! objets proches d'un parcours (`NamedIndex::along`), comme un résultat de géocodage, sous l'attribution
//! OpenStreetMap.
//!
//! Format 1 (petit-boutiste) : en-tête de 64 octets, `n` enregistrements de 40 octets triés par `(type OSM,
//! identifiant)`, le bloc des chaînes (UTF-8), puis l'empreinte xxh3 de tout ce qui précède.

use std::path::Path;
use std::sync::Mutex;

use xxhash_rust::xxh3::xxh3_64;

use crate::attract::IdFilter;
use crate::build::{BuildError, ElementSink, OsmRelation, OsmSource, OsmWay, SourceMeta};

pub const NAMED_MAGIC: [u8; 8] = *b"ORDNAMED";
pub const NAMED_MAJOR: u16 = 1;
pub const NAMED_MINOR: u16 = 0;
const HEADER_LEN: usize = 64;
const RECORD_LEN: usize = 40;
const NO_ELE: i32 = i32::MIN;
const FLAG_ON_WAY: u8 = 1;
/// Bits 1 et 2 des drapeaux : le type d'élément OSM.
const TYPE_SHIFT: u8 = 1;
/// Une chaîne d'au plus `u16::MAX` octets ; au-delà, l'objet est écarté à l'extraction.
const MAX_STR: usize = u16::MAX as usize;

/// Rayon de recherche des cols, selles et sommets, en mètres.
pub const RELIEF_RADIUS_M: f64 = 300.0;
/// Rayon de recherche des lieux et des stations, en mètres : leur point est au centre du bourg ou de la station,
/// souvent à l'écart de la route.
pub const PLACE_RADIUS_M: f64 = 1_000.0;

#[derive(Debug, thiserror::Error)]
pub enum NamedError {
    #[error("fichier des objets nommés tronqué : {0}")]
    Truncated(String),
    #[error("ce n'est pas un fichier d'objets nommés (signature)")]
    BadMagic,
    #[error("version majeure {0} du fichier d'objets nommés non gérée")]
    UnsupportedMajor(u16),
    #[error("fichier d'objets nommés corrompu : {0}")]
    Corrupt(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

fn corrupt(s: impl Into<String>) -> NamedError {
    NamedError::Corrupt(s.into())
}

/// Type d'un objet nommé, par priorité décroissante quand un élément en porte plusieurs. L'ordre des codes est figé
/// par le format 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NamedKind {
    /// `mountain_pass=yes` : un col routier ou de sentier, posé sur la voie à son point haut.
    Pass = 0,
    /// `natural=saddle`, ou l'ancien `natural=col` : un col du relief, pas forcément sur une voie.
    Saddle = 1,
    /// `natural=peak`.
    Peak = 2,
    /// `landuse=winter_sports` ou `site=piste` : une station.
    WinterSports = 3,
    /// `place=town`.
    Town = 4,
    /// `place=village`.
    Village = 5,
    /// `place=hamlet`.
    Hamlet = 6,
    /// `place=locality` : un lieu-dit.
    Locality = 7,
}

impl NamedKind {
    pub const ALL: [Self; 8] = [
        Self::Pass,
        Self::Saddle,
        Self::Peak,
        Self::WinterSports,
        Self::Town,
        Self::Village,
        Self::Hamlet,
        Self::Locality,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Saddle => "saddle",
            Self::Peak => "peak",
            Self::WinterSports => "winter_sports",
            Self::Town => "town",
            Self::Village => "village",
            Self::Hamlet => "hamlet",
            Self::Locality => "locality",
        }
    }

    /// Rayon de recherche autour de la trace : `RELIEF_RADIUS_M` pour le relief, `PLACE_RADIUS_M` pour un lieu.
    pub fn radius_m(self) -> f64 {
        match self {
            Self::Pass | Self::Saddle | Self::Peak => RELIEF_RADIUS_M,
            _ => PLACE_RADIUS_M,
        }
    }

    fn from_code(c: u8) -> Option<Self> {
        Self::ALL.get(usize::from(c)).copied()
    }
}

/// Type d'élément OSM d'un objet. L'ordre des codes est figé par le format 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OsmType {
    Node = 0,
    Way = 1,
    Relation = 2,
}

impl OsmType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Way => "way",
            Self::Relation => "relation",
        }
    }

    fn from_code(c: u8) -> Option<Self> {
        [Self::Node, Self::Way, Self::Relation].get(usize::from(c)).copied()
    }
}

/// Le type d'un élément selon ses étiquettes, le plus prioritaire s'il en porte plusieurs. Une way ou une relation
/// n'est qu'une station ; `site=piste` ne vaut que pour une relation.
pub fn kind_of<'a>(
    tags: impl IntoIterator<Item = (&'a str, &'a str)>,
    element: OsmType,
) -> Option<NamedKind> {
    let mut best: Option<NamedKind> = None;
    for (k, v) in tags {
        let kind = match (k, v, element) {
            ("landuse", "winter_sports", _) => NamedKind::WinterSports,
            ("site", "piste", OsmType::Relation) => NamedKind::WinterSports,
            (_, _, OsmType::Way | OsmType::Relation) => continue,
            ("mountain_pass", "yes", _) => NamedKind::Pass,
            ("natural", "saddle" | "col", _) => NamedKind::Saddle,
            ("natural", "peak", _) => NamedKind::Peak,
            ("place", "town", _) => NamedKind::Town,
            ("place", "village", _) => NamedKind::Village,
            ("place", "hamlet", _) => NamedKind::Hamlet,
            ("place", "locality", _) => NamedKind::Locality,
            _ => continue,
        };
        best = Some(best.map_or(kind, |b| b.min(kind)));
    }
    best
}

/// Altitude d'une étiquette `ele`, en mètres : un nombre, éventuellement suivi de ` m` ; la virgule décimale est
/// admise. Les pieds, les plages (`1200-1300`), les valeurs hors de [-500, 9000] et le reste donnent `None`.
pub fn parse_ele(raw: &str) -> Option<f64> {
    let s = raw.trim();
    let s = s.strip_suffix('m').map_or(s, str::trim_end);
    if s.is_empty() || s.contains(char::is_whitespace) {
        return None;
    }
    let body = s.strip_prefix('-').unwrap_or(s);
    if body.is_empty() || !body.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',') {
        return None;
    }
    if body.chars().filter(|&c| c == '.' || c == ',').count() > 1
        || !body.starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    let v: f64 = s.replace(',', ".").parse().ok()?;
    (v.is_finite() && (-500.0..=9000.0).contains(&v)).then_some(v)
}

/// Un objet nommé.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedFeature {
    pub osm_type: OsmType,
    /// Identifiant OSM de l'élément.
    pub id: i64,
    /// Position en décimicro-degrés : le nœud, ou le centre des nœuds d'une way ou d'une relation.
    pub lat: i32,
    pub lon: i32,
    pub kind: NamedKind,
    /// Une way du graphe vélo passe par ce nœud (toujours faux pour une way ou une relation).
    pub on_way: bool,
    /// Altitude de l'étiquette `ele`, en décimètres.
    pub ele_dm: Option<i32>,
    pub name: String,
    pub name_fr: Option<String>,
    pub wikidata: Option<String>,
}

impl NamedFeature {
    pub fn ele_m(&self) -> Option<f64> {
        self.ele_dm.map(|d| f64::from(d) / 10.0)
    }
    pub fn lat_deg(&self) -> f64 {
        f64::from(self.lat) * 1e-7
    }
    pub fn lon_deg(&self) -> f64 {
        f64::from(self.lon) * 1e-7
    }
    fn key(&self) -> (OsmType, i64) {
        (self.osm_type, self.id)
    }
}

/// L'objet d'un élément étiqueté (position à remplir pour une way ou une relation), ou `None` s'il n'est pas un
/// objet nommé retenu.
pub fn feature_of(
    osm_type: OsmType,
    id: i64,
    lat: i32,
    lon: i32,
    tags: &[(&str, &str)],
) -> Option<NamedFeature> {
    let kind = kind_of(tags.iter().copied(), osm_type)?;
    let get = |key: &str| {
        tags.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty() && v.len() <= MAX_STR)
            .map(str::to_owned)
    };
    let name = get("name")?;
    let ele_dm = tags
        .iter()
        .find(|(k, _)| *k == "ele")
        .and_then(|(_, v)| parse_ele(v))
        .map(|m| (m * 10.0).round() as i32);
    Some(NamedFeature {
        osm_type,
        id,
        lat,
        lon,
        kind,
        on_way: false,
        ele_dm,
        name_fr: get("name:fr").filter(|f| *f != name),
        name,
        wikidata: get("wikidata")
            .filter(|w| w.starts_with('Q') && w[1..].bytes().all(|b| b.is_ascii_digit())),
    })
}

/// Ce que l'extraction a vu, pour le rapport.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NamedStats {
    /// Éléments d'un type retenu, nommés ou non.
    pub tagged: u64,
    /// … retenus (nommés et placés).
    pub kept: u64,
    /// Retenus par type, dans l'ordre de `NamedKind::ALL`.
    pub by_kind: [u64; 8],
    /// Retenus qui sont des ways, puis des relations.
    pub ways: u64,
    pub relations: u64,
    /// Ways ou relations nommées dont aucun nœud n'a été retrouvé (écartées).
    pub areas_without_node: u64,
    /// Retenus sur une way du graphe vélo.
    pub on_way: u64,
    /// Retenus avec une altitude lisible.
    pub with_ele: u64,
}

/// Passe des ways et relations : marque les nœuds objets que référence une way gardée par le graphe vélo, et
/// ramasse les stations qui sont des ways ou des relations.
struct ScanSink<'a> {
    ids: &'a [i64],
    filter: IdFilter,
    on_way: Vec<bool>,
    tagged: u64,
    /// Stations ways : objet sans position, nœuds.
    ways: Vec<(NamedFeature, Vec<i64>)>,
    /// Stations relations : objet sans position, ways membres.
    relations: Vec<(NamedFeature, Vec<i64>)>,
}

impl ElementSink for ScanSink<'_> {
    fn way(&mut self, way: &OsmWay<'_>) -> Result<(), BuildError> {
        let hit = way.refs.iter().any(|r| self.filter.may_contain(*r) && self.ids.binary_search(r).is_ok());
        if hit && crate::attrs::classify(way.tags).is_ok() {
            for r in way.refs {
                if let Ok(i) = self.ids.binary_search(r) {
                    self.on_way[i] = true;
                }
            }
        }
        if kind_of(way.tags.iter().copied(), OsmType::Way).is_some() {
            self.tagged += 1;
            if let Some(f) = feature_of(OsmType::Way, way.id, 0, 0, way.tags) {
                self.ways.push((f, way.refs.to_vec()));
            }
        }
        Ok(())
    }
    fn relation(&mut self, relation: &OsmRelation<'_>) -> Result<(), BuildError> {
        if kind_of(relation.tags.iter().copied(), OsmType::Relation).is_some() {
            self.tagged += 1;
            if let Some(f) = feature_of(OsmType::Relation, relation.id, 0, 0, relation.tags) {
                self.relations.push((f, relation.way_members.to_vec()));
            }
        }
        Ok(())
    }
}

/// Deuxième passe des ways, s'il y a des stations relations : les nœuds de leurs ways membres.
struct MemberSink<'a> {
    /// Ways membres demandées, triées.
    wanted: &'a [i64],
    refs: Vec<Vec<i64>>,
}

impl ElementSink for MemberSink<'_> {
    fn way(&mut self, way: &OsmWay<'_>) -> Result<(), BuildError> {
        if let Ok(i) = self.wanted.binary_search(&way.id) {
            self.refs[i] = way.refs.to_vec();
        }
        Ok(())
    }
    fn relation(&mut self, _relation: &OsmRelation<'_>) -> Result<(), BuildError> {
        Ok(())
    }
}

const NO_COORD: u64 = u64::MAX;

/// Les objets nommés d'un extrait, triés par `(type OSM, identifiant)`. Passes sur la source : les nœuds étiquetés,
/// les ways et relations (`on_way`, stations), les ways membres des stations relations s'il y en a, puis les nœuds
/// des stations ways et relations. La sortie ne dépend ni du nombre de fils ni de la taille des lots.
pub fn extract_named(src: &mut dyn OsmSource) -> Result<(Vec<NamedFeature>, NamedStats), BuildError> {
    use std::sync::atomic::{AtomicU64, Ordering as AO};

    // 1. Nœuds étiquetés.
    let tagged = AtomicU64::new(0);
    let found: Mutex<Vec<NamedFeature>> = Mutex::new(Vec::new());
    src.tagged_nodes(&|id, lat, lon, tags| {
        if tags.is_empty() || kind_of(tags.iter().copied(), OsmType::Node).is_none() {
            return;
        }
        tagged.fetch_add(1, AO::Relaxed);
        if let Some(f) = feature_of(OsmType::Node, id, lat, lon, tags) {
            found.lock().expect("verrou sain").push(f);
        }
    })?;
    let mut nodes = found.into_inner().expect("verrou sain");
    nodes.sort_unstable_by_key(|f| f.id);
    nodes.dedup_by_key(|f| f.id);

    // 2. Ways et relations.
    let ids: Vec<i64> = nodes.iter().map(|f| f.id).collect();
    let mut sink = ScanSink {
        ids: &ids,
        filter: IdFilter::new(&ids),
        on_way: vec![false; ids.len()],
        tagged: 0,
        ways: Vec::new(),
        relations: Vec::new(),
    };
    src.scan(&mut sink)?;
    for (f, on) in nodes.iter_mut().zip(&sink.on_way) {
        f.on_way = *on;
    }
    let ScanSink { tagged: tagged_areas, ways, relations, .. } = sink;

    // 3. Nœuds des ways membres des relations.
    let mut members: Vec<i64> = relations.iter().flat_map(|r| r.1.iter().copied()).collect();
    members.sort_unstable();
    members.dedup();
    let mut member_refs = vec![Vec::new(); members.len()];
    if !members.is_empty() {
        let mut ms = MemberSink { wanted: &members, refs: member_refs };
        src.scan(&mut ms)?;
        member_refs = ms.refs;
    }
    let relation_nodes: Vec<Vec<i64>> = relations
        .iter()
        .map(|(_, ws)| {
            ws.iter()
                .filter_map(|w| members.binary_search(w).ok())
                .flat_map(|i| member_refs[i].iter().copied())
                .collect()
        })
        .collect();

    // 4. Positions des nœuds des stations ways et relations.
    let mut wanted: Vec<i64> = ways
        .iter()
        .flat_map(|w| w.1.iter().copied())
        .chain(relation_nodes.iter().flatten().copied())
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let coords: Vec<AtomicU64> = (0..wanted.len()).map(|_| AtomicU64::new(NO_COORD)).collect();
    if !wanted.is_empty() {
        let filter = IdFilter::new(&wanted);
        src.nodes(&|id, lat, lon| {
            if filter.may_contain(id) {
                if let Ok(i) = wanted.binary_search(&id) {
                    coords[i].store((u64::from(lat as u32) << 32) | u64::from(lon as u32), AO::Relaxed);
                }
            }
        })?;
    }
    let mut areas_without_node = 0u64;
    let mut distinct: Vec<i64> = Vec::new();
    let mut place = |mut f: NamedFeature, refs: &[i64]| -> Option<NamedFeature> {
        distinct.clear();
        distinct.extend_from_slice(refs);
        distinct.sort_unstable();
        distinct.dedup();
        let (mut n, mut sl, mut so) = (0i64, 0i64, 0i64);
        for r in &distinct {
            if let Ok(i) = wanted.binary_search(r) {
                let c = coords[i].load(AO::Relaxed);
                if c != NO_COORD {
                    n += 1;
                    sl += i64::from((c >> 32) as u32 as i32);
                    so += i64::from(c as u32 as i32);
                }
            }
        }
        if n == 0 {
            areas_without_node += 1;
            return None;
        }
        f.lat = (sl / n) as i32;
        f.lon = (so / n) as i32;
        Some(f)
    };
    let mut features = nodes;
    let mut placed: Vec<NamedFeature> = Vec::new();
    for (f, refs) in ways {
        placed.extend(place(f, &refs));
    }
    for ((f, _), refs) in relations.into_iter().zip(&relation_nodes) {
        placed.extend(place(f, refs));
    }
    features.extend(placed);
    features.sort_unstable_by_key(NamedFeature::key);
    features.dedup_by_key(|f| f.key());

    let mut stats = NamedStats {
        tagged: tagged.into_inner() + tagged_areas,
        kept: features.len() as u64,
        areas_without_node,
        ..NamedStats::default()
    };
    for f in &features {
        stats.by_kind[f.kind as usize] += 1;
        stats.ways += u64::from(f.osm_type == OsmType::Way);
        stats.relations += u64::from(f.osm_type == OsmType::Relation);
        stats.on_way += u64::from(f.on_way);
        stats.with_ele += u64::from(f.ele_dm.is_some());
    }
    Ok((features, stats))
}

// --- Fichier -----------------------------------------------------------------------------------------------------

/// Identité de l'extrait et date de construction, recopiées dans l'en-tête.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NamedHeader {
    pub major: u16,
    pub minor: u16,
    pub pbf_size: u64,
    pub pbf_xxh3: u64,
    /// Date de réplication de l'extrait (`osmosis_replication_timestamp`), en secondes Unix ; 0 si inconnue.
    pub replication_timestamp: i64,
    pub built_epoch: i64,
}

impl NamedHeader {
    pub fn for_source(meta: &SourceMeta, built_epoch: i64) -> Self {
        Self {
            major: NAMED_MAJOR,
            minor: NAMED_MINOR,
            pbf_size: meta.size,
            pbf_xxh3: meta.xxh3,
            replication_timestamp: meta.replication_timestamp,
            built_epoch,
        }
    }
}

fn put_str(strings: &mut Vec<u8>, rec: &mut Vec<u8>, s: Option<&str>) -> Result<(), NamedError> {
    let (off, len) = match s {
        Some(s) if !s.is_empty() => {
            if s.len() > MAX_STR {
                return Err(corrupt("chaîne trop longue"));
            }
            let off =
                u32::try_from(strings.len()).map_err(|_| corrupt("bloc de chaînes de plus de 4 Gio"))?;
            strings.extend_from_slice(s.as_bytes());
            (off, s.len() as u16)
        }
        _ => (0, 0),
    };
    rec.extend_from_slice(&off.to_le_bytes());
    rec.extend_from_slice(&len.to_le_bytes());
    Ok(())
}

/// Encode les objets (triés par `(type OSM, identifiant)`, sans doublon) : les mêmes entrées donnent les mêmes
/// octets.
pub fn encode_named(header: &NamedHeader, features: &[NamedFeature]) -> Result<Vec<u8>, NamedError> {
    if features.windows(2).any(|w| w[0].key() >= w[1].key()) {
        return Err(corrupt("objets non triés par identifiant ou en double"));
    }
    let mut records = Vec::with_capacity(features.len() * RECORD_LEN);
    let mut strings = Vec::new();
    for f in features {
        let start = records.len();
        records.extend_from_slice(&f.id.to_le_bytes());
        records.extend_from_slice(&f.lat.to_le_bytes());
        records.extend_from_slice(&f.lon.to_le_bytes());
        records.extend_from_slice(&f.ele_dm.unwrap_or(NO_ELE).to_le_bytes());
        records.push(f.kind as u8);
        records.push((u8::from(f.on_way) * FLAG_ON_WAY) | ((f.osm_type as u8) << TYPE_SHIFT));
        put_str(&mut strings, &mut records, Some(&f.name))?;
        put_str(&mut strings, &mut records, f.name_fr.as_deref())?;
        put_str(&mut strings, &mut records, f.wikidata.as_deref())?;
        debug_assert_eq!(records.len() - start, RECORD_LEN);
    }
    let mut out = Vec::with_capacity(HEADER_LEN + records.len() + strings.len() + 8);
    out.extend_from_slice(&NAMED_MAGIC);
    out.extend_from_slice(&NAMED_MAJOR.to_le_bytes());
    out.extend_from_slice(&NAMED_MINOR.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&header.pbf_size.to_le_bytes());
    out.extend_from_slice(&header.pbf_xxh3.to_le_bytes());
    out.extend_from_slice(&header.replication_timestamp.to_le_bytes());
    out.extend_from_slice(&header.built_epoch.to_le_bytes());
    out.extend_from_slice(&(features.len() as u64).to_le_bytes());
    out.extend_from_slice(&(strings.len() as u64).to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_LEN);
    out.extend_from_slice(&records);
    out.extend_from_slice(&strings);
    let digest = xxh3_64(&out);
    out.extend_from_slice(&digest.to_le_bytes());
    Ok(out)
}

/// Écrit le fichier (par un fichier temporaire renommé : jamais de fichier à moitié écrit). Rend sa taille.
pub fn write_named(path: &Path, header: &NamedHeader, features: &[NamedFeature]) -> Result<u64, NamedError> {
    let bytes = encode_named(header, features)?;
    let tmp = path.with_extension("ordn.tmp");
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(bytes.len() as u64)
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().expect("2 octets"))
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 octets"))
}
fn i32_at(b: &[u8], at: usize) -> i32 {
    i32::from_le_bytes(b[at..at + 4].try_into().expect("4 octets"))
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 octets"))
}
fn i64_at(b: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(b[at..at + 8].try_into().expect("8 octets"))
}

/// Décode un fichier entier : signature, version, tailles, empreinte, chaque enregistrement.
pub fn decode_named(bytes: &[u8]) -> Result<(NamedHeader, Vec<NamedFeature>), NamedError> {
    if bytes.len() < HEADER_LEN + 8 {
        return Err(NamedError::Truncated(format!("{} octets", bytes.len())));
    }
    if bytes[..8] != NAMED_MAGIC {
        return Err(NamedError::BadMagic);
    }
    let major = u16_at(bytes, 8);
    if major != NAMED_MAJOR {
        return Err(NamedError::UnsupportedMajor(major));
    }
    let header = NamedHeader {
        major,
        minor: u16_at(bytes, 10),
        pbf_size: u64_at(bytes, 16),
        pbf_xxh3: u64_at(bytes, 24),
        replication_timestamp: i64_at(bytes, 32),
        built_epoch: i64_at(bytes, 40),
    };
    let n = usize::try_from(u64_at(bytes, 48)).map_err(|_| corrupt("compte"))?;
    let strings_len = usize::try_from(u64_at(bytes, 56)).map_err(|_| corrupt("taille des chaînes"))?;
    let expected = n
        .checked_mul(RECORD_LEN)
        .and_then(|r| r.checked_add(HEADER_LEN + 8))
        .and_then(|r| r.checked_add(strings_len))
        .ok_or_else(|| corrupt("tailles"))?;
    if bytes.len() != expected {
        return Err(NamedError::Truncated(format!("{} octets, {expected} attendus", bytes.len())));
    }
    let body = &bytes[..bytes.len() - 8];
    if xxh3_64(body) != u64_at(bytes, bytes.len() - 8) {
        return Err(corrupt("empreinte"));
    }
    let strings = &body[HEADER_LEN + n * RECORD_LEN..];
    let get = |off: u32, len: u16| -> Result<Option<String>, NamedError> {
        if len == 0 {
            return Ok(None);
        }
        let (a, b) = (off as usize, off as usize + usize::from(len));
        let s = strings.get(a..b).ok_or_else(|| corrupt("chaîne hors du bloc"))?;
        Ok(Some(std::str::from_utf8(s).map_err(|_| corrupt("chaîne non UTF-8"))?.to_owned()))
    };
    let mut features = Vec::with_capacity(n);
    for i in 0..n {
        let r = &body[HEADER_LEN + i * RECORD_LEN..HEADER_LEN + (i + 1) * RECORD_LEN];
        let kind = NamedKind::from_code(r[20]).ok_or_else(|| corrupt(format!("type {} inconnu", r[20])))?;
        let osm_type = OsmType::from_code(r[21] >> TYPE_SHIFT)
            .ok_or_else(|| corrupt(format!("drapeaux {:#x} inconnus", r[21])))?;
        let ele = i32_at(r, 16);
        let f = NamedFeature {
            osm_type,
            id: i64_at(r, 0),
            lat: i32_at(r, 8),
            lon: i32_at(r, 12),
            kind,
            on_way: r[21] & FLAG_ON_WAY != 0,
            ele_dm: (ele != NO_ELE).then_some(ele),
            name: get(u32_at(r, 22), u16_at(r, 26))?.ok_or_else(|| corrupt("objet sans nom"))?,
            name_fr: get(u32_at(r, 28), u16_at(r, 32))?,
            wikidata: get(u32_at(r, 34), u16_at(r, 38))?,
        };
        if features.last().is_some_and(|p: &NamedFeature| p.key() >= f.key()) {
            return Err(corrupt("objets non triés par identifiant"));
        }
        features.push(f);
    }
    Ok((header, features))
}

// --- Recherche le long d'un parcours -----------------------------------------------------------------------------

const EARTH_RADIUS_M: f64 = 6_371_008.8;
/// Côté d'une case de l'index, en décimicro-degrés (0,01°).
const CELL_E7: i64 = 100_000;
const LON_CELLS: i64 = 36_000;

fn cell_of(lat: i32, lon: i32) -> (i64, i64) {
    (
        (i64::from(lat) + 900_000_000).div_euclid(CELL_E7).clamp(0, 17_999),
        (i64::from(lon) + 1_800_000_000).div_euclid(CELL_E7).clamp(0, LON_CELLS - 1),
    )
}

/// Un passage du parcours près d'un objet : la suite de segments où le parcours reste dans le rayon de son type
/// (`NamedKind::radius_m`), réduite à son point le plus proche. Un objet que le parcours approche deux fois
/// (aller-retour, boucle) a deux passages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Passage {
    /// Rang de l'objet dans `NamedIndex::features`.
    pub feature: usize,
    /// Distance le long du parcours du point le plus proche, en mètres.
    pub d_m: f64,
    /// Distance de l'objet au parcours, en mètres.
    pub offset_m: f64,
}

/// Les objets d'un fichier, rangés par case de 0,01° pour la recherche.
#[derive(Debug)]
pub struct NamedIndex {
    header: NamedHeader,
    features: Vec<NamedFeature>,
    /// `(case, rang)` triés.
    cells: Vec<(u64, u32)>,
    digest: u64,
}

impl NamedIndex {
    pub fn new(header: NamedHeader, features: Vec<NamedFeature>, digest: u64) -> Self {
        let mut cells: Vec<(u64, u32)> = features
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let (la, lo) = cell_of(f.lat, f.lon);
                ((la * LON_CELLS + lo) as u64, i as u32)
            })
            .collect();
        cells.sort_unstable();
        Self { header, features, cells, digest }
    }

    /// Lit et vérifie un fichier `.ordn`.
    pub fn open(path: &Path) -> Result<Self, NamedError> {
        let bytes = std::fs::read(path)?;
        let digest = xxh3_64(&bytes);
        let (header, features) = decode_named(&bytes)?;
        Ok(Self::new(header, features, digest))
    }

    pub fn header(&self) -> &NamedHeader {
        &self.header
    }
    pub fn features(&self) -> &[NamedFeature] {
        &self.features
    }
    /// Empreinte xxh3 du fichier lu.
    pub fn digest(&self) -> u64 {
        self.digest
    }

    /// Les objets dans le rectangle `[lat0, lat1] × [lon0, lon1]` (décimicro-degrés), par case.
    fn in_box(&self, lat0: i32, lon0: i32, lat1: i32, lon1: i32, mut f: impl FnMut(usize)) {
        let (la0, lo0) = cell_of(lat0, lon0);
        let (la1, lo1) = cell_of(lat1, lon1);
        for la in la0..=la1 {
            let (lo_key, hi_key) = ((la * LON_CELLS + lo0) as u64, (la * LON_CELLS + lo1) as u64);
            let from = self.cells.partition_point(|c| c.0 < lo_key);
            for &(key, i) in &self.cells[from..] {
                if key > hi_key {
                    break;
                }
                let o = &self.features[i as usize];
                if (lat0..=lat1).contains(&o.lat) && (lon0..=lon1).contains(&o.lon) {
                    f(i as usize);
                }
            }
        }
    }

    /// Les passages du parcours `points` (degrés, `(lat, lon)`) dans le rayon de chaque objet
    /// (`NamedKind::radius_m`), triés par distance le long du parcours puis par `(type OSM, identifiant)`. `d_m[i]`
    /// est la distance le long du parcours du point `i` : la même échelle que celle de la réponse (somme des
    /// distances orthodromiques). Le point le plus proche d'un segment est cherché en projection locale
    /// équirectangulaire, puis ramené à la longueur `d_m[i + 1] - d_m[i]` du segment.
    pub fn along(&self, points: &[(f64, f64)], d_m: &[f64]) -> Vec<Passage> {
        assert_eq!(points.len(), d_m.len(), "une distance par point");
        let max_radius = NamedKind::ALL.iter().map(|k| k.radius_m()).fold(0.0, f64::max);
        let m_per_deg = EARTH_RADIUS_M.to_radians();
        // (objet, segment, d, écart), dans l'ordre des segments.
        let mut hits: Vec<(usize, usize, f64, f64)> = Vec::new();
        let dlat_deg = max_radius / m_per_deg;
        let segs = points.len().saturating_sub(1).max(usize::from(points.len() == 1));
        for s in 0..segs {
            let a = points[s];
            let b = points[(s + 1).min(points.len() - 1)];
            let lat_ref = 0.5 * (a.0 + b.0);
            let cos = lat_ref.to_radians().cos().max(0.01);
            let dlon_deg = dlat_deg / cos;
            let e7 = |v: f64| (v * 1e7).round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
            let (lat0, lat1) = (e7(a.0.min(b.0) - dlat_deg), e7(a.0.max(b.0) + dlat_deg));
            let (lon0, lon1) = (e7(a.1.min(b.1) - dlon_deg), e7(a.1.max(b.1) + dlon_deg));
            let to_xy = |p: (f64, f64)| ((p.1 - a.1) * cos * m_per_deg, (p.0 - a.0) * m_per_deg);
            let (bx, by) = to_xy(b);
            let len2 = bx * bx + by * by;
            let (d0, d1) = (d_m[s], d_m[(s + 1).min(points.len() - 1)]);
            self.in_box(lat0, lon0, lat1, lon1, |i| {
                let o = &self.features[i];
                let (px, py) = to_xy((o.lat_deg(), o.lon_deg()));
                let t = if len2 > 0.0 { ((px * bx + py * by) / len2).clamp(0.0, 1.0) } else { 0.0 };
                let off = (px - t * bx).hypot(py - t * by);
                if off <= o.kind.radius_m() {
                    hits.push((i, s, d0 + t * (d1 - d0), off));
                }
            });
        }
        // Un passage par suite de segments consécutifs proches d'un même objet, réduit à son point le plus proche.
        hits.sort_by(|x, y| x.0.cmp(&y.0).then(x.1.cmp(&y.1)));
        let mut out: Vec<Passage> = Vec::new();
        let mut last: Option<(usize, usize)> = None;
        for (i, s, d, off) in hits {
            match (last, out.last_mut()) {
                (Some((li, ls)), Some(p)) if li == i && s <= ls + 1 => {
                    if off < p.offset_m {
                        p.d_m = d;
                        p.offset_m = off;
                    }
                }
                _ => out.push(Passage { feature: i, d_m: d, offset_m: off }),
            }
            last = Some((i, s));
        }
        out.sort_by(|x, y| {
            x.d_m.total_cmp(&y.d_m).then(self.features[x.feature].key().cmp(&self.features[y.feature].key()))
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::MemSource;

    fn f(id: i64, lat: f64, lon: f64, kind: NamedKind, name: &str) -> NamedFeature {
        NamedFeature {
            osm_type: OsmType::Node,
            id,
            lat: (lat * 1e7).round() as i32,
            lon: (lon * 1e7).round() as i32,
            kind,
            on_way: false,
            ele_dm: None,
            name: name.into(),
            name_fr: None,
            wikidata: None,
        }
    }

    #[test]
    fn ele_reads_metres_only() {
        assert_eq!(parse_ele("2642"), Some(2642.0));
        assert_eq!(parse_ele(" 2642 m"), Some(2642.0));
        assert_eq!(parse_ele("2642m"), Some(2642.0));
        assert_eq!(parse_ele("1234,5"), Some(1234.5));
        assert_eq!(parse_ele("-12"), Some(-12.0));
        for bad in ["", "m", "8000 ft", "1200-1300", "ca. 1200", "1.2.3", "12000", "~900", ".5", "1 200"] {
            assert_eq!(parse_ele(bad), None, "{bad}");
        }
    }

    #[test]
    fn kind_prefers_the_relief_then_the_station_then_the_largest_place() {
        let node = OsmType::Node;
        assert_eq!(kind_of([("natural", "saddle"), ("mountain_pass", "yes")], node), Some(NamedKind::Pass));
        assert_eq!(kind_of([("natural", "col")], node), Some(NamedKind::Saddle));
        assert_eq!(kind_of([("natural", "peak")], node), Some(NamedKind::Peak));
        assert_eq!(kind_of([("place", "locality"), ("mountain_pass", "yes")], node), Some(NamedKind::Pass));
        assert_eq!(
            kind_of([("place", "hamlet"), ("landuse", "winter_sports")], node),
            Some(NamedKind::WinterSports)
        );
        assert_eq!(kind_of([("place", "village")], node), Some(NamedKind::Village));
        assert_eq!(kind_of([("place", "city")], node), None);
        assert_eq!(kind_of([("mountain_pass", "no"), ("natural", "tree")], node), None);
        // Une way ou une relation n'est qu'une station ; `site=piste` ne vaut que pour une relation.
        assert_eq!(kind_of([("place", "village")], OsmType::Way), None);
        assert_eq!(kind_of([("landuse", "winter_sports")], OsmType::Way), Some(NamedKind::WinterSports));
        assert_eq!(kind_of([("site", "piste")], OsmType::Way), None);
        assert_eq!(kind_of([("site", "piste")], OsmType::Relation), Some(NamedKind::WinterSports));
    }

    #[test]
    fn extraction_keeps_named_elements_and_marks_nodes_on_a_bike_way() {
        let mut src = MemSource::default();
        src.node(1, 45.0640, 6.4078)
            .node(2, 45.0600, 6.4000)
            .node(3, 45.0700, 6.4100)
            .node(4, 45.1, 6.5)
            .node(5, 45.2, 6.6)
            .node(6, 45.3, 6.7)
            .node(7, 45.31, 6.71)
            .node(8, 45.0920, 6.0700)
            .node(20, 45.0, 6.0)
            .node(21, 45.0, 6.02)
            .node(22, 45.02, 6.02)
            .node(23, 45.02, 6.0)
            .node(30, 44.0, 7.0)
            .node(31, 44.0, 7.04);
        src.node_tag(
            1,
            &[
                ("mountain_pass", "yes"),
                ("natural", "saddle"),
                ("name", "Col du Galibier"),
                ("ele", "2642"),
                ("wikidata", "Q1129058"),
            ],
        )
        .node_tag(
            4,
            &[("natural", "peak"), ("name", "Pic Blanc"), ("name:fr", "Pic Blanc"), ("ele", "3330 ft")],
        )
        .node_tag(5, &[("natural", "saddle")]) // sans nom
        .node_tag(6, &[("natural", "col"), ("name", "Col de la Croix"), ("wikidata", "pas un id")])
        .node_tag(8, &[("place", "village"), ("name", "Huez")]);
        src.way(10, &[2, 1, 3], &[("highway", "secondary")]);
        src.way(11, &[6, 7], &[("waterway", "stream")]);
        // Une station way (anneau fermé : le nœud répété ne compte qu'une fois), une relation de deux ways.
        src.way(12, &[20, 21, 22, 23, 20], &[("landuse", "winter_sports"), ("name", "Alpe d'Huez")]);
        src.way(13, &[30, 31], &[("piste:type", "downhill")]);
        src.way(14, &[31, 30], &[("piste:type", "downhill")]);
        src.way(15, &[20, 21], &[("landuse", "winter_sports")]); // sans nom
        src.relation(40, &[("site", "piste"), ("name", "Domaine Test")], &[13, 14, 99]);
        let (fs, st) = extract_named(&mut src).unwrap();
        let keys: Vec<(OsmType, i64)> = fs.iter().map(NamedFeature::key).collect();
        assert_eq!(
            keys,
            vec![
                (OsmType::Node, 1),
                (OsmType::Node, 4),
                (OsmType::Node, 6),
                (OsmType::Node, 8),
                (OsmType::Way, 12),
                (OsmType::Relation, 40)
            ]
        );
        assert_eq!(st.tagged, 8);
        assert_eq!(st.by_kind, [1, 1, 1, 2, 0, 1, 0, 0]);
        assert_eq!((st.ways, st.relations, st.areas_without_node), (1, 1, 0));
        assert!(fs[0].on_way && !fs[1].on_way && !fs[2].on_way);
        assert_eq!(fs[0].ele_dm, Some(26_420));
        assert_eq!(fs[0].wikidata.as_deref(), Some("Q1129058"));
        assert_eq!(fs[1].ele_dm, None);
        assert_eq!(fs[1].name_fr, None, "name:fr identique au nom : omis");
        assert_eq!(fs[2].kind, NamedKind::Saddle);
        assert_eq!(fs[2].wikidata, None);
        assert_eq!(fs[3].kind, NamedKind::Village);
        assert_eq!((fs[4].kind, fs[4].lat, fs[4].lon), (NamedKind::WinterSports, 450_100_000, 60_100_000));
        assert_eq!((fs[5].lat, fs[5].lon), (440_000_000, 70_200_000));
    }

    #[test]
    fn file_round_trips_and_rejects_damage() {
        let mut a = f(5, 45.06, 6.40, NamedKind::Pass, "Col du Galibier");
        a.on_way = true;
        a.ele_dm = Some(26_420);
        a.wikidata = Some("Q1129058".into());
        let mut b = f(9, 44.17, 5.28, NamedKind::Peak, "Mont Ventoux");
        b.name_fr = Some("Ventoux".into());
        let mut c = f(5, 45.09, 6.07, NamedKind::WinterSports, "Alpe d'Huez");
        c.osm_type = OsmType::Relation;
        let h = NamedHeader {
            pbf_size: 7,
            pbf_xxh3: 8,
            replication_timestamp: 9,
            built_epoch: 10,
            ..Default::default()
        };
        let bytes = encode_named(&h, &[a.clone(), b.clone(), c.clone()]).unwrap();
        let (h2, back) = decode_named(&bytes).unwrap();
        assert_eq!(back, vec![a.clone(), b, c]);
        assert_eq!((h2.pbf_size, h2.pbf_xxh3, h2.replication_timestamp, h2.built_epoch), (7, 8, 9, 10));
        let mut bad = bytes.clone();
        bad[HEADER_LEN + 3] ^= 1;
        assert!(matches!(decode_named(&bad), Err(NamedError::Corrupt(_))));
        assert!(matches!(decode_named(&bytes[..bytes.len() - 1]), Err(NamedError::Truncated(_))));
        assert!(encode_named(&h, &[a.clone(), a]).is_err());
    }

    #[test]
    fn along_finds_each_passage_with_its_distance_and_offset() {
        // Parcours vers le nord sur le méridien 6°, aller puis retour.
        let m_per_deg = EARTH_RADIUS_M.to_radians();
        let pts = [(45.0, 6.0), (45.01, 6.0), (45.02, 6.0), (45.01, 6.0)];
        let d: Vec<f64> = vec![0.0, 0.01 * m_per_deg, 0.02 * m_per_deg, 0.03 * m_per_deg];
        let east = |m: f64| m / (m_per_deg * 45.0f64.to_radians().cos());
        // A : sur la trace à 45.005 ; B : à ~157 m à l'est de 45.015 ; C : sommet à ~400 m, hors de son rayon ;
        // D : village à ~800 m, dans le sien.
        let idx = NamedIndex::new(
            NamedHeader::default(),
            vec![
                f(1, 45.005, 6.0, NamedKind::Pass, "A"),
                f(2, 45.015, 6.0 + east(157.0), NamedKind::Saddle, "B"),
                f(3, 45.005, 6.0 + east(400.0), NamedKind::Peak, "C"),
                f(4, 45.006, 6.0 + east(800.0), NamedKind::Village, "D"),
            ],
            0,
        );
        let got = idx.along(&pts, &d);
        let names: Vec<&str> = got.iter().map(|p| idx.features()[p.feature].name.as_str()).collect();
        // B est approché à l'aller (segment 1) et au retour (segment 2), qui se touchent au sommet : la suite de
        // segments consécutifs n'en fait qu'un passage.
        assert_eq!(names, vec!["A", "D", "B"]);
        assert!((got[0].d_m - 0.005 * m_per_deg).abs() < 1.0 && got[0].offset_m < 1.0);
        assert!((got[1].offset_m - 800.0).abs() < 1.0, "{}", got[1].offset_m);
        assert!((got[2].offset_m - 157.0).abs() < 1.0, "{}", got[2].offset_m);

        // Aller-retour qui s'éloigne au-delà du rayon entre les deux passages : deux passages de A.
        let pts = [(45.0, 6.0), (45.01, 6.0), (45.03, 6.0), (45.01, 6.0), (45.0, 6.0)];
        let d: Vec<f64> = [0.0, 0.01, 0.03, 0.05, 0.06].iter().map(|x| x * m_per_deg).collect();
        let got = idx.along(&pts, &d);
        let a: Vec<f64> = got.iter().filter(|p| p.feature == 0).map(|p| p.d_m).collect();
        assert_eq!(a.len(), 2, "{got:?}");
        assert!((a[1] - 0.055 * m_per_deg).abs() < 1.0);
    }

    #[test]
    fn along_handles_a_single_point_and_an_empty_route() {
        let idx = NamedIndex::new(NamedHeader::default(), vec![f(1, 45.0, 6.0, NamedKind::Peak, "A")], 0);
        assert_eq!(idx.along(&[], &[]), vec![]);
        let got = idx.along(&[(45.0, 6.001)], &[0.0]);
        assert_eq!(got.len(), 1);
        assert!((got[0].offset_m - 78.7).abs() < 1.0, "{}", got[0].offset_m);
    }
}
