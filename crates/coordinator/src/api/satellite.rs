//! NOAA's latest GOES-19 satellite loop of the country, the public pages' moving background
//! (`layouts/base`), and its loops of each region in several views, which a city's picks open
//! (`entry_form`). The server fetches each at most every [`REFRESH_AFTER`] and serves its own
//! copy, so visitors share one download and never contact NOAA.

use std::{ops::Range, sync::Arc, time::Duration};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, IF_RANGE, RANGE},
        HeaderMap, HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use crate::{startup::AppState, templates::assets::serve_bytes};

pub const SATELLITE_PATH: &str = "/satellite.mp4";
pub const SECTOR_LOOP_PATH: &str = "/satellite/{sector}/{view}";
pub const NOAA_BASE_URL: &str = "https://cdn.star.nesdis.noaa.gov";
pub const USER_AGENT: &str = concat!(
    "coordinator/",
    env!("CARGO_PKG_VERSION"),
    " (https://5day4cast.com/; 5day4cast@protonmail.com)"
);

/// Band 7, shortwave infrared, which shows clouds by day and night. About four hours of frames;
/// NOAA renews the file about hourly.
const SOURCE_PATH: &str = "/GOES19/ABI/CONUS/07/GOES19-CONUS-07-625x375.mp4";
const SOURCE: &str =
    "https://cdn.star.nesdis.noaa.gov/GOES19/ABI/CONUS/07/GOES19-CONUS-07-625x375.mp4";
/// Each view of a region a city's picks offer, in their order: its name in our address, and
/// NOAA's instrument and product. Lightning comes from the GLM camera, the rest from the ABI.
pub const VIEWS: &[(&str, &str, &str)] = &[
    ("geocolor", "ABI", "GEOCOLOR"),
    ("lightning", "GLM", "EXTENT3"),
    ("visible", "ABI", "02"),
    ("clean-ir", "ABI", "13"),
    ("air-mass", "ABI", "AirMass"),
    ("infrared", "ABI", "07"),
    ("vapor", "ABI", "08"),
    ("cloud-type", "ABI", "DayNightCloudMicroCombo"),
];
/// Each region NOAA loops, about four hours like [`SOURCE`]: the satellite over it, the size of
/// its picture, and the states it covers. A state two regions share goes to the one that shows
/// the most of it.
const SECTORS: &[(&str, &str, &str, &[&str])] = &[
    (
        "ne",
        "GOES19",
        "600x600",
        &[
            "CT", "DC", "DE", "MA", "MD", "ME", "NH", "NJ", "NY", "PA", "RI", "VA", "VT",
        ],
    ),
    ("se", "GOES19", "600x600", &["FL", "GA", "NC", "SC"]),
    (
        "cgl",
        "GOES19",
        "600x600",
        &["IL", "IN", "KY", "MI", "OH", "WI", "WV"],
    ),
    (
        "umv",
        "GOES19",
        "600x600",
        &["IA", "KS", "MN", "MO", "ND", "NE", "SD"],
    ),
    ("smv", "GOES19", "600x600", &["AL", "AR", "LA", "MS", "TN"]),
    ("sp", "GOES19", "600x600", &["OK", "TX"]),
    ("nr", "GOES19", "600x600", &["MT", "WY"]),
    ("sr", "GOES19", "600x600", &["AZ", "CO", "NM", "UT"]),
    ("pnw", "GOES18", "600x600", &["ID", "OR", "WA"]),
    ("psw", "GOES18", "600x600", &["CA", "NV"]),
    ("ak", "GOES18", "1000x1000", &["AK"]),
    ("hi", "GOES18", "600x600", &["HI"]),
];
/// The parts of a state past the edge of its region's picture, or close to it, by longitude, and
/// the region that shows them well inside.
const PAST_EDGE: &[(&str, Range<f64>, &str)] = &[
    ("CO", -102.8..0.0, "nr"),
    ("IL", -180.0..-90.6, "umv"),
    ("KS", -180.0..-100.5, "nr"),
    ("NE", -180.0..-102.5, "nr"),
    ("TN", -83.5..0.0, "cgl"),
    ("TX", -180.0..-104.0, "sr"),
    ("VA", -180.0..-81.5, "cgl"),
    ("WI", -180.0..-92.0, "umv"),
];
const REFRESH_AFTER: Duration = Duration::from_secs(30 * 60);
/// Browsers keep their copy as long as the server keeps its own, then ask whether it changed.
const CACHE_POLICY: &str = "public, max-age=1800";
/// How long a request waits for a due download before it takes the older copy, so the first
/// visitor after a quiet night never gets the night's loop.
const WAIT: Duration = Duration::from_secs(20);
/// NOAA's loops are about 1 to 4 MB.
pub const MAX_BYTES: usize = 20_000_000;
const MIN_MP4_BYTES: usize = 12;

/// One NOAA loop mirrored by `sync-satellite` and served on demand as fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopSource {
    /// Manifest key: `"conus"` or `"{sector}/{view}"`.
    pub key: String,
    /// Object path slug under `v/`: `"conus"` or `"{sector}-{view}"`.
    pub slug: String,
    /// Path on `cdn.star.nesdis.noaa.gov` starting with `/`.
    pub noaa_path: String,
}

impl LoopSource {
    pub fn url(&self, base: &str) -> String {
        format!("{}{}", base.trim_end_matches('/'), self.noaa_path)
    }
}

/// Every NOAA GOES loop the site uses: the public background plus each sector and view.
pub fn all_sources() -> Vec<LoopSource> {
    let mut sources = Vec::with_capacity(1 + SECTORS.len() * VIEWS.len());
    sources.push(LoopSource {
        key: "conus".to_owned(),
        slug: "conus".to_owned(),
        noaa_path: SOURCE_PATH.to_owned(),
    });
    for &(sector, satellite, size, _) in SECTORS {
        let region = sector.to_uppercase();
        for &(view, instrument, product) in VIEWS {
            sources.push(LoopSource {
                key: format!("{sector}/{view}"),
                slug: format!("{sector}-{view}"),
                noaa_path: format!(
                    "/{satellite}/{instrument}/SECTOR/{sector}/{product}/\
                     {satellite}-{region}-{product}-{size}.mp4"
                ),
            });
        }
    }
    sources
}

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

    #[cfg(test)]
    pub(crate) fn from_test_bytes(video: Bytes) -> anyhow::Result<Self> {
        Self::new(video, None)
    }
}

/// The NOAA sector code covering a station at `longitude` in `state`, if any.
pub fn sector_for(state: &str, longitude: f64) -> Option<&'static str> {
    let past_edge = PAST_EDGE
        .iter()
        .find(|(of, longitudes, _)| *of == state && longitudes.contains(&longitude))
        .map(|(.., sector)| *sector);
    past_edge.or_else(|| {
        SECTORS
            .iter()
            .find(|(.., states)| states.contains(&state))
            .map(|(sector, ..)| *sector)
    })
}

/// Where the page plays the region around a station at `longitude` in `state`, if NOAA loops
/// it: each of [`VIEWS`] is at this address followed by `/` and the view's name.
pub fn sector_loop(state: &str, longitude: f64) -> Option<String> {
    let sector = sector_for(state, longitude)?;
    Some(format!("/satellite/{sector}"))
}

/// NOAA's loop of `view` over `sector`, when both are ours.
fn sector_source(sector: &str, view: &str) -> Option<String> {
    let view = view.strip_suffix(".mp4").unwrap_or(view);
    let (_, satellite, size, _) = SECTORS.iter().find(|(code, ..)| *code == sector)?;
    let (_, instrument, product) = VIEWS.iter().find(|(name, ..)| *name == view)?;
    let region = sector.to_uppercase();
    Some(format!(
        "{NOAA_BASE_URL}/{satellite}/{instrument}/SECTOR/{sector}/{product}/\
         {satellite}-{region}-{product}-{size}.mp4"
    ))
}

/// The cached loop, or 503 until a first download succeeds.
pub async fn serve_satellite(State(state): State<Arc<AppState>>, request: HeaderMap) -> Response {
    serve_cached(&state, SOURCE.to_owned(), request).await
}

/// A view of a region, fetched on its first request, or 404 for one not in [`SECTORS`] and
/// [`VIEWS`].
pub async fn serve_sector_loop(
    State(state): State<Arc<AppState>>,
    Path((sector, view)): Path<(String, String)>,
    request: HeaderMap,
) -> Response {
    match sector_source(&sector, &view) {
        Some(source) => serve_cached(&state, source, request).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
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
    fn all_sources_covers_conus_and_every_sector_view_and_accepts_mp4_suffix() {
        let sources = all_sources();
        assert_eq!(sources.len(), 1 + SECTORS.len() * VIEWS.len());
        assert_eq!(sources[0].key, "conus");
        assert_eq!(sources[0].url(NOAA_BASE_URL), SOURCE);
        assert_eq!(
            sector_source("ne", "geocolor.mp4"),
            sector_source("ne", "geocolor")
        );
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
