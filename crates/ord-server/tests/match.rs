//! Le recalage d'une ligne servi par le service (`POST /v1/router/match`, api 1.19) : graphe, vues et polygone
//! **synthétiques** (la grille de 21 × 21 rues de 300 m des tests du générateur), et une seconde grille dont une rue est à
//! sens unique.

mod common;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::generator::*;
use common::*;
use ord_graph_match::geo::encode_polyline6;
use ord_server::{router, AppState};
use serde_json::{json, Value};

struct World {
    _dir: tempfile::TempDir,
    app: Router,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files = write_files(dir.path(), "g1", 21);
        World::from(dir, files)
    }

    /// La rue de `(10, 9)` à `(10, 10)` est à sens unique, vers l'est.
    fn one_way() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = grid_with(21, |r, c, vertical| {
            if r == 10 && c == 9 && !vertical {
                &[("highway", "residential"), ("oneway", "yes")]
            } else {
                &[("highway", "residential")]
            }
        });
        let files = write_files_of(dir.path(), "g1", 21, source);
        World::from(dir, files)
    }

    fn from(dir: tempfile::TempDir, files: Files) -> Self {
        let config = config_with(test_config(), dir.path(), &files);
        let app = router(AppState::new(&config).expect("état"));
        World { _dir: dir, app }
    }

    async fn send(&self, req: Request<Body>) -> Reply {
        send(self.app.clone(), req).await
    }

    async fn fit(&self, body: &Value) -> Reply {
        self.send(post_match(body.to_string())).await
    }
}

fn post_match(body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/router/match")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .unwrap()
}

/// Un point à `north` et `east` mètres d'un carrefour.
fn off(p: [f64; 2], north: f64, east: f64) -> [f64; 2] {
    [p[0] + north / M_LAT, p[1] + east / (M_LAT * LAT0.to_radians().cos())]
}

fn body_of(points: &[[f64; 2]]) -> Value {
    json!({"polyline": encode_polyline6(points), "ride_type": "road"})
}

/// La rue 10, de la colonne `c0` à la colonne `c1`, dans ce sens.
fn along_row(r: usize, c0: usize, c1: usize) -> Vec<[f64; 2]> {
    if c0 <= c1 {
        (c0..=c1).map(|c| node(r, c)).collect()
    } else {
        (c1..=c0).rev().map(|c| node(r, c)).collect()
    }
}

fn assert_fit(r: &Reply) -> Value {
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let v = r.json();
    assert_eq!(v["graph_id"].as_str().unwrap().len(), 16);
    assert!(!v["polyline"].as_str().unwrap().is_empty());
    assert!(v["flags"].is_array() && v["unpaved"].is_array());
    v
}

#[tokio::test]
async fn a_noisy_line_along_a_street_is_fitted_onto_it_without_a_flag() {
    let w = World::new();
    // Dix rues vers l'est, la ligne reçue décalée de 4 m vers le nord.
    let line: Vec<[f64; 2]> = along_row(10, 4, 14).iter().map(|&p| off(p, 4.0, 0.0)).collect();
    let v = assert_fit(&w.fit(&body_of(&line)).await);
    let d = v["distance_m"].as_f64().unwrap();
    assert!((d - 3_000.0).abs() < 10.0, "{d}");
    assert_eq!(v["flags"], json!([]));
    assert_eq!(v["unpaved"], json!([]));
    assert_eq!(v["offroad_m"], 0.0);
    // Même résultat pour le gravel et le VTT sur des rues revêtues.
    for ride in ["gravel", "mtb"] {
        let mut b = body_of(&line);
        b["ride_type"] = json!(ride);
        let g = assert_fit(&w.fit(&b).await);
        assert_eq!(g["polyline"], v["polyline"], "{ride}");
    }
    // Rejoué : même réponse au caractère près.
    assert_eq!(w.fit(&body_of(&line)).await.text, w.fit(&body_of(&line)).await.text);
}

#[tokio::test]
async fn the_line_keeps_its_direction() {
    let w = World::new();
    let east = assert_fit(&w.fit(&body_of(&along_row(10, 4, 14))).await);
    let west = assert_fit(&w.fit(&body_of(&along_row(10, 14, 4))).await);
    let (de, dw) = (east["distance_m"].as_f64().unwrap(), west["distance_m"].as_f64().unwrap());
    assert!((de - dw).abs() < 0.2, "{de} {dw}");
    assert_ne!(east["polyline"], west["polyline"]);
}

#[tokio::test]
async fn a_one_way_street_ridden_the_wrong_way_is_gone_around_and_flagged() {
    let w = World::one_way();
    // Vers l'est : le sens ouvert, rien à signaler.
    let ok = assert_fit(&w.fit(&body_of(&along_row(10, 4, 14))).await);
    assert!((ok["distance_m"].as_f64().unwrap() - 3_000.0).abs() < 10.0, "{ok}");
    assert_eq!(ok["flags"], json!([]));
    // Vers l'ouest : la rue à sens unique est contournée par une rue voisine, 600 m de plus.
    let v = assert_fit(&w.fit(&body_of(&along_row(10, 14, 4))).await);
    let d = v["distance_m"].as_f64().unwrap();
    assert!((d - 3_600.0).abs() < 20.0, "{d}");
    let flags = v["flags"].as_array().unwrap();
    assert_eq!(flags.len(), 1, "{v}");
    let f = &flags[0];
    assert_eq!(f["kind"], "detour");
    assert!((f["added_m"].as_f64().unwrap() - 600.0).abs() < 20.0, "{f}");
    let (from, to) = (f["from"].as_u64().unwrap(), f["to"].as_u64().unwrap());
    assert!(from < to, "{f}");
    assert!(f["length_m"].as_f64().unwrap() > 500.0, "{f}");
}

#[tokio::test]
async fn an_out_and_back_line_is_fitted_whole_not_refused_or_cut() {
    let w = World::new();
    // « Aller-retour » du planificateur : dix rues vers l'est, puis la même ligne en sens inverse.
    let mut line = along_row(10, 4, 14);
    line.extend(along_row(10, 14, 4).into_iter().skip(1));
    let v = assert_fit(&w.fit(&body_of(&line)).await);
    let d = v["distance_m"].as_f64().unwrap();
    assert!((d - 6_000.0).abs() < 15.0, "{d}");
    assert_eq!(v["flags"], json!([]));
    // Un demi-tour au milieu d'une rue de 300 m : l'aller-retour n'est ni allongé jusqu'au carrefour ni supprimé.
    let mid = off(node(10, 4), 0.0, 150.0);
    let short = [node(10, 4), mid, node(10, 4)];
    let v = assert_fit(&w.fit(&body_of(&short)).await);
    let d = v["distance_m"].as_f64().unwrap();
    assert!((d - 300.0).abs() < 5.0, "{d}");
    assert_eq!(v["flags"], json!([]));
}

#[tokio::test]
async fn a_line_without_a_way_under_it_is_not_matched() {
    let w = World::new();
    // 800 m au sud de la grille : dans le polygone (1 km), loin de toute voie.
    let line: Vec<[f64; 2]> = along_row(0, 4, 14).iter().map(|&p| off(p, -800.0, 0.0)).collect();
    let p =
        assert_problem(&w.fit(&body_of(&line)).await, StatusCode::UNPROCESSABLE_ENTITY, "generation_failed");
    assert_eq!(p["details"]["reason"], "route_not_matched");
}

#[tokio::test]
async fn a_line_outside_the_polygon_is_out_of_coverage() {
    let w = World::new();
    let line: Vec<[f64; 2]> = along_row(10, 4, 14).iter().map(|&p| off(p, 20_000.0, 0.0)).collect();
    let p =
        assert_problem(&w.fit(&body_of(&line)).await, StatusCode::UNPROCESSABLE_ENTITY, "out_of_coverage");
    assert_eq!(p["details"]["coverage"], "graph");
}

#[tokio::test]
async fn an_unreadable_short_or_too_long_line_is_an_invalid_input_on_the_polyline() {
    let w = World::new();
    let pointer = |p: &Value| p["details"]["errors"][0]["pointer"].clone();
    // Illisible.
    let mut b = body_of(&along_row(10, 4, 14));
    b["polyline"] = json!("!!!");
    let r = w.fit(&b).await;
    assert_eq!(pointer(&assert_problem(&r, StatusCode::BAD_REQUEST, "invalid_input")), "/polyline");
    // Vide, un point, deux fois le même point.
    for line in [vec![], vec![node(10, 4)], vec![node(10, 4), node(10, 4)]] {
        let r = w.fit(&body_of(&line)).await;
        assert_eq!(pointer(&assert_problem(&r, StatusCode::BAD_REQUEST, "invalid_input")), "/polyline");
    }
    // Plus de 10 000 points : des points distincts, la polyligne tient en 64 Kio (5 chiffres par déplacement).
    let many: Vec<[f64; 2]> =
        (0..10_001).map(|i| [47.2 + (i % 2) as f64 * 1e-5, -1.56 + i as f64 * 1e-6]).collect();
    let r = w.fit(&body_of(&many)).await;
    assert_eq!(pointer(&assert_problem(&r, StatusCode::BAD_REQUEST, "invalid_input")), "/polyline");
    // Plus de 400 km : deux points, ce qui tient dans le corps.
    let r = w.fit(&body_of(&[node(10, 4), off(node(10, 4), 500_000.0, 0.0)])).await;
    assert_eq!(pointer(&assert_problem(&r, StatusCode::BAD_REQUEST, "invalid_input")), "/polyline");
}

#[tokio::test]
async fn a_body_above_64_kib_is_refused_before_anything_else() {
    let w = World::new();
    let big = json!({"polyline": "a".repeat(70_000), "ride_type": "road"});
    let p = assert_problem(&w.fit(&big).await, StatusCode::PAYLOAD_TOO_LARGE, "route_too_large");
    assert_eq!(p["details"]["limit"], "body_bytes");
}

#[tokio::test]
async fn unknown_or_missing_fields_and_other_media_types_are_refused() {
    let w = World::new();
    let mut b = body_of(&along_row(10, 4, 14));
    b["cursor"] = json!(0.5);
    assert_problem(&w.fit(&b).await, StatusCode::BAD_REQUEST, "invalid_input");
    let mut b = body_of(&along_row(10, 4, 14));
    b["ride_type"] = json!("bike");
    assert_problem(&w.fit(&b).await, StatusCode::BAD_REQUEST, "invalid_input");
    let mut b = body_of(&along_row(10, 4, 14));
    b.as_object_mut().unwrap().remove("ride_type");
    assert_problem(&w.fit(&b).await, StatusCode::BAD_REQUEST, "invalid_input");
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/router/match")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(body_of(&along_row(10, 4, 14)).to_string()))
        .unwrap();
    assert_problem(&w.send(req).await, StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type");
}

#[tokio::test]
async fn capabilities_publish_the_match_limits_and_the_contract_describes_the_route() {
    let w = World::new();
    let c = w.send(get("/v1/capabilities")).await.json();
    assert_eq!(c["api_version"], ord_server::API_VERSION);
    assert_eq!(
        c["router"]["match"],
        json!({"enabled": true, "points_max": 10_000, "length_m_max": 400_000.0})
    );
    let doc = serde_json::to_value(ord_server::openapi()).unwrap();
    let op = &doc["paths"]["/v1/router/match"]["post"];
    assert_eq!(op["operationId"], "postRouterMatch");
    assert!(op["parameters"].is_null(), "pas d'en-têtes d'équipe");
    let req = &doc["components"]["schemas"]["MatchRequestV1"];
    assert_eq!(req["required"], json!(["polyline", "ride_type"]));
    let reasons = doc["components"]["schemas"]["GenerationReason"]["enum"].as_array().unwrap();
    assert!(reasons.contains(&json!("route_not_matched")));
}

#[tokio::test]
async fn without_a_generator_the_route_is_unavailable_and_the_capability_says_so() {
    let app = router(AppState::new(&test_config()).expect("état"));
    let r = send(app.clone(), post_match(body_of(&along_row(10, 4, 14)).to_string())).await;
    assert_problem(&r, StatusCode::SERVICE_UNAVAILABLE, "data_unavailable");
    let c = send(app, get("/v1/capabilities")).await.json();
    assert_eq!(c["router"]["match"]["enabled"], false);
}
