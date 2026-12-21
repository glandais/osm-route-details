//! `match-play` : rejoue les lignes entières de l'export privé, inversées, dans le cœur de `POST /v1/router/match`
//! (`ord_graph_match::fit`, note `docs/design/technique/ord-match-lot1.md`), et n'en garde que des agrégats.
//!
//! **Privé** : aucune coordonnée, aucun id de trace ou d'équipe ne sort ; seulement des parts, des médianes et des
//! comptes, en Markdown sur la sortie standard. L'équipe n'est même pas distinguée : on tire dans toutes.

use std::collections::HashMap;
use std::time::Instant;

use anyhow::{anyhow, Context as _, Result};
use clap::Args;
use ord_graph::mmap::MappedGraph;
use ord_graph::util::Poly;
use ord_graph::view::ViewKind;
use ord_graph_match::fit::{fit_line, FitOutcome, FlagKind, INDEX_RADIUS_M};
use ord_graph_match::geo::{decode_polyline6, densify, dist, haversine, Frame, P2};
use ord_graph_match::index::{edge_points_e7, Hit};
use ord_graph_match::{CellIndex, LineIndex, SegIndex};
use rayon::prelude::*;
use xxhash_rust::xxh3::xxh3_64;

use crate::likeness::export;
use crate::likeness::read_letters;
use crate::retouche::PathOpts;

/// Arguments de `match-play`.
#[derive(Args, Debug)]
pub struct MatchPlayArgs {
    #[command(flatten)]
    pub paths: PathOpts,
    /// Une trace sur N (hachage xxh3 de l'empreinte de l'id).
    #[arg(long, default_value_t = 4)]
    pub every: u64,
    /// Reste : la trace est tirée si `xxh3 % N == R`.
    #[arg(long, default_value_t = 1)]
    pub rest: u64,
    /// Témoin : la ligne est jouée dans son sens d'origine (par défaut, inversée).
    #[arg(long)]
    pub forward: bool,
    /// Aller-retour : la ligne jouée est suivie de son inverse (ce que le planificateur envoie pour « Aller-retour »).
    #[arg(long)]
    pub round_trip: bool,
    /// L'index du couloir de chaque ligne, bâti à chaque fois et compté dans la durée : ce que fait le service.
    #[arg(long)]
    pub corridor: bool,
    /// Titre du rapport.
    #[arg(long, default_value = "match-play")]
    pub label: String,
    /// Fils (défaut : tous).
    #[arg(long)]
    pub threads: Option<usize>,
}

/// Rayons de la mesure d'éloignement, m.
const RADII: [f64; 4] = [20.0, 50.0, 200.0, 500.0];
/// Un point reçu loin du résultat est « expliqué » s'il est à cela d'un passage signalé, m (aller-retour).
const FLAG_NEAR_M: f64 = 200.0;
/// Un point rendu est « sur une voie » s'il est à cela d'une arête, m (contrôle du sens, indépendant du cœur).
const ON_EDGE_M: f64 = 2.0;

/// Ce qui est gardé d'une trace.
#[derive(Default)]
struct Obs {
    /// Longueur reçue (ligne non simplifiée), m.
    l: f64,
    /// Longueur rendue, m.
    out: f64,
    /// Mètres rendus à contresens, mesurés sur le graphe (tous) et hors passages signalés.
    against: f64,
    against_unflagged: f64,
    /// Mètres rendus sur une arête reconnue (dénominateur de `against`).
    on_edge: f64,
    /// Part de la ligne reçue loin du résultat, et du résultat loin de la ligne, par rayon.
    fo: [f64; 4],
    bo: [f64; 4],
    ms: f64,
    /// Part de la ligne reçue à plus de 50 m du résultat et à plus de 200 m de tout passage signalé (aller-retour).
    lost: f64,
    /// Longueur par sorte de drapeau (ordre de `KINDS`) ; nombre de drapeaux.
    flag_m: [f64; 4],
    flag_n: [usize; 4],
    defects: u32,
    jumps: u32,
    status: Status,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Status {
    #[default]
    Fitted,
    Nothing,
    Stopped,
}

const KINDS: [FlagKind; 4] = [FlagKind::OnFoot, FlagKind::WrongWay, FlagKind::OffNetwork, FlagKind::Detour];

fn q(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// Douglas-Peucker plan (mètres), indices gardés.
fn dp(p: &[P2], tol: f64) -> Vec<P2> {
    let n = p.len();
    if n < 3 {
        return p.to_vec();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack = vec![(0usize, n - 1)];
    while let Some((a, b)) = stack.pop() {
        let (mut best, mut bi) = (-1.0f64, a);
        for i in a + 1..b {
            let d = ord_graph_match::geo::seg_project(p[i], p[a], p[b]).0;
            if d > best {
                best = d;
                bi = i;
            }
        }
        if best > tol {
            keep[bi] = true;
            if bi > a + 1 {
                stack.push((a, bi));
            }
            if b > bi + 1 {
                stack.push((bi, b));
            }
        }
    }
    p.iter().zip(&keep).filter(|(_, k)| **k).map(|(p, _)| *p).collect()
}

/// Part de `a` (échantillonné tous les 10 m) à plus de chaque rayon de `b`.
fn far(a: &[P2], b: &[P2]) -> [f64; 4] {
    let mut out = [0.0; 4];
    for (k, r) in RADII.iter().enumerate() {
        let c = |p: P2| ((p[0] / r).floor() as i64, (p[1] / r).floor() as i64);
        let mut g: HashMap<(i64, i64), Vec<P2>> = HashMap::new();
        densify(b, 5.0, |p| g.entry(c(p)).or_default().push(p));
        let (mut n, mut m) = (0.0, 0.0);
        densify(a, 10.0, |p| {
            let (x, y) = c(p);
            n += 1.0;
            let near = (-1..=1).any(|i| {
                (-1..=1).any(|j| g.get(&(x + i, y + j)).is_some_and(|v| v.iter().any(|w| dist(*w, p) <= *r)))
            });
            if !near {
                m += 1.0;
            }
        });
        out[k] = if n > 0.0 { m / n } else { 0.0 };
    }
    out
}

/// Part de `a` (échantillonné tous les 10 m) à plus de `r` m de `b` **et** à plus de [`FLAG_NEAR_M`] de tout passage
/// signalé `flagged` : un morceau de la ligne reçue que le résultat ne suit pas et qu'aucun drapeau n'explique.
fn lost(a: &[P2], b: &[P2], flagged: &[Vec<P2>], r: f64) -> f64 {
    let c = |p: P2| ((p[0] / r).floor() as i64, (p[1] / r).floor() as i64);
    let mut g: HashMap<(i64, i64), Vec<P2>> = HashMap::new();
    densify(b, 5.0, |p| g.entry(c(p)).or_default().push(p));
    let (mut n, mut m) = (0.0, 0.0);
    densify(a, 10.0, |p| {
        let (x, y) = c(p);
        n += 1.0;
        let near = (-1..=1).any(|i| {
            (-1..=1).any(|j| g.get(&(x + i, y + j)).is_some_and(|v| v.iter().any(|w| dist(*w, p) <= r)))
        });
        if !near && flagged.iter().all(|f| ord_graph_match::geo::dist_to_polyline(p, f) > FLAG_NEAR_M) {
            m += 1.0;
        }
    });
    if n > 0.0 {
        m / n
    } else {
        0.0
    }
}

/// Le segment `a → b` est-il rendu à contresens ? `None` : aucune voie à moins de [`ON_EDGE_M`] du milieu.
/// Légal dès qu'une des voies voisines est ouverte dans ce sens (carrefours, voies superposées).
fn against_one_way(
    gf: &MappedGraph,
    idx: &SegIndex,
    fr: &Frame,
    a: (f64, f64),
    b: (f64, f64),
    hits: &mut Vec<Hit>,
) -> Option<bool> {
    let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    hits.clear();
    idx.near(mid.0, mid.1, ON_EDGE_M, hits);
    if hits.is_empty() {
        return None;
    }
    let (pa, pb) = (fr.xy(a.0, a.1), fr.xy(b.0, b.1));
    let pm = fr.xy(mid.0, mid.1);
    let dir = [pb[0] - pa[0], pb[1] - pa[1]];
    let mut edges: Vec<u32> = hits.iter().map(|h| h.edge).collect();
    edges.sort_unstable();
    edges.dedup();
    let mut legal = false;
    for e in edges {
        let pts: Vec<P2> = edge_points_e7(gf, e).iter().map(|p| fr.xy_e7(p.0, p.1)).collect();
        let (mut best, mut bd) = (f64::INFINITY, [0.0, 0.0]);
        for w in pts.windows(2) {
            let d = ord_graph_match::geo::seg_project(pm, w[0], w[1]).0;
            if d < best {
                best = d;
                bd = [w[1][0] - w[0][0], w[1][1] - w[0][1]];
            }
        }
        let fwd = bd[0] * dir[0] + bd[1] * dir[1] >= 0.0;
        let at = gf.edge(e).attrs;
        if (fwd && at.fwd_ok()) || (!fwd && at.bwd_ok()) {
            legal = true;
            break;
        }
    }
    Some(!legal)
}

pub fn run(a: &MatchPlayArgs) -> Result<()> {
    anyhow::ensure!(a.every > 0 && a.rest < a.every, "--rest doit être inférieur à --every");
    let t0 = Instant::now();
    let paths = a.paths.resolve()?;
    let letters = read_letters(&paths.letters)?;
    let wanted: Vec<u64> = letters.keys().copied().collect();
    let gf = MappedGraph::open_mmap(&paths.graph).with_context(|| paths.graph.display().to_string())?;
    let ing = export::ingest(&paths.export, &wanted)?;
    let poly = Poly::read(&paths.poly).map_err(|e| anyhow!("{e}"))?;
    let idx = SegIndex::build(&gf);
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<usize> = (0..ing.tracks.len())
        .filter(|&i| {
            let h = ing.tracks[i].id_hash;
            seen.insert(h) && xxh3_64(&h.to_le_bytes()) % a.every == a.rest
        })
        .collect();
    let lines: Vec<(ViewKind, Vec<P2>)> = ids
        .par_iter()
        .filter_map(|&i| {
            let t = &ing.tracks[i];
            if !t.readable || t.ty > 2 {
                return None;
            }
            let mut l: Vec<P2> = Vec::new();
            for e in &t.edges {
                for p in decode_polyline6(&ing.keys[e.key as usize].0)? {
                    if l.last() != Some(&p) {
                        l.push(p);
                    }
                }
            }
            let view = if t.ty == 0 { ViewKind::Road } else { ViewKind::Gravel };
            (l.len() > 2 && l.iter().all(|p| poly.contains(p[1], p[0]))).then_some((view, l))
        })
        .collect();
    eprintln!(
        "{} lignes entières dans la région ; préparation {:.0} s",
        lines.len(),
        t0.elapsed().as_secs_f64()
    );

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(
            a.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get())).max(1),
        )
        .build()?;
    let wide = CellIndex::wide_list(&gf);
    let t1 = Instant::now();
    let obs: Vec<Obs> = pool.install(|| {
        lines
            .par_iter()
            .map(|(view, ll)| {
                let mut line = ll.clone();
                if !a.forward {
                    line.reverse();
                }
                line.dedup();
                if a.round_trip {
                    let back: Vec<P2> = line.iter().rev().skip(1).copied().collect();
                    line.extend(back);
                }
                let mut o = Obs { l: line.windows(2).map(|w| haversine(w[0], w[1])).sum(), ..Obs::default() };
                let fr = Frame::new(line[0][0], line[0][1]);
                let xy: Vec<P2> = line.iter().map(|p| fr.xy(p[0], p[1])).collect();
                let s: Vec<(f64, f64)> = dp(&xy, 5.0).iter().map(|p| fr.latlon(*p)).collect();
                let t = Instant::now();
                let out = if a.corridor {
                    let own =
                        LineIndex::build(&gf, &wide, &s, INDEX_RADIUS_M, &|| false).expect("pas d'arrêt");
                    fit_line(&gf, &own, *view, &s, &|| false)
                } else {
                    fit_line(&gf, &idx, *view, &s, &|| false)
                };
                o.ms = t.elapsed().as_secs_f64() * 1000.0;
                let f = match out {
                    FitOutcome::Fitted(f) => f,
                    FitOutcome::NothingMatched => {
                        o.status = Status::Nothing;
                        return o;
                    }
                    FitOutcome::Stopped => {
                        o.status = Status::Stopped;
                        return o;
                    }
                };
                o.out = f.distance_m;
                let n = f.points.len();
                // Continuité : points distincts et finis, drapeaux et plages dans les bornes, longueur recoupée.
                let mut sum = 0.0;
                let mut off_net = vec![false; n.saturating_sub(1)];
                for fl in &f.flags {
                    let k = KINDS.iter().position(|k| *k == fl.kind).unwrap_or(0);
                    o.flag_m[k] += fl.length_m;
                    o.flag_n[k] += 1;
                    if fl.from > fl.to || fl.to as usize >= n {
                        o.defects += 1;
                    } else if fl.kind == FlagKind::OffNetwork {
                        for s in &mut off_net[fl.from as usize..fl.to as usize] {
                            *s = true;
                        }
                    }
                }
                if f.flags.windows(2).any(|w| w[0].from > w[1].from) {
                    o.defects += 1;
                }
                if f.unpaved.iter().any(|r| r[0] > r[1] || r[1] as usize >= n) {
                    o.defects += 1;
                }
                let mut flagged = vec![false; n.saturating_sub(1)];
                for fl in f.flags.iter().filter(|fl| matches!(fl.kind, FlagKind::OnFoot | FlagKind::WrongWay))
                {
                    if fl.from <= fl.to && (fl.to as usize) < n {
                        for s in &mut flagged[fl.from as usize..fl.to as usize] {
                            *s = true;
                        }
                    }
                }
                let mut hits = Vec::new();
                for (i, w) in f.points.windows(2).enumerate() {
                    if !(w[0].0.is_finite() && w[0].1.is_finite() && w[1].0.is_finite() && w[1].1.is_finite())
                        || w[0] == w[1]
                    {
                        o.defects += 1;
                        continue;
                    }
                    let d = haversine([w[0].0, w[0].1], [w[1].0, w[1].1]);
                    sum += d;
                    if d > 1000.0 && !off_net[i] {
                        o.jumps += 1;
                    }
                    if !off_net[i] {
                        if let Some(bad) = against_one_way(&gf, &idx, &fr, w[0], w[1], &mut hits) {
                            o.on_edge += d;
                            if bad {
                                o.against += d;
                                if !flagged[i] {
                                    o.against_unflagged += d;
                                }
                            }
                        }
                    }
                }
                if (sum - f.distance_m).abs() > 1.0 {
                    o.defects += 1;
                }
                let res: Vec<P2> = f.points.iter().map(|p| fr.xy(p.0, p.1)).collect();
                o.fo = far(&xy, &res);
                o.bo = far(&res, &xy);
                if a.round_trip {
                    let spans: Vec<Vec<P2>> = f
                        .flags
                        .iter()
                        .filter(|fl| {
                            fl.kind != FlagKind::OffNetwork && fl.from <= fl.to && (fl.to as usize) < n
                        })
                        .map(|fl| res[fl.from as usize..=fl.to as usize].to_vec())
                        .collect();
                    o.lost = lost(&xy, &res, &spans, 50.0);
                }
                o
            })
            .collect()
    });
    let wall = t1.elapsed().as_secs_f64();
    report(a, &obs, wall);
    Ok(())
}

fn report(a: &MatchPlayArgs, obs: &[Obs], wall: f64) {
    let ok: Vec<&Obs> = obs.iter().filter(|o| o.status == Status::Fitted).collect();
    let n = ok.len() as f64;
    let l: f64 = ok.iter().map(|o| o.l).sum();
    let out: f64 = ok.iter().map(|o| o.out).sum();
    let sum = |f: &dyn Fn(&Obs) -> f64| ok.iter().map(|o| f(o)).sum::<f64>();
    let mut dl: Vec<f64> = ok.iter().map(|o| 100.0 * (o.out / o.l - 1.0)).collect();
    let mut ms: Vec<f64> = obs.iter().map(|o| o.ms).collect();
    let pct = |x: f64| format!("{x:.3} %");
    let way = if a.forward { "sens d'origine" } else { "inversé" };
    println!("# {} ({}{})\n", a.label, way, if a.round_trip { ", aller-retour" } else { "" });
    println!(
        "- Échantillon : une trace sur {}, reste {} ; {} lignes entières dans la région, {:.0} km reçus.",
        a.every,
        a.rest,
        obs.len(),
        l / 1000.0
    );
    println!(
        "- Issues : {} recalées, {} sans appariement, {} arrêtées.",
        ok.len(),
        obs.iter().filter(|o| o.status == Status::Nothing).count(),
        obs.iter().filter(|o| o.status == Status::Stopped).count()
    );
    println!("\n## Longueur\n");
    println!("- Variation totale : {:+.2} %", 100.0 * (out / l - 1.0));
    println!(
        "- Par trace : médiane {:+.2} %, p90 {:+.2} %, p99 {:+.2} %",
        q(&mut dl, 0.5),
        q(&mut dl, 0.9),
        q(&mut dl, 0.99)
    );
    let mut a2 = dl.clone();
    a2.iter_mut().for_each(|x| *x = x.abs());
    println!(
        "- Par trace, en valeur absolue : médiane {:.2} %, p90 {:.2} %, p99 {:.2} %",
        q(&mut a2, 0.5),
        q(&mut a2, 0.9),
        q(&mut a2, 0.99)
    );
    println!("\n## Sens interdit\n");
    let on = sum(&|o| o.on_edge);
    println!(
        "- Reste à contresens (mesure indépendante sur le graphe, midi de chaque segment à {ON_EDGE_M} m d'une voie ; légal si une voie voisine est ouverte) : {} de la longueur rendue sur voie ({:.0} % de la longueur rendue est sur voie)",
        pct(100.0 * sum(&|o| o.against) / on),
        100.0 * on / out
    );
    println!(
        "- Dont hors passages `on_foot` / `wrong_way` signalés : {}",
        pct(100.0 * sum(&|o| o.against_unflagged) / on)
    );
    println!(
        "- Longueur signalée `on_foot` + `wrong_way` par le cœur : {}",
        pct(100.0 * (sum(&|o| o.flag_m[0]) + sum(&|o| o.flag_m[1])) / out)
    );
    println!("\n## Écart à la ligne reçue\n");
    println!("| rayon | ligne reçue loin du résultat | résultat loin de la ligne |\n|---|---|---|");
    for (k, r) in RADII.iter().enumerate() {
        println!(
            "| {r:.0} m | {:.3} % | {:.3} % |",
            100.0 * sum(&|o| o.l * o.fo[k]) / l,
            100.0 * sum(&|o| o.out * o.bo[k]) / out
        );
    }
    let over = |k: usize| 100.0 * ok.iter().filter(|o| o.fo[k] > 0.0 || o.bo[k] > 0.0).count() as f64 / n;
    println!("\n- Traces passant à plus de 200 m : {:.1} %, à plus de 500 m : {:.1} %", over(2), over(3));
    if a.round_trip {
        println!(
            "\n- Aller-retour : part de la ligne reçue à plus de 50 m du résultat et à plus de {FLAG_NEAR_M:.0} m de tout passage `on_foot` / `wrong_way` / `detour` : {} ; traces concernées : {:.1} %",
            pct(100.0 * sum(&|o| o.l * o.lost) / l),
            100.0 * ok.iter().filter(|o| o.lost > 0.0).count() as f64 / n
        );
    }
    println!("\n## Drapeaux\n");
    println!("| sorte | traces | % des traces | mètres | % de la longueur rendue |\n|---|---|---|---|---|");
    for (k, kind) in KINDS.iter().enumerate() {
        let t = ok.iter().filter(|o| o.flag_n[k] > 0).count();
        println!(
            "| `{}` | {t} | {:.1} % | {:.0} | {:.3} % |",
            kind.name(),
            100.0 * t as f64 / n,
            sum(&|o| o.flag_m[k]),
            100.0 * sum(&|o| o.flag_m[k]) / out
        );
    }
    println!("\n## Continuité\n");
    println!(
        "- Traces avec un défaut (point doublon ou non fini, drapeau ou plage hors bornes, longueur qui ne recoupe pas les points à 1 m) : {} ({} défauts)",
        ok.iter().filter(|o| o.defects > 0).count(),
        ok.iter().map(|o| o.defects).sum::<u32>()
    );
    println!(
        "- Traces avec un saut de plus de 1 km entre deux points consécutifs hors `off_network` : {}",
        ok.iter().filter(|o| o.jumps > 0).count()
    );
    println!("\n## Durée (un fil par trace, tous les fils occupés)\n");
    println!(
        "- Par trace : médiane {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        q(&mut ms, 0.5),
        q(&mut ms, 0.99),
        q(&mut ms, 1.0)
    );
    println!("- Temps de la passe : {wall:.0} s");
}
