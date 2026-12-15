//! `named` : fichier des objets nommés (`.ordn` : cols, selles, sommets, lieux, stations) d'un extrait PBF, commun à toutes les vues
//! (ledger tribly `OPS-84`). Données OSM publiques : le rapport n'a rien de privé.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context};
use ord_graph::format::GraphFile;
use ord_graph::named::{decode_named, extract_named, write_named, NamedHeader, NamedKind};
use ord_graph::pbf::PbfSource;
use ord_graph::stats::proc_status;
use ord_graph::OsmSource;
use serde::Serialize;

#[derive(Debug, clap::Args)]
pub struct NamedArgs {
    /// Extrait `.osm.pbf`.
    #[arg(long)]
    pub pbf: PathBuf,
    /// Graphe de base (`.ordg`) : vérifie que l'extrait est le sien, et donne le fichier de sortie par défaut
    /// (le graphe avec l'extension `.ordn`, que le service lit à côté du graphe).
    #[arg(long)]
    pub graph: Option<PathBuf>,
    /// Fichier de sortie (défaut : le graphe avec l'extension `.ordn`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Relit le fichier écrit et le compare à l'extraction.
    #[arg(long)]
    pub check: bool,
    /// Écrit aussi le rapport en JSON.
    #[arg(long)]
    pub report: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct NamedReport {
    pub pbf: String,
    pub pbf_size: u64,
    pub pbf_xxh3: String,
    pub replication_timestamp: i64,
    pub file: PathBuf,
    pub file_bytes: u64,
    /// Nœuds col, selle ou sommet, nommés ou non.
    pub tagged: u64,
    /// Retenus (nommés).
    pub kept: u64,
    pub by_kind: Vec<(&'static str, u64)>,
    pub ways: u64,
    pub relations: u64,
    pub areas_without_node: u64,
    pub on_way: u64,
    pub with_ele: u64,
    pub checked: bool,
    pub wall_s: f64,
    pub peak_rss_kb: u64,
}

fn base_name(p: &Path) -> String {
    p.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string()
}

pub fn run(args: &NamedArgs) -> anyhow::Result<NamedReport> {
    let started = Instant::now();
    let out = match (&args.out, &args.graph) {
        (Some(o), _) => o.clone(),
        (None, Some(g)) => g.with_extension("ordn"),
        (None, None) => bail!("--out ou --graph est requis"),
    };
    let mut src =
        PbfSource::open(&args.pbf).with_context(|| format!("ouverture de {}", args.pbf.display()))?;
    let meta = src.meta();
    if let Some(g) = &args.graph {
        let base = GraphFile::open_mmap(g).context("ouverture du graphe de base")?;
        if base.is_view() {
            bail!("{} est une vue, pas un graphe de base", g.display());
        }
        let bh = base.header();
        if (meta.size, meta.xxh3) != (bh.pbf_size, bh.pbf_xxh3) {
            bail!(
                "l'extrait n'est pas celui du graphe : taille ou empreinte ({} octets, {:016x} ; le graphe attend {} octets, {:016x})",
                meta.size,
                meta.xxh3,
                bh.pbf_size,
                bh.pbf_xxh3
            );
        }
    }
    let (features, stats) = extract_named(&mut src).context("extraction des cols et sommets")?;
    let epoch =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let header = NamedHeader::for_source(&meta, epoch);
    if let Some(d) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d)?;
    }
    let file_bytes = write_named(&out, &header, &features).with_context(|| out.display().to_string())?;
    let mut checked = false;
    if args.check {
        let bytes = std::fs::read(&out)?;
        let (h, back) = decode_named(&bytes).with_context(|| format!("relecture de {}", out.display()))?;
        if h != header || back != features {
            bail!("{} : le fichier relu diffère de l'extraction", out.display());
        }
        checked = true;
    }
    eprintln!(
        "{} objets nommés sur {} étiquetés ({} sur une voie, {} avec altitude), {} octets, {:.1} s -> {}",
        stats.kept,
        stats.tagged,
        stats.on_way,
        stats.with_ele,
        file_bytes,
        started.elapsed().as_secs_f64(),
        out.display()
    );
    let report = NamedReport {
        pbf: base_name(&args.pbf),
        pbf_size: meta.size,
        pbf_xxh3: format!("{:016x}", meta.xxh3),
        replication_timestamp: meta.replication_timestamp,
        file: out,
        file_bytes,
        tagged: stats.tagged,
        kept: stats.kept,
        by_kind: NamedKind::ALL.iter().map(|k| (k.as_str(), stats.by_kind[*k as usize])).collect(),
        ways: stats.ways,
        relations: stats.relations,
        areas_without_node: stats.areas_without_node,
        on_way: stats.on_way,
        with_ele: stats.with_ele,
        checked,
        wall_s: started.elapsed().as_secs_f64(),
        peak_rss_kb: proc_status().vm_hwm_kb,
    };
    if let Some(r) = &args.report {
        std::fs::write(r, serde_json::to_vec_pretty(&report)?)?;
    }
    Ok(report)
}
