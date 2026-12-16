//! A station's past results come from the oracle, for a competition's own stations only.

use axum::{
    body::{to_bytes, Body},
    extract::Query,
    http::{Request, StatusCode},
    routing::get,
    Json, Router,
};
use serde_json::json;
use std::collections::HashMap;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;

use super::leaderboard_tests::Coordinator;

#[tokio::test]
async fn past_results_are_the_oracle_s_for_a_competition_s_own_stations() {
    let (url, oracle) = oracle().await;
    let coordinator = Coordinator::start(url).await;
    let start = OffsetDateTime::now_utc() + Duration::hours(6);
    let competition = coordinator.competition(start, &["KORD", "KDEN"], 10).await;

    let (status, body) = open(&coordinator, competition.id, "KORD").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Last 30 days"), "{body}");
    assert!(body.contains("Dec 11: forecast 60°, got 63.0°"), "{body}");

    let (status, body) = open(&coordinator, competition.id, "KDEN").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("past results are unavailable right now"),
        "{body}"
    );

    let (status, _) = open(&coordinator, competition.id, "KJFK").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = open(&coordinator, Uuid::now_v7(), "KORD").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    coordinator.stop().await;
    oracle.abort();
}

async fn open(coordinator: &Coordinator, competition: Uuid, station: &str) -> (StatusCode, String) {
    let mut path = format!("/competitions/{competition}/stations/{station}/history");
    for _ in 0..=coordinator_templates::fragments::loading::MAX_ASKS {
        let response = coordinator
            .router
            .clone()
            .oneshot(Request::get(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        if !body.contains("hx-trigger=\"load delay:") {
            return (status, body);
        }
        let next = body
            .split_once("hx-get=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .expect("loading fragment has a retry URL")
            .0;
        assert!(next.starts_with(&format!(
            "/competitions/{competition}/stations/{station}/history?again="
        )));
        path = next.to_owned();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    panic!("history fragment never finished loading")
}

/// An oracle with one past day at KORD, which fails for any other station.
async fn oracle() -> (String, tokio::task::JoinHandle<()>) {
    let event = json!({
        "readings": [
            { "target": "KORD", "metric": "temp_high", "baseline": 41, "observed": null },
            { "target": "KDEN", "metric": "temp_high", "baseline": 41, "observed": null }
        ],
        "entries": [],
        "attestation": null
    });
    let app = Router::new()
        .route("/stations", get(|| async { Json(json!([])) }))
        .route(
            "/oracle/events/{id}",
            get(move || async move { Json(event) }),
        )
        .route(
            "/oracle/lines/history",
            get(|Query(query): Query<HashMap<String, String>>| async move {
                if query["targets"] != "KORD" {
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                Ok(Json(json!([{
                    "target": "KORD",
                    "metric": "temp_high",
                    "window_start": "2026-12-11T00:00:00Z",
                    "baseline": 60.0,
                    "observed": 62.96
                }])))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, server)
}
