//! A station's hourly forecast is asked of NOAA only for a competition that has not started, and
//! only for its own stations. These end before NOAA is asked.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;

use super::leaderboard_tests::Coordinator;

async fn get(coordinator: &Coordinator, competition: Uuid, station: &str) -> (StatusCode, String) {
    let path = format!("/competitions/{competition}/stations/{station}/hourly");
    let response = coordinator
        .router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn hourly_forecasts_are_for_a_competition_s_own_stations_until_it_starts() {
    let coordinator = Coordinator::start("http://127.0.0.1:9".into()).await;
    let now = OffsetDateTime::now_utc();
    let open = coordinator
        .competition(now + Duration::hours(6), &["KORD"], 10)
        .await;
    let started = coordinator
        .competition(now - Duration::hours(1), &["KORD"], 10)
        .await;

    let (status, body) = get(&coordinator, open.id, "KORD").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"id="hourly-KORD""#) && body.contains("hourly forecasts"),
        "{body}"
    );

    let (status, _) = get(&coordinator, open.id, "KJFK").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&coordinator, Uuid::now_v7(), "KORD").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = get(&coordinator, started.id, "KORD").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("View the leaderboard"), "{body}");
    coordinator.stop().await;
}
