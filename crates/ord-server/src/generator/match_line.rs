//! Route `POST /v1/router/match` (api 1.19) : recale une ligne, déjà dans le sens voulu, sur le graphe du générateur
//! (note de conception `docs/design/technique/ord-match-lot1.md`, moteur : [`ord_graph_match::fit`]).
//!
//! - **Sans équipe** : ni en-têtes, ni curseur ; le recalage ne pèse rien, il suit la ligne reçue.
//! - **Même file et même budget** que `/v1/router/route` (`router_max_concurrent`, `router_max_queued`,
//!   `router_budget_ms`) : un recalage n'attend jamais derrière une génération.
//! - **Index par cellule** bâti comme celui d'une retouche (`edit_index_cache_mb`, arêtes larges communes) ; sans ces
//!   arêtes, le service ne recale pas (`enabled: false`).
//!
//! Rien de privé n'est journalisé : ni coordonnée, ni polyligne ; une ligne par requête (type, bande de longueur, issue,
//! durée, nombre de drapeaux par sorte). Les `///` des types sérialisés vont au contrat : ils sont en anglais.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use ord_graph::view::ViewKind;
use ord_graph_match::fit::{fit_line, FitOutcome, Fitted, FlagKind, INDEX_RADIUS_M};
use ord_graph_match::geo::{decode_polyline6, encode_polyline6};
use ord_graph_match::LineIndex;
use ord_loops::{LatLon, RideType};
use ord_loops_check::haversine_m;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::generate::{r1, ride_name, unavailable, CancelOnDrop};
use super::routes::RideTypeV1;
use super::{Ready, GENERATE_BODY_MAX};
use crate::app::AppState;
use crate::problem::{CoverageSource, FieldError, GenerationReason, Problem, ProblemCode, ProblemDetails};
use crate::strict_json::read_json;

/// Points de la polyligne reçue, au plus (après décodage).
pub(crate) const MATCH_POINTS_MAX: usize = 10_000;
/// Longueur de la polyligne reçue, au plus, en mètres.
pub(crate) const MATCH_LENGTH_M_MAX: f64 = 400_000.0;

/// What the service publishes about matching a line to the graph (`/v1/capabilities`, api 1.19).
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct MatchCapabilities {
    /// `POST /v1/router/match` answers; otherwise 503 `data_unavailable`, like the other `/v1/router/*` routes. Needs
    /// the generator and its per-cell spatial index.
    pub enabled: bool,
    /// Points of the polyline at most: beyond, 400 `invalid_input` (pointer `/polyline`).
    pub points_max: usize,
    /// Length of the polyline at most, in metres: beyond, 400 `invalid_input` (pointer `/polyline`).
    pub length_m_max: f64,
}

impl MatchCapabilities {
    pub(super) fn new(enabled: bool) -> Self {
        Self { enabled, points_max: MATCH_POINTS_MAX, length_m_max: MATCH_LENGTH_M_MAX }
    }
}

/// A line to fit onto the graph, already in the direction it will be ridden.
#[derive(Clone, Debug, Deserialize, ToSchema)]
pub struct MatchRequestV1 {
    /// Google polyline, precision 6, at least two distinct points, at most `capabilities.router.match.points_max`
    /// points and `length_m_max` metres. Its direction is kept: the returned line follows it.
    pub polyline: String,
    pub ride_type: RideTypeV1,
}

/// A stretch of the returned line the caller should look at.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct MatchFlagV1 {
    /// Open list, handle an unknown value as a warning: `on_foot` (a one-way stretch ridden against its direction
    /// of 200 m at most, because going around costs too much or no legal path exists), `wrong_way` (a longer one,
    /// no legal path at all), `off_network` (no way under the
    /// line, or pieces that cannot be joined: the stretch is returned as received), `detour` (a legal path clearly longer
    /// or farther than the line: more than 300 m added, or more than 200 m away).
    pub kind: String,
    /// Indices, in the returned `polyline`, of the first and the last point of the stretch (included).
    pub from: u32,
    pub to: u32,
    /// Length of the stretch in the returned line, in metres.
    pub length_m: f64,
    /// `detour`: the length added, in metres; `on_foot`: the detour avoided, when there is a legal one. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_m: Option<f64>,
}

/// The line fitted onto the graph. Distances are measured on the returned line, in metres.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct MatchResponseV1 {
    pub graph_id: String,
    /// Google polyline, precision 6, that starts and ends facing the ends of the received line.
    pub polyline: String,
    pub distance_m: f64,
    /// Length off pavement (surface tag, then `tracktype`, then road class: the rule of `/v1/route-details`); stretches
    /// returned as received (`off_network`) count as paved.
    pub offroad_m: f64,
    /// Ranges of polyline point indices ridden off pavement (same rule as `offroad_m`): `[i, j]` covers points `i` to `j`
    /// included.
    pub unpaved: Vec<[u32; 2]>,
    /// Stretches to look at, sorted by `from`.
    pub flags: Vec<MatchFlagV1>,
}

/// Une demande validée.
#[derive(Clone, Debug)]
pub(crate) struct MatchInput {
    pub line: Vec<LatLon>,
    pub ride: RideType,
    /// Longueur de la ligne (m), pour la bande journalisée.
    pub length_m: f64,
}

/// Bande de la longueur reçue, seule mesure de la requête qui soit journalisée.
fn band(length_m: f64) -> &'static str {
    match length_m {
        d if d < 20_000.0 => "<20km",
        d if d < 50_000.0 => "20-50km",
        d if d < 100_000.0 => "50-100km",
        _ => ">=100km",
    }
}

fn view_of(ride: RideType) -> ViewKind {
    if ride.view_index() == 0 {
        ViewKind::Road
    } else {
        ViewKind::Gravel
    }
}

fn validate(req: &MatchRequestV1) -> Result<MatchInput, Problem> {
    let ride = match req.ride_type {
        RideTypeV1::Road => RideType::Road,
        RideTypeV1::Gravel => RideType::Gravel,
        RideTypeV1::Mtb => RideType::Mtb,
    };
    let invalid = |m: &str| Problem::invalid_input("invalid request", vec![FieldError::new("/polyline", m)]);
    let Some(points) = decode_polyline6(&req.polyline) else {
        return Err(invalid("not a valid Google polyline of precision 6"));
    };
    if points.len() > MATCH_POINTS_MAX {
        return Err(invalid("more points than capabilities.router.match.points_max"));
    }
    // Les doublons en E7 retirés, comme une retouche.
    let mut line: Vec<LatLon> = Vec::with_capacity(points.len());
    let mut last = None;
    for p in points {
        let e7 = LatLon::new(p[0], p[1]).to_e7();
        if last != Some(e7) {
            line.push(LatLon::from_e7(e7));
            last = Some(e7);
        }
    }
    if line.len() < 2 {
        return Err(invalid("needs at least two distinct points"));
    }
    let length_m: f64 =
        line.windows(2).map(|w| haversine_m((w[0].lat, w[0].lon), (w[1].lat, w[1].lon))).sum();
    if length_m > MATCH_LENGTH_M_MAX {
        return Err(invalid("longer than capabilities.router.match.length_m_max"));
    }
    Ok(MatchInput { line, ride, length_m })
}

fn timeout() -> Problem {
    Problem::new(ProblemCode::Timeout, "match budget exceeded")
}

fn not_matched() -> Problem {
    Problem::with_details(
        ProblemCode::GenerationFailed,
        "no way of the graph lies along the line",
        ProblemDetails { reason: Some(GenerationReason::RouteNotMatched), ..Default::default() },
    )
}

/// Ce que le calcul rend au handler : la réponse et le décompte des drapeaux par sorte.
struct Outcome {
    response: MatchResponseV1,
    flags: [usize; 4],
}

const KINDS: [FlagKind; 4] = [FlagKind::OnFoot, FlagKind::WrongWay, FlagKind::OffNetwork, FlagKind::Detour];

impl Ready {
    pub(crate) async fn match_line(self: &Arc<Self>, input: MatchInput) -> Result<MatchResponseV1, Problem> {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(self.cfg.router_budget_ms);
        let ride = ride_name(input.ride);
        let length_band = band(input.length_m);
        let outcome = self.match_inner(input, deadline).await;
        let duration = started.elapsed();
        metrics::histogram!("ord_match_duration_seconds", "ride_type" => ride).record(duration.as_secs_f64());
        let (result, reason) = match &outcome {
            Ok(_) => ("ok", String::new()),
            Err(p) => {
                let reason = p
                    .details
                    .as_ref()
                    .and_then(|d| d.reason.map(|r| serde_json::to_value(r).ok()))
                    .flatten()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                (p.code.as_str(), reason)
            }
        };
        metrics::counter!("ord_match_requests_total", "outcome" => result, "reason" => reason.clone())
            .increment(1);
        let counts = outcome.as_ref().map_or([0; 4], |o| o.flags);
        for (kind, n) in KINDS.iter().zip(counts) {
            if n > 0 {
                metrics::counter!("ord_match_flags_total", "kind" => kind.name()).increment(n as u64);
            }
        }
        tracing::info!(
            ride_type = ride,
            length_band,
            outcome = result,
            reason = reason.as_str(),
            on_foot = counts[0],
            wrong_way = counts[1],
            off_network = counts[2],
            detour = counts[3],
            duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            "match a line"
        );
        outcome.map(|o| o.response)
    }

    async fn match_inner(self: &Arc<Self>, input: MatchInput, deadline: Instant) -> Result<Outcome, Problem> {
        if self.cell_wide.is_none() {
            return Err(unavailable());
        }
        // Aucun point dans la couverture : rien à recaler ; quelques-uns dehors suffisent à passer, ils sortent en
        // `off_network`.
        if !input.line.iter().any(|&p| self.in_coverage(p)) {
            return Err(Problem::with_details(
                ProblemCode::OutOfCoverage,
                "no point of the line is inside the area the router covers",
                ProblemDetails { coverage: Some(CoverageSource::Graph), ..Default::default() },
            ));
        }
        let permit = self.router_slot(deadline).await?;
        let cancel = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(Arc::clone(&cancel));
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            me.compute_match(&input, deadline, &cancel)
        })
        .await
        .map_err(|_| Problem::internal())?
    }

    /// Le calcul, sur un fil bloquant.
    fn compute_match(
        &self,
        input: &MatchInput,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Problem> {
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        let Some(wide) = &self.cell_wide else { return Err(unavailable()) };
        let gf = self.engine.base();
        let line: Vec<(f64, f64)> = input.line.iter().map(|p| (p.lat, p.lon)).collect();
        let stop = || cancel.load(Ordering::Relaxed) || Instant::now() >= deadline;
        // L'index du seul couloir de la ligne : celui des cellules entières coûte 1,6 s pour 50 km sur la planète.
        let Some(idx) = LineIndex::build(gf, wide, &line, INDEX_RADIUS_M, &stop) else {
            return Err(timeout());
        };
        match fit_line(gf, &idx, view_of(input.ride), &line, &stop) {
            FitOutcome::Stopped => Err(timeout()),
            FitOutcome::NothingMatched => Err(not_matched()),
            FitOutcome::Fitted(f) => Ok(self.render_match(&f)),
        }
    }

    fn render_match(&self, f: &Fitted) -> Outcome {
        let points: Vec<[f64; 2]> = f.points.iter().map(|&(lat, lon)| [lat, lon]).collect();
        let mut counts = [0usize; 4];
        let flags = f
            .flags
            .iter()
            .map(|g| {
                if let Some(i) = KINDS.iter().position(|&k| k == g.kind) {
                    counts[i] += 1;
                }
                MatchFlagV1 {
                    kind: g.kind.name().to_owned(),
                    from: g.from,
                    to: g.to,
                    length_m: r1(g.length_m),
                    added_m: g.added_m.map(r1),
                }
            })
            .collect();
        Outcome {
            response: MatchResponseV1 {
                graph_id: self.graph_id.clone(),
                polyline: encode_polyline6(&points),
                distance_m: r1(f.distance_m),
                offroad_m: r1(f.offroad_m),
                unpaved: f.unpaved.clone(),
                flags,
            },
            flags: counts,
        }
    }
}

// Recalage d'une ligne sur le graphe.
#[utoipa::path(
    post,
    path = "/v1/router/match",
    summary = "Fit a line onto the bike graph",
    description = "Fits a line, already in the direction it will be ridden, onto the generator's graph for a ride type: \
the answer is a rideable line in that direction, as close as possible to the one received, and starts and ends facing its \
ends. One-way streets are avoided by a local detour; where going around costs too much, or no legal path exists, the wrong \
way is kept and flagged (`on_foot`, `wrong_way`). Stretches with no way under them, or pieces that cannot be joined, are \
returned as received (`off_network`); a legal path clearly longer or farther than the line is flagged `detour`. There are no \
team headers. It shares its queue and budget with `/v1/router/route`. Nothing from the request is logged.",
    operation_id = "postRouterMatch",
    tag = "router",
    request_body(content = MatchRequestV1, content_type = "application/json"),
    responses(
        (status = 200, description = "Fitted line", body = MatchResponseV1),
        (status = 400, description = "Invalid input (pointer `/polyline`: unreadable, fewer than two distinct points, more than `capabilities.router.match.points_max` points or longer than `length_m_max`)", body = crate::problem::ProblemBody, content_type = "application/problem+json"),
        (status = 413, description = "Request body above 64 KiB", body = crate::problem::ProblemBody, content_type = "application/problem+json"),
        (status = 415, description = "Content-Type is not application/json", body = crate::problem::ProblemBody, content_type = "application/problem+json"),
        (status = 422, description = "No point inside the coverage (`out_of_coverage`, `details.coverage = graph`) or no way matched (`generation_failed`, `details.reason = route_not_matched`)", body = crate::problem::ProblemBody, content_type = "application/problem+json"),
        (status = 503, description = "Router unavailable (`data_unavailable`, `details.source = graph`) or queue full (`overloaded`); with `Retry-After`", body = crate::problem::ProblemBody, content_type = "application/problem+json",
            headers(("Retry-After" = u64, description = "Seconds to wait before retrying"))),
        (status = 504, description = "Budget exceeded (`timeout`)", body = crate::problem::ProblemBody, content_type = "application/problem+json"),
    )
)]
pub(crate) async fn post_match(State(state): State<AppState>, req: Request) -> Result<Response, Problem> {
    let ready = Arc::clone(state.generator().ready().ok_or_else(unavailable)?);
    let body: MatchRequestV1 = read_json(req, GENERATE_BODY_MAX).await?;
    let input = validate(&body)?;
    ready.match_line(input).await.map(|r| Json(r).into_response())
}

/// Chemins des handlers pour la dérive OpenAPI.
pub(crate) mod paths {
    pub(crate) use super::__path_post_match;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_never_carry_the_length() {
        assert_eq!(band(0.0), "<20km");
        assert_eq!(band(20_000.0), "20-50km");
        assert_eq!(band(99_999.0), "50-100km");
        assert_eq!(band(400_000.0), ">=100km");
    }

    #[test]
    fn mtb_rides_the_gravel_view() {
        assert_eq!(view_of(RideType::Road), ViewKind::Road);
        assert_eq!(view_of(RideType::Gravel), ViewKind::Gravel);
        assert_eq!(view_of(RideType::Mtb), ViewKind::Gravel);
    }
}
