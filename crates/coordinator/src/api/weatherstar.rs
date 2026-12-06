//! WeatherStar 4000+ (`vendor/ws4kp`), embedded in the binary and served under
//! [`WEATHERSTAR_PREFIX`] for the lobby's regional forecast frame.

use axum::{
    extract::Path,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};

include!(concat!(env!("OUT_DIR"), "/weatherstar.rs"));

pub const WEATHERSTAR_PREFIX: &str = "/weatherstar/";

/// A WeatherStar file by its path, `index.html` for the folder itself. Its files keep their
/// names across versions, so browsers keep them a day rather than a year. The page is asked for
/// each time: it names the script and styles that fit it by their hash, and a browser holding
/// an older page would load today's script into markup it does not know.
pub async fn serve_weatherstar(path: Option<Path<String>>) -> Response {
    let path = path.map(|Path(path)| path).unwrap_or_default();
    let path = if path.is_empty() { "index.html" } else { &path };
    let caching = if path == "index.html" {
        "no-cache"
    } else {
        "public, max-age=86400"
    };
    match WEATHERSTAR.iter().find(|(file, ..)| *file == path) {
        Some((_, content_type, bytes)) => (
            [
                (header::CONTENT_TYPE, *content_type),
                (header::CACHE_CONTROL, caching),
            ],
            *bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, routing::get, Router};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    fn file(path: &str) -> &'static [u8] {
        WEATHERSTAR
            .iter()
            .find(|(file, ..)| *file == path)
            .unwrap()
            .2
    }

    #[tokio::test]
    async fn the_folder_serves_its_page_and_unknown_files_are_not_found() {
        let router = Router::new()
            .route("/weatherstar/", get(serve_weatherstar))
            .route("/weatherstar/{*path}", get(serve_weatherstar));
        let get = |uri: &str| {
            router
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        };
        let page = get("/weatherstar/").await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(
            page.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        assert_eq!(page.headers()[header::CACHE_CONTROL], "no-cache");
        let font = get("/weatherstar/fonts/Star4000.woff").await.unwrap();
        assert_eq!(font.headers()[header::CONTENT_TYPE], "font/woff");
        assert_eq!(
            font.headers()[header::CACHE_CONTROL],
            "public, max-age=86400"
        );
        assert_eq!(
            get("/weatherstar/../Cargo.toml").await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        // No inline script: the page runs under its own strict policy.
        let html = std::str::from_utf8(file("index.html")).unwrap();
        for script in html.split("<script").skip(1) {
            assert!(
                script.contains(" src="),
                "inline script: <script{}",
                &script[..80.min(script.len())]
            );
        }
    }

    /// A rebuilt script or stylesheet gets a new address, so no browser pairs it with a page
    /// it does not fit.
    #[test]
    fn the_page_names_its_script_and_styles_by_their_hash() {
        let html = std::str::from_utf8(file("index.html")).unwrap();
        for path in ["resources/ws.min.js", "resources/ws.min.css"] {
            let hash = &hex::encode(Sha256::digest(file(path)))[..12];
            assert!(
                html.contains(&format!("\"{path}?_={hash}\"")),
                "index.html should load {path}?_={hash}"
            );
        }
    }
}
