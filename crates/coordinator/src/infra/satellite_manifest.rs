//! Cached reader for `manifest.json` in a CDN-backed satellite video bucket.
//!
//! `coordinator sync-satellite` uploads immutable versioned MP4s (`v/<slug>/<hash>.mp4`)
//! and publishes `manifest.json` pointing each loop key (`conus`, `ne/geocolor`, …) at its
//! current object path. The coordinator polls `manifest.json` in the background and renders
//! those immutable CDN URLs straight into page markup, falling back to local `/satellite…`
//! routes whenever the manifest is unconfigured, still loading, or missing a key.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::ensure;
use reqwest::{redirect::Policy, StatusCode, Url};
use serde::{Deserialize, Serialize};

use super::refresh_cache::RefreshCache;

const USER_AGENT: &str = concat!("coordinator/", env!("CARGO_PKG_VERSION"));
const REFRESH_AFTER: Duration = Duration::from_secs(5 * 60);
const MAX_BYTES: usize = 256 * 1024;
pub const MANIFEST_KEY: &str = "manifest.json";

/// Contents of `manifest.json` written by `sync-satellite` and read by the coordinator.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SatelliteManifestData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub loops: BTreeMap<String, ManifestEntry>,
    /// Superseded object paths kept for a retention window so in-flight browsers and edge
    /// caches never hit 404 before `sync-satellite` deletes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired: Vec<RetiredObject>,
}

/// One live loop entry in `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Relative object path under the bucket/prefix, e.g. `v/conus/2f74b3b9325c29d5.mp4`.
    pub path: String,
    /// Upstream NOAA `ETag` used by `sync-satellite` for `If-None-Match`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noaa_etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// An older immutable object scheduled for deletion once its retention window expires.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredObject {
    pub path: String,
    pub retired_at: String,
}

/// Live view of a remote satellite bucket's `manifest.json`.
#[derive(Clone)]
pub struct SatelliteManifest {
    base: Url,
    base_str: String,
    manifest: Arc<RefreshCache<&'static str, SatelliteManifestData>>,
}

impl SatelliteManifest {
    pub fn new(base: Url) -> Self {
        let base_str = base.as_str().trim_end_matches('/').to_owned();
        Self {
            base,
            base_str,
            manifest: Arc::new(RefreshCache::new()),
        }
    }

    /// Configured base URL (for CSP `media-src`).
    pub fn base_url(&self) -> &str {
        &self.base_str
    }

    /// Start a background refresh if due, without blocking.
    pub fn warm(&self) {
        let base = self.base.clone();
        self.manifest
            .refresh("manifest", REFRESH_AFTER, move || fetch_manifest(base));
    }

    /// Wait up to `wait` for an initial or due refresh, useful for admin inspection pages.
    pub async fn warm_wait(&self, wait: Duration) {
        let base = self.base.clone();
        let _ = self
            .manifest
            .get_fresh("manifest", REFRESH_AFTER, wait, move || {
                fetch_manifest(base)
            })
            .await;
    }

    /// Timestamp of the last manifest publication, if loaded.
    pub fn updated_at(&self) -> Option<String> {
        self.warm();
        self.manifest
            .peek(&"manifest")
            .and_then(|data| data.value.updated_at.clone())
    }

    /// Resolve a loop key (`"conus"` or `"{sector}/{view}"`) to its full immutable CDN URL
    /// and per-loop update timestamp (falling back to the manifest's `updated_at`).
    pub fn entry_for(&self, key: &str) -> Option<(String, Option<String>)> {
        self.warm();
        let data = self.manifest.peek(&"manifest")?;
        let entry = data.value.loops.get(key)?;
        if !is_safe_relative_path(&entry.path) {
            return None;
        }
        let updated_at = entry
            .updated_at
            .clone()
            .or_else(|| data.value.updated_at.clone());
        Some((format!("{}/{}", self.base_str, entry.path), updated_at))
    }

    /// Resolve a loop key (`"conus"` or `"{sector}/{view}"`) to its full immutable CDN URL.
    pub fn url_for(&self, key: &str) -> Option<String> {
        self.entry_for(key).map(|(url, _)| url)
    }

    /// Resolve the public page background loop URL, if present in the manifest.
    pub fn conus_url(&self) -> Option<String> {
        self.url_for("conus")
    }

    /// Resolve a regional sector+view URL, if present in the manifest.
    pub fn sector_view_url(&self, sector: &str, view: &str) -> Option<String> {
        self.url_for(&format!("{sector}/{view}"))
    }
}

/// Reject absolute paths, traversal segments, schemes, or unexpected characters in manifest paths.
pub fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    })
}

async fn fetch_manifest(base: Url) -> anyhow::Result<SatelliteManifestData> {
    let url = format!("{}/{MANIFEST_KEY}", base.as_str().trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
        .build()?;
    let mut response = client.get(&url).send().await?;
    ensure!(
        response.status() == StatusCode::OK,
        "fetching {url} got {}",
        response.status()
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(
            body.len() <= MAX_BYTES,
            "{url} is larger than {MAX_BYTES} bytes"
        );
    }
    let data: SatelliteManifestData = serde_json::from_slice(&body)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};

    #[test]
    fn safe_relative_paths_reject_traversal_and_absolute_urls() {
        assert!(is_safe_relative_path("v/conus/2f74b3b9325c29d5.mp4"));
        assert!(is_safe_relative_path("v/ne-geocolor/50a56809235a3c67.mp4"));
        assert!(!is_safe_relative_path(""));
        assert!(!is_safe_relative_path("/v/conus/a.mp4"));
        assert!(!is_safe_relative_path("v/../secret.mp4"));
        assert!(!is_safe_relative_path("https://evil.example/x.mp4"));
        assert!(!is_safe_relative_path("v/conus/a.mp4?x=1"));
        assert!(!is_safe_relative_path("v/conus/a.mp4#frag"));
    }

    #[tokio::test]
    async fn manifest_resolves_safe_urls_and_ignores_unsafe_entries() {
        let manifest_json = serde_json::to_string(&SatelliteManifestData {
            updated_at: Some("2026-12-10T00:00:00Z".into()),
            loops: BTreeMap::from([
                (
                    "conus".into(),
                    ManifestEntry {
                        path: "v/conus/2f74b3b9325c29d5.mp4".into(),
                        noaa_etag: Some("\"e1\"".into()),
                        updated_at: None,
                    },
                ),
                (
                    "ne/geocolor".into(),
                    ManifestEntry {
                        path: "v/ne-geocolor/50a56809235a3c67.mp4".into(),
                        noaa_etag: None,
                        updated_at: None,
                    },
                ),
                (
                    "ne/visible".into(),
                    ManifestEntry {
                        path: "https://evil.example/bad.mp4".into(),
                        noaa_etag: None,
                        updated_at: None,
                    },
                ),
            ]),
            retired: Vec::new(),
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/manifest.json",
            get(move || {
                let body = manifest_json.clone();
                async move { body }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let reader = SatelliteManifest::new(Url::parse(&format!("http://{addr}/")).unwrap());
        assert_eq!(reader.base_url(), format!("http://{addr}"));
        reader.warm();
        for _ in 0..50 {
            if reader.conus_url().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            reader.conus_url().as_deref(),
            Some(format!("http://{addr}/v/conus/2f74b3b9325c29d5.mp4").as_str())
        );
        assert_eq!(
            reader.sector_view_url("ne", "geocolor").as_deref(),
            Some(format!("http://{addr}/v/ne-geocolor/50a56809235a3c67.mp4").as_str())
        );
        assert_eq!(reader.sector_view_url("ne", "visible"), None);
        assert_eq!(reader.sector_view_url("ak", "geocolor"), None);
    }
}
