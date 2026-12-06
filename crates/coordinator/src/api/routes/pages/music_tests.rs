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
