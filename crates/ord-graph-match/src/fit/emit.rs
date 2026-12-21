//! La ligne rendue : les jambes des suites, et la ligne reçue telle quelle là où aucune voie n'a été trouvée.
//!
//! Les longueurs sont celles de la ligne rendue (haversine sur les points émis), pour que `distance_m` et les
//! `length_m` des drapeaux se recoupent exactement.

use super::geom::{Ctx, Tag, Tags};
use super::splice::Chain;
use super::viterbi::Sample;
use super::{FitFlag, Fitted, FlagKind};
use crate::geo::{dist, haversine, P2};

/// Deux points émis plus proches que cela n'en font qu'un, m.
const DEDUP_M: f64 = 0.01;

/// La ligne reçue, préparée : ses points, ceux que garde la simplification, l'abscisse de chacun sur la ligne
/// simplifiée et les points d'appariement.
#[derive(Debug)]
pub(crate) struct Prep {
    pub line: Vec<P2>,
    pub kept: Vec<usize>,
    pub orig_s: Vec<f64>,
    pub samples: Vec<Sample>,
}

struct Raw {
    kind: FlagKind,
    from: usize,
    to: usize,
    added: Option<f64>,
}

struct Out<'a> {
    ctx: &'a Ctx<'a>,
    prep: &'a Prep,
    pts: Vec<P2>,
    flags: Vec<Raw>,
    spans: Vec<[u32; 2]>,
    offroad: Vec<(usize, usize)>,
}

impl Out<'_> {
    fn push(&mut self, p: P2) {
        if self.pts.last().is_none_or(|q| dist(*q, p) > DEDUP_M) {
            self.pts.push(p);
        }
    }

    /// La ligne reçue entre deux points d'appariement, bouts compris : une portion sans voie.
    fn gap(&mut self, a: usize, b: usize) {
        let (sa, sb) = (self.prep.samples[a], self.prep.samples[b]);
        self.push(sa.p);
        let from = self.pts.len() - 1;
        let kept = &self.prep.kept;
        let hi = kept[(sb.seg + 1).min(kept.len() - 1)];
        for j in kept[sa.seg] + 1..=hi {
            let s = self.prep.orig_s[j];
            if s > sa.s + 0.01 && s < sb.s - 0.01 {
                self.push(self.prep.line[j]);
            }
        }
        self.push(sb.p);
        let to = self.pts.len() - 1;
        if to > from {
            self.flags.push(Raw { kind: FlagKind::OffNetwork, from, to, added: None });
        }
    }

    fn chain(&mut self, c: &Chain, tags: &Tags) {
        let mut buf: Vec<P2> = Vec::new();
        // La marque en cours : (marque, premier point).
        let mut open: Option<(Tag, usize)> = None;
        let mut last_to = 0;
        for l in &c.legs {
            buf.clear();
            self.ctx.leg_points(l, &mut buf);
            self.push(buf[0]);
            let from = self.pts.len() - 1;
            for p in &buf[1..] {
                self.push(*p);
            }
            let to = self.pts.len() - 1;
            if to == from {
                continue;
            }
            if self.ctx.geom(l.edge).attrs.offroad() {
                match self.spans.last_mut() {
                    Some(last) if last[1] as usize >= from => last[1] = to as u32,
                    _ => self.spans.push([from as u32, to as u32]),
                }
                self.offroad.push((from, to));
            }
            if open.is_some_and(|(t, _)| t != l.tag) {
                self.close(&mut open, last_to, tags);
            }
            if open.is_none() && l.tag != Tag::None {
                open = Some((l.tag, from));
            }
            last_to = to;
        }
        self.close(&mut open, last_to, tags);
    }

    fn close(&mut self, open: &mut Option<(Tag, usize)>, to: usize, tags: &Tags) {
        let Some((tag, from)) = open.take() else { return };
        let (kind, added) = match tag {
            Tag::Detour(i) => (FlagKind::Detour, Some(tags.added[i as usize])),
            // Sans chemin légal, aucun détour évité à annoncer.
            Tag::OnFoot(i) => (FlagKind::OnFoot, Some(tags.added[i as usize]).filter(|a| *a > 0.0)),
            Tag::Wrong(_) => (FlagKind::WrongWay, None),
            Tag::None => return,
        };
        self.flags.push(Raw { kind, from, to, added });
    }
}

pub(crate) fn emit(ctx: &Ctx<'_>, prep: &Prep, chains: &[Chain], tags: &Tags) -> Fitted {
    let mut o = Out { ctx, prep, pts: Vec::new(), flags: Vec::new(), spans: Vec::new(), offroad: Vec::new() };
    let last_sample = prep.samples.len() - 1;
    if chains[0].s0 > 0 {
        o.gap(0, chains[0].s0);
    }
    for (k, c) in chains.iter().enumerate() {
        o.chain(c, tags);
        let next = chains.get(k + 1).map_or(last_sample, |n| n.s0);
        if next > c.s1 {
            o.gap(c.s1, next);
        }
    }
    let latlon: Vec<(f64, f64)> = o.pts.iter().map(|p| ctx.fr.latlon(*p)).collect();
    let mut cum = vec![0.0; latlon.len()];
    for i in 1..latlon.len() {
        cum[i] = cum[i - 1] + haversine([latlon[i - 1].0, latlon[i - 1].1], [latlon[i].0, latlon[i].1]);
    }
    let mut raw = o.flags;
    raw.sort_by_key(|f| f.from);
    let flags = raw
        .into_iter()
        .map(|f| FitFlag {
            kind: f.kind,
            from: f.from as u32,
            to: f.to as u32,
            length_m: cum[f.to] - cum[f.from],
            added_m: f.added,
        })
        .collect();
    let offroad_m = o.offroad.iter().map(|(a, b)| cum[*b] - cum[*a]).sum();
    Fitted { distance_m: cum[cum.len() - 1], points: latlon, offroad_m, unpaved: o.spans, flags }
}
