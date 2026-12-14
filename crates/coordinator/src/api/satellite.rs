//! NOAA's latest GOES-19 satellite loop of the country, the public pages' moving background
//! (`layouts/base`), and its loops of each region in several views, which a city's picks open
//! (`entry_form`). The server fetches each at most every [`REFRESH_AFTER`] and serves its own
//! copy, so visitors share one download and never contact NOAA.

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, IF_RANGE, LOCATION, RANGE},
        HeaderMap, HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use crate::{startup::AppState, templates::assets::serve_bytes};
use coordinator_core::satellite::{sector_source, SOURCE};
#[cfg(test)]
use coordinator_core::satellite::{PAST_EDGE, SECTORS};

pub use coordinator_core::satellite::{
    all_sources, live_loop_options, loop_hours, sector_for, sector_loop, LiveLoopOption,
    LoopSource, WideLoop, NOAA_BASE_URL, VIEWS, WIDE_LOOPS,
};

pub const SATELLITE_PATH: &str = "/satellite.mp4";
pub const SECTOR_LOOP_PATH: &str = "/satellite/{sector}/{view}";
/// Maximum distinct NOAA satellite loops kept in coordinator RAM at once.
pub const MAX_CACHE_KEYS: usize = 32;
/// Maximum aggregate MP4 payload bytes retained across all cached satellite loops.
pub const MAX_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Evict unread satellite loops from RAM after this idle period.
pub const CACHE_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
/// Cap simultaneous outbound NOAA fetches across distinct satellite keys.
const MAX_CONCURRENT_NOAA_FETCHES: usize = 4;

static NOAA_FETCH_SEM: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_NOAA_FETCHES)));
pub const USER_AGENT: &str = concat!(
    "coordinator/",
    env!("CARGO_PKG_VERSION"),
    " (https://5day4cast.com/; 5day4cast@protonmail.com)"
);
const REFRESH_AFTER: Duration = Duration::from_secs(30 * 60);
/// Browsers keep their copy as long as the server keeps its own, then ask whether it changed.
const CACHE_POLICY: &str = "public, max-age=1800";
/// How long a request waits for a due download before it takes the older copy, so the first
/// visitor after a quiet night never gets the night's loop.
const WAIT: Duration = Duration::from_secs(20);
/// NOAA's loops are about 1 to 4 MB.
pub const MAX_BYTES: usize = 20_000_000;
const MIN_MP4_BYTES: usize = 12;

/// Verify that a downloaded response looks like a valid MP4 loop rather than an HTML error page
/// or truncated body.
pub fn validate_mp4(content_type: Option<&str>, bytes: &[u8]) -> anyhow::Result<()> {
    anyhow::ensure!(
        bytes.len() >= MIN_MP4_BYTES && bytes.len() <= MAX_BYTES,
        "NOAA satellite loop size {} is outside {MIN_MP4_BYTES}..={MAX_BYTES}",
        bytes.len()
    );
    if let Some(ct) = content_type {
        let mime = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        anyhow::ensure!(
            mime.is_empty() || mime.starts_with("video/") || mime == "application/octet-stream",
            "unexpected NOAA satellite content-type {ct:?}"
        );
    }
    anyhow::ensure!(
        &bytes[4..8] == b"ftyp",
        "NOAA satellite response is not an ISO MP4 container (missing ftyp box)"
    );
    Ok(())
}

/// A download of the loop. Its ETag is a hash of its bytes, so a copy fetched again unchanged
/// keeps the tag browsers already hold.
#[derive(Clone)]
pub struct Loop {
    video: Bytes,
    etag: HeaderValue,
    noaa_etag: Option<String>,
}

impl Loop {
    fn new(video: Bytes, noaa_etag: Option<String>) -> anyhow::Result<Self> {
        let hash = Sha256::digest(&video);
        let etag = HeaderValue::from_str(&format!("\"{}\"", hex::encode(&hash[..8])))?;
        Ok(Self {
            video,
            etag,
            noaa_etag,
        })
    }

    pub fn byte_len(&self) -> usize {
        self.video.len()
    }

    #[cfg(test)]
    pub(crate) fn from_test_bytes(video: Bytes) -> anyhow::Result<Self> {
        Self::new(video, None)
    }
}

fn cdn_redirect(url: &str) -> Option<Response> {
    let location = HeaderValue::from_str(url).ok()?;
    Some(
        (
            StatusCode::TEMPORARY_REDIRECT,
            [
                (LOCATION, location),
                (
                    CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=300"),
                ),
            ],
        )
            .into_response(),
    )
}

/// The cached loop, or 503 until a first download succeeds. When a mirrored CDN manifest
/// holds this loop, redirects the client directly to the CDN instead of proxying into RAM.
pub async fn serve_satellite(State(state): State<Arc<AppState>>, request: HeaderMap) -> Response {
    if let Some(redirect) = state
        .satellite_manifest
        .as_ref()
        .and_then(|manifest| manifest.conus_url())
        .and_then(|url| cdn_redirect(&url))
    {
        return redirect;
    }
    serve_cached(&state, SOURCE.to_owned(), request).await
}

/// A view of a region, fetched on its first request, or 404 for one not in `SECTORS` and
/// [`VIEWS`]. Redirects directly to the mirrored CDN when configured and present.
pub async fn serve_sector_loop(
    State(state): State<Arc<AppState>>,
    Path((sector, view)): Path<(String, String)>,
    request: HeaderMap,
) -> Response {
    let Some(source) = sector_source(&sector, &view) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let view_name = view.strip_suffix(".mp4").unwrap_or(&view);
    if let Some(redirect) = state
        .satellite_manifest
        .as_ref()
        .and_then(|manifest| manifest.sector_view_url(&sector, view_name))
        .and_then(|url| cdn_redirect(&url))
    {
        return redirect;
    }
    serve_cached(&state, source, request).await
}

async fn serve_cached(state: &AppState, source: String, request: HeaderMap) -> Response {
    let previous = state
        .satellite
        .peek(&source)
        .map(|fetched| fetched.value.clone());
    let cached = state
        .satellite
        .get_fresh(source.clone(), REFRESH_AFTER, WAIT, move || {
            fetch(source, previous)
        })
        .await;
    match cached.value() {
        Some(video) => respond(request, video),
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// 304 to a browser holding this copy. Otherwise the loop, or the byte range asked for, since
/// Safari plays a video only from a server that answers them.
fn respond(mut request: HeaderMap, video: &Loop) -> Response {
    let holds = |header| {
        request
            .get(header)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|tags| {
                tags.split(',')
                    .map(str::trim)
                    .any(|tag| tag.as_bytes() == video.etag.as_bytes())
            })
    };
    if holds(IF_NONE_MATCH) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (ETAG, video.etag.clone()),
                (CACHE_CONTROL, HeaderValue::from_static(CACHE_POLICY)),
            ],
        )
            .into_response();
    }
    // A range to finish an older copy would splice two loops; that browser gets this one whole.
    if request.contains_key(IF_RANGE) && !holds(IF_RANGE) {
        request.remove(RANGE);
    }
    let mut response = serve_bytes(&request, video.video.clone(), "video/mp4", CACHE_POLICY);
    response.headers_mut().insert(ETAG, video.etag.clone());
    response
}

async fn fetch(source: String, previous: Option<Loop>) -> anyhow::Result<Loop> {
    let _permit = NOAA_FETCH_SEM
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| anyhow::anyhow!("NOAA satellite fetch semaphore closed"))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(USER_AGENT)
        .build()?;
    let mut request = client.get(&source);
    if let Some(etag) = previous.as_ref().and_then(|p| p.noaa_etag.as_deref()) {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let mut response = request.send().await?;
    if response.status() == StatusCode::NOT_MODIFIED {
        if let Some(existing) = previous {
            return Ok(existing);
        }
    }
    let response_status = response.error_for_status_ref().map(|_| ());
    response_status?;
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let noaa_etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut video = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        video.extend_from_slice(&chunk);
        anyhow::ensure!(
            video.len() <= MAX_BYTES,
            "NOAA's satellite loop is over {MAX_BYTES} bytes"
        );
    }
    validate_mp4(content_type.as_deref(), &video)?;
    Loop::new(video.into(), noaa_etag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_state_plays_one_region_s_loop() {
        let states: Vec<_> = SECTORS.iter().flat_map(|(.., states)| *states).collect();
        let mut unique = states.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(states.len(), unique.len(), "a state is in two regions");
        assert_eq!(states.len(), 51, "every state and DC");
        assert_eq!(sector_loop("ME", -70.3).as_deref(), Some("/satellite/ne"));
        assert_eq!(sector_loop("CA", -118.4).as_deref(), Some("/satellite/psw"));
        assert_eq!(sector_loop("PR", -66.0), None);
    }

    #[test]
    fn each_view_is_noaa_s_loop_of_that_product_over_the_region() {
        assert_eq!(
            sector_source("ne", "lightning").as_deref(),
            Some("https://cdn.star.nesdis.noaa.gov/GOES19/GLM/SECTOR/ne/EXTENT3/GOES19-NE-EXTENT3-600x600.mp4")
        );
        assert_eq!(
            sector_source("ak", "cloud-type").as_deref(),
            Some("https://cdn.star.nesdis.noaa.gov/GOES18/ABI/SECTOR/ak/DayNightCloudMicroCombo/GOES18-AK-DayNightCloudMicroCombo-1000x1000.mp4")
        );
        assert_eq!(sector_source("ne", "band-10"), None);
        assert_eq!(sector_source("conus", "visible"), None);
    }

    /// Each state with a part past its picture's edge: a city there, and one that is not.
    #[test]
    fn a_city_past_its_region_s_edge_plays_the_region_that_shows_it() {
        for (city, state, longitude, sector) in [
            ("Holyoke", "CO", -102.273, "nr"),
            ("Denver", "CO", -104.657, "sr"),
            ("Quincy", "IL", -91.195, "umv"),
            ("Chicago", "IL", -87.932, "cgl"),
            ("Elkhart", "KS", -101.88, "nr"),
            ("Wichita", "KS", -97.433, "umv"),
            ("Scottsbluff", "NE", -103.596, "nr"),
            ("Omaha", "NE", -95.899, "umv"),
            ("Tri-Cities", "TN", -82.408, "cgl"),
            ("Nashville", "TN", -86.689, "smv"),
            ("El Paso", "TX", -106.376, "sr"),
            ("Dallas", "TX", -97.038, "sp"),
            ("Jonesville", "VA", -83.218, "cgl"),
            ("Richmond", "VA", -77.323, "ne"),
            ("Osceola", "WI", -92.685, "umv"),
            ("Milwaukee", "WI", -87.904, "cgl"),
        ] {
            assert_eq!(
                sector_loop(state, longitude),
                Some(format!("/satellite/{sector}")),
                "{city}, {state}"
            );
        }
        for (state, _, sector) in PAST_EDGE {
            assert!(SECTORS.iter().any(|(.., states)| states.contains(state)));
            assert!(SECTORS.iter().any(|(code, ..)| code == sector), "{sector}");
        }
    }

    #[test]
    fn a_browser_holding_the_copy_gets_304_and_an_older_copy_is_never_finished() {
        let video = Loop::new(Bytes::from_static(b"0123456789"), None).unwrap();
        let tag = video.etag.to_str().unwrap().to_owned();
        let ask = |headers: &[(axum::http::HeaderName, &str)]| {
            let mut request = HeaderMap::new();
            for (name, value) in headers {
                request.insert(name, HeaderValue::from_str(value).unwrap());
            }
            respond(request, &video)
        };

        let whole = ask(&[]);
        assert_eq!(whole.status(), StatusCode::OK);
        assert_eq!(whole.headers()[ETAG], tag.as_str());

        let held = ask(&[(IF_NONE_MATCH, format!("\"older\", {tag}").as_str())]);
        assert_eq!(held.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(held.headers()[CACHE_CONTROL], CACHE_POLICY);
        assert_eq!(
            ask(&[(IF_NONE_MATCH, "\"older\"")]).status(),
            StatusCode::OK
        );

        let rest = ask(&[(RANGE, "bytes=4-"), (IF_RANGE, tag.as_str())]);
        assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
        let older = ask(&[(RANGE, "bytes=4-"), (IF_RANGE, "\"older\"")]);
        assert_eq!(older.status(), StatusCode::OK);
        assert_eq!(older.headers()[ETAG], tag.as_str());
    }

    #[test]
    fn all_sources_covers_conus_wide_and_every_sector_view_and_accepts_mp4_suffix() {
        let sources = all_sources();
        assert_eq!(
            sources.len(),
            1 + WIDE_LOOPS.len() + SECTORS.len() * VIEWS.len()
        );
        assert_eq!(sources[0].key, "conus");
        assert_eq!(sources[0].url(NOAA_BASE_URL), SOURCE);

        let keys: std::collections::HashSet<&str> =
            sources.iter().map(|s| s.key.as_str()).collect();
        let slugs: std::collections::HashSet<&str> =
            sources.iter().map(|s| s.slug.as_str()).collect();
        assert_eq!(keys.len(), sources.len(), "every loop key must be unique");
        assert_eq!(slugs.len(), sources.len(), "every loop slug must be unique");

        assert_eq!(
            sector_source("ne", "geocolor.mp4"),
            sector_source("ne", "geocolor")
        );
        assert_eq!(
            sector_source("conus", "geocolor").as_deref(),
            Some(
                "https://cdn.star.nesdis.noaa.gov/GOES19/ABI/CONUS/GEOCOLOR/GOES19-CONUS-GEOCOLOR-625x375.mp4"
            )
        );
        assert_eq!(
            sector_source("eus", "lightning.mp4").as_deref(),
            Some(
                "https://cdn.star.nesdis.noaa.gov/GOES19/GLM/SECTOR/eus/EXTENT3/GOES19-EUS-EXTENT3-1000x1000.mp4"
            )
        );

        let options = live_loop_options();
        assert_eq!(
            options.len(),
            WIDE_LOOPS.len() + SECTORS.len() * VIEWS.len()
        );
        let defaults = options.iter().filter(|opt| opt.default_enabled).count();
        assert_eq!(defaults, WIDE_LOOPS.len() + SECTORS.len() * 2);
        for opt in &options {
            assert!(
                keys.contains(opt.key.as_str()),
                "live option {} missing from all_sources()",
                opt.key
            );
            assert!(
                sector_source(opt.sector, opt.view).is_some(),
                "live option {} has no local fallback route",
                opt.key
            );
        }
    }

    #[test]
    fn validate_mp4_accepts_iso_mp4_and_rejects_html_or_truncated_bodies() {
        let valid = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00";
        assert!(validate_mp4(Some("video/mp4"), valid).is_ok());
        assert!(validate_mp4(Some("video/mp4; charset=binary"), valid).is_ok());
        assert!(validate_mp4(None, valid).is_ok());
        assert!(validate_mp4(Some("text/html"), valid).is_err());
        assert!(validate_mp4(Some("video/mp4"), b"<html>503</html>").is_err());
        assert!(validate_mp4(Some("video/mp4"), b"short").is_err());
    }
}
