//! Pages offer music, and their policy allows its site, only where a deployment configures it.

use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    routing::get,
    Router,
};
use tower::ServiceExt;

use super::leaderboard_tests::Coordinator;
use crate::config::MediaFolderSettings;

const LISTING: &str =
    "<ListBucketResult><Contents><Key>5day+Songs/Some+Band+-+First+Song.mp3</Key>\
    </Contents></ListBucketResult>";

#[tokio::test]
async fn music_is_offered_and_allowed_only_when_configured() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bucket = format!("http://{}", listener.local_addr().unwrap());
    let listing = Router::new().route("/", get(|| async { LISTING }));
    tokio::spawn(async move { axum::serve(listener, listing).await.unwrap() });

    for configured in [false, true] {
        let coordinator = Coordinator::start_with("http://127.0.0.1:9".into(), |settings| {
            settings.ui_settings.music = configured.then(|| MediaFolderSettings {
                url: format!("{bucket}/5day Songs"),
            });
        })
        .await;
        if let Some(music) = &coordinator.state.music {
            while music.files().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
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
            assert!(
                policy.contains(&format!("media-src 'self' {bucket};")),
                "{policy}"
            );
            assert_eq!(policy.matches(&bucket).count(), 1, "{policy}");
            assert!(page.contains(&format!(
                r#"data-songs="[&quot;{bucket}/5day%20Songs/Some%20Band%20-%20First%20Song.mp3&quot;]""#
            )));
            assert_eq!(page.matches("music-toggle").count(), 2);
            assert_eq!(page.matches("<audio").count(), 1);

            // Every other page has the header's, and a page swapped into this one no player.
            let open = |path: &str, htmx: bool| {
                let mut request = Request::get(path);
                if htmx {
                    request = request
                        .header("HX-Request", "true")
                        .header("HX-Target", "main#main-content");
                }
                let router = coordinator.router.clone();
                let request = request.body(Body::empty()).unwrap();
                async move {
                    let response = router.oneshot(request).await.unwrap();
                    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
                    String::from_utf8(body.to_vec()).unwrap()
                }
            };
            let help = open("/help", false).await;
            assert_eq!(help.matches("music-toggle").count(), 1);
            assert_eq!(help.matches("<audio").count(), 1);
            let lobby = open("/competitions", true).await;
            assert_eq!(lobby.matches("music-toggle").count(), 1);
            assert!(!lobby.contains("<audio"));
        } else {
            assert!(policy.contains("media-src 'self';"), "{policy}");
            assert!(!page.contains("music-toggle"));
        }
        coordinator.stop().await;
    }
}

#[tokio::test]
async fn satellite_manifest_switches_background_video_and_csp_when_configured() {
    let manifest_json = r#"{"updated_at":"2026-12-10T00:00:00Z","loops":{"conus":{"path":"v/conus/2f74b3b9325c29d5.mp4"}}}"#;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bucket = format!("http://{}", listener.local_addr().unwrap());
    let server = Router::new().route("/manifest.json", get(move || async move { manifest_json }));
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

    let coordinator = Coordinator::start_with("http://127.0.0.1:9".into(), |settings| {
        settings.ui_settings.satellite = Some(MediaFolderSettings {
            url: bucket.clone(),
        });
    })
    .await;

    let manifest = coordinator.state.satellite_manifest.as_ref().unwrap();
    for _ in 0..50 {
        if manifest.conus_url().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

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
    assert!(
        policy.contains(&format!("media-src 'self' {bucket};")),
        "{policy}"
    );
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let page = String::from_utf8(body.to_vec()).unwrap();
    assert!(page.contains(&format!(
        r#"data-src="{bucket}/v/conus/2f74b3b9325c29d5.mp4""#
    )));
    coordinator.stop().await;
}

#[tokio::test]
async fn video_responses_are_not_gzipped_so_edge_caches_keep_byte_ranges() {
    use crate::api::satellite::Loop;
    use axum::body::Bytes;

    let coordinator = Coordinator::start_with("http://127.0.0.1:9".into(), |_| {}).await;
    let mp4 = Bytes::from(vec![b'x'; 8192]);
    let source = "https://cdn.star.nesdis.noaa.gov/GOES19/ABI/CONUS/07/GOES19-CONUS-07-625x375.mp4"
        .to_owned();
    let _ = coordinator
        .state
        .satellite
        .get_fresh(source, Duration::from_secs(3600), Duration::from_secs(5), {
            let mp4 = mp4.clone();
            move || async move { Loop::from_test_bytes(mp4) }
        })
        .await;

    let response = coordinator
        .router
        .clone()
        .oneshot(
            Request::get("/satellite.mp4")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers().get(header::CONTENT_ENCODING).is_none(),
        "video/mp4 must not be gzipped"
    );
    assert_eq!(
        response.headers()[header::ACCEPT_RANGES].to_str().unwrap(),
        "bytes"
    );
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
        "8192"
    );
    assert!(
        !response.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .starts_with("W/"),
        "ETag must stay strong"
    );
    coordinator.stop().await;
}
