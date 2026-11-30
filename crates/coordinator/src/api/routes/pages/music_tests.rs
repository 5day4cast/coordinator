//! The lobby offers its music, and the pages' policy allows its site, only where a deployment
//! configures it.

use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
};
use tower::ServiceExt;

use super::leaderboard_tests::Coordinator;
use crate::config::MusicSettings;

#[tokio::test]
async fn music_is_offered_and_allowed_only_when_configured() {
    for configured in [false, true] {
        let coordinator = Coordinator::start_with("http://127.0.0.1:9".into(), |settings| {
            settings.ui_settings.music = configured.then(|| MusicSettings {
                url: "https://songs.example/5day".into(),
                songs: vec!["Some Band - First Song.mp3".into()],
            });
        })
        .await;
        let response = coordinator
            .router
            .clone()
            .oneshot(Request::get("/competitions").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .to_owned();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let page = String::from_utf8(body.to_vec()).unwrap();

        if configured {
            assert!(policy.contains("media-src 'self' https://songs.example;"));
            assert_eq!(policy.matches("songs.example").count(), 1, "{policy}");
            assert!(page.contains(
                r#"data-songs="[&quot;https://songs.example/5day/Some%20Band%20-%20First%20Song.mp3&quot;]""#
            ));
        } else {
            assert!(policy.contains("media-src 'self';"), "{policy}");
            assert!(!page.contains("weatherstar-music"));
        }
        coordinator.stop().await;
    }
}
