//! `coordinator sync-satellite`: mirrors NOAA GOES loops into an S3-compatible bucket
//! (Cloudflare R2, AWS S3, Backblaze B2, MinIO, …) as immutable versioned MP4s with a
//! `manifest.json` index.
//!
//! Stateless by design: each run reads `manifest.json` from the bucket, sends `If-None-Match`
//! with each loop's last NOAA ETag so unchanged loops cost a tiny 304, uploads only changed
//! videos under `v/<slug>/<hash>.mp4` with `immutable` caching, atomically publishes the new
//! `manifest.json`, and deletes superseded objects after `--retain-hours`.

use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, ensure, Context};
use axum::body::Bytes;
use clap::Args;
use futures::{stream, StreamExt};
use log::{info, warn};
use reqwest::{
    header::{CONTENT_TYPE, ETAG, IF_NONE_MATCH},
    StatusCode, Url,
};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    api::satellite::{all_sources, validate_mp4, LoopSource, MAX_BYTES, NOAA_BASE_URL, USER_AGENT},
    infra::{
        s3_sigv4::{S3Client, S3Config},
        satellite_manifest::{ManifestEntry, RetiredObject, SatelliteManifestData, MANIFEST_KEY},
    },
};

const IMMUTABLE_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
const MANIFEST_CACHE_CONTROL: &str = "public, max-age=60";

#[derive(Debug, Args)]
pub struct SyncSatelliteArgs {
    /// S3-compatible endpoint URL (e.g. https://<account>.r2.cloudflarestorage.com).
    #[arg(long, env = "SATELLITE_S3_ENDPOINT")]
    pub endpoint: String,

    /// Bucket name holding the mirrored satellite videos and manifest.json.
    #[arg(long, env = "SATELLITE_S3_BUCKET")]
    pub bucket: String,

    /// SigV4 signing region ("auto" for Cloudflare R2, or e.g. "us-west-2" for AWS S3).
    #[arg(long, env = "SATELLITE_S3_REGION", default_value = "auto")]
    pub region: String,

    /// Optional object key prefix inside the bucket.
    #[arg(long, env = "SATELLITE_S3_PREFIX", default_value = "")]
    pub prefix: String,

    /// Maximum concurrent NOAA downloads / S3 uploads (clamped to 1..=8).
    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,

    /// Hours to keep superseded MP4 objects before deleting them, so in-flight browsers
    /// and edge caches never hit 404.
    #[arg(long, default_value_t = 24)]
    pub retain_hours: u64,

    /// Optional Prometheus textfile path for node_exporter metrics.
    #[arg(long, env = "SATELLITE_METRICS_FILE")]
    pub metrics_file: Option<PathBuf>,

    /// Upstream NOAA base URL (override for tests or mirrors).
    #[arg(long, default_value = NOAA_BASE_URL, hide = true)]
    pub noaa_base: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub total: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub pruned: usize,
    pub manifest_written: bool,
}

enum LoopOutcome {
    Unchanged,
    SameContent {
        key: String,
        noaa_etag: Option<String>,
        etag_changed: bool,
    },
    Uploaded {
        key: String,
        path: String,
        noaa_etag: Option<String>,
        replaced: Option<String>,
    },
    Failed {
        key: String,
        error: String,
    },
}

pub async fn run(args: SyncSatelliteArgs) -> anyhow::Result<()> {
    let access_key_id = env::var("AWS_ACCESS_KEY_ID")
        .context("AWS_ACCESS_KEY_ID must be set to upload satellite loops")?;
    let secret_access_key = SecretString::from(
        env::var("AWS_SECRET_ACCESS_KEY")
            .context("AWS_SECRET_ACCESS_KEY must be set to upload satellite loops")?,
    );
    let session_token = env::var("AWS_SESSION_TOKEN")
        .ok()
        .filter(|v| !v.is_empty())
        .map(SecretString::from);

    let endpoint = Url::parse(&args.endpoint)
        .with_context(|| format!("invalid --endpoint URL {:?}", args.endpoint))?;
    let s3 = S3Client::new(S3Config {
        endpoint,
        region: args.region,
        bucket: args.bucket,
        prefix: args.prefix,
        access_key_id,
        secret_access_key,
        session_token,
    })?;
    let noaa_http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(USER_AGENT)
        .build()
        .context("building NOAA HTTP client")?;

    let sources = all_sources();
    let concurrency = args.concurrency.clamp(1, 8);
    let retain = Duration::from_secs(args.retain_hours.saturating_mul(3600));
    let now = OffsetDateTime::now_utc();

    let report = sync_sources(
        &s3,
        &noaa_http,
        &args.noaa_base,
        &sources,
        concurrency,
        retain,
        now,
    )
    .await?;

    if let Some(metrics_file) = &args.metrics_file {
        write_metrics(metrics_file, &report, now)?;
    }

    info!(
        "satellite sync done: total={} updated={} unchanged={} failed={} pruned={} manifest_written={}",
        report.total,
        report.updated,
        report.unchanged,
        report.failed,
        report.pruned,
        report.manifest_written
    );
    Ok(())
}

/// Strict allowlist for versioned satellite loop object paths: `v/<slug>/<hex>.mp4`.
/// Rejects leading slashes, traversal segments, `manifest.json`, and arbitrary prefixes/keys.
pub fn is_valid_versioned_loop_path(path: &str) -> bool {
    let mut parts = path.split('/');
    let (Some("v"), Some(slug), Some(file), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if slug.is_empty()
        || slug.len() > 64
        || slug.starts_with('-')
        || slug.ends_with('-')
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return false;
    }
    let Some(hex_stem) = file.strip_suffix(".mp4") else {
        return false;
    };
    (16..=64).contains(&hex_stem.len())
        && hex_stem
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub async fn sync_sources(
    s3: &S3Client,
    noaa_http: &reqwest::Client,
    noaa_base: &str,
    sources: &[LoopSource],
    concurrency: usize,
    retain: Duration,
    now: OffsetDateTime,
) -> anyhow::Result<SyncReport> {
    let existing_bytes = s3
        .get_object(MANIFEST_KEY)
        .await
        .context("loading existing manifest.json from bucket")?;
    let manifest_existed = existing_bytes.is_some();
    let mut manifest = match existing_bytes {
        Some(bytes) => match serde_json::from_slice::<SatelliteManifestData>(&bytes) {
            Ok(data) => data,
            Err(err) => {
                warn!("existing manifest.json failed to parse ({err}); starting fresh");
                SatelliteManifestData::default()
            }
        },
        None => SatelliteManifestData::default(),
    };
    let mut manifest_sanitized = false;
    manifest.loops.retain(|key, entry| {
        if is_valid_versioned_loop_path(&entry.path) {
            true
        } else {
            warn!(
                "dropping invalid loop path {:?} for key {:?} from manifest.json",
                entry.path, key
            );
            manifest_sanitized = true;
            false
        }
    });
    manifest.retired.retain(|item| {
        if is_valid_versioned_loop_path(&item.path) {
            true
        } else {
            warn!(
                "dropping invalid retired path {:?} from manifest.json without deleting",
                item.path
            );
            manifest_sanitized = true;
            false
        }
    });

    let now_rfc3339 = now.format(&Rfc3339)?;

    let jobs: Vec<(LoopSource, Option<ManifestEntry>)> = sources
        .iter()
        .cloned()
        .map(|source| {
            let prev = manifest.loops.get(&source.key).cloned();
            (source, prev)
        })
        .collect();

    let outcomes: Vec<LoopOutcome> = stream::iter(jobs)
        .map(|(source, prev)| sync_one(s3, noaa_http, noaa_base, source, prev))
        .buffer_unordered(concurrency.max(1))
        .collect()
        .await;

    let mut report = SyncReport {
        total: sources.len(),
        ..SyncReport::default()
    };
    let mut etag_changed = false;

    for outcome in outcomes {
        match outcome {
            LoopOutcome::Unchanged => {
                report.unchanged += 1;
            }
            LoopOutcome::SameContent {
                key,
                noaa_etag,
                etag_changed: changed,
            } => {
                report.unchanged += 1;
                if changed {
                    etag_changed = true;
                    if let Some(entry) = manifest.loops.get_mut(&key) {
                        entry.noaa_etag = noaa_etag;
                    }
                }
            }
            LoopOutcome::Uploaded {
                key,
                path,
                noaa_etag,
                replaced,
            } => {
                report.updated += 1;
                if let Some(old_path) = replaced {
                    if old_path != path
                        && is_valid_versioned_loop_path(&old_path)
                        && !manifest.retired.iter().any(|item| item.path == old_path)
                    {
                        manifest.retired.push(RetiredObject {
                            path: old_path,
                            retired_at: now_rfc3339.clone(),
                        });
                    }
                }
                manifest.loops.insert(
                    key,
                    ManifestEntry {
                        path,
                        noaa_etag,
                        updated_at: Some(now_rfc3339.clone()),
                    },
                );
            }
            LoopOutcome::Failed { key, error } => {
                report.failed += 1;
                warn!("satellite sync failed for {key}: {error}");
            }
        }
    }

    ensure!(
        !manifest.loops.is_empty(),
        "satellite sync produced no usable loops ({} failed)",
        report.failed
    );
    ensure!(
        report.total == 0 || report.failed < report.total,
        "all {} NOAA satellite fetches failed",
        report.total
    );

    // Prune retired objects past their retention window that are no longer referenced.
    // Runs only after fetch-success guards pass, restricts deletions to validated
    // `v/<slug>/<hex>.mp4` paths, and fails closed on unparseable `retired_at` timestamps.
    let live_paths: HashSet<String> = manifest
        .loops
        .values()
        .map(|entry| entry.path.clone())
        .collect();
    let mut remaining_retired = Vec::with_capacity(manifest.retired.len());
    for item in manifest.retired.drain(..) {
        if !is_valid_versioned_loop_path(&item.path) {
            warn!(
                "refusing to delete invalid retired satellite path {:?}",
                item.path
            );
            manifest_sanitized = true;
            continue;
        }
        if live_paths.contains(&item.path) {
            continue;
        }
        let expired = match OffsetDateTime::parse(&item.retired_at, &Rfc3339) {
            Ok(retired_at) => {
                let age = now - retired_at;
                age >= time::Duration::try_from(retain).unwrap_or(time::Duration::MAX)
            }
            Err(err) => {
                warn!(
                    "skipping deletion of retired satellite object {:?}: unparseable retired_at {:?} ({err})",
                    item.path, item.retired_at
                );
                false
            }
        };
        if expired {
            match s3.delete_object(&item.path).await {
                Ok(()) => report.pruned += 1,
                Err(err) => {
                    warn!(
                        "failed to prune retired satellite object {}: {err:#}",
                        item.path
                    );
                    remaining_retired.push(item);
                }
            }
        } else {
            remaining_retired.push(item);
        }
    }
    manifest.retired = remaining_retired;

    let needs_manifest = !manifest_existed
        || manifest_sanitized
        || report.updated > 0
        || etag_changed
        || report.pruned > 0;
    if needs_manifest {
        manifest.updated_at = Some(now_rfc3339);
        let payload = serde_json::to_vec(&manifest).context("serializing manifest.json")?;
        s3.put_object(
            MANIFEST_KEY,
            Bytes::from(payload),
            "application/json",
            MANIFEST_CACHE_CONTROL,
        )
        .await
        .context("uploading manifest.json")?;
        report.manifest_written = true;
    }

    Ok(report)
}

async fn sync_one(
    s3: &S3Client,
    noaa_http: &reqwest::Client,
    noaa_base: &str,
    source: LoopSource,
    previous: Option<ManifestEntry>,
) -> LoopOutcome {
    match sync_one_inner(s3, noaa_http, noaa_base, &source, previous).await {
        Ok(outcome) => outcome,
        Err(err) => LoopOutcome::Failed {
            key: source.key,
            error: format!("{err:#}"),
        },
    }
}

async fn sync_one_inner(
    s3: &S3Client,
    noaa_http: &reqwest::Client,
    noaa_base: &str,
    source: &LoopSource,
    previous: Option<ManifestEntry>,
) -> anyhow::Result<LoopOutcome> {
    let url = source.url(noaa_base);
    let mut request = noaa_http.get(&url);
    if let Some(etag) = previous.as_ref().and_then(|p| p.noaa_etag.as_deref()) {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let mut response = request
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?;
    if response.status() == StatusCode::NOT_MODIFIED {
        return Ok(LoopOutcome::Unchanged);
    }
    response
        .error_for_status_ref()
        .with_context(|| format!("NOAA returned {} for {url}", response.status()))?;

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

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        ensure!(
            body.len() <= MAX_BYTES,
            "{url} exceeded {MAX_BYTES} byte limit"
        );
    }
    validate_mp4(content_type.as_deref(), &body)?;

    let digest = Sha256::digest(&body);
    let hash = hex::encode(&digest[..8]);
    let path = format!("v/{}/{hash}.mp4", source.slug);

    if let Some(prev) = &previous {
        if prev.path == path {
            let etag_changed = prev.noaa_etag != noaa_etag;
            return Ok(LoopOutcome::SameContent {
                key: source.key.clone(),
                noaa_etag,
                etag_changed,
            });
        }
    }

    s3.put_object(
        &path,
        Bytes::from(body),
        "video/mp4",
        IMMUTABLE_CACHE_CONTROL,
    )
    .await
    .with_context(|| format!("uploading {path}"))?;

    Ok(LoopOutcome::Uploaded {
        key: source.key.clone(),
        path,
        noaa_etag,
        replaced: previous.map(|p| p.path),
    })
}

fn write_metrics(path: &Path, report: &SyncReport, now: OffsetDateTime) -> anyhow::Result<()> {
    let tmp = path.with_extension("prom.tmp");
    let content = format!(
        "# HELP coordinator_satellite_sync_timestamp_seconds Unix time of the last successful satellite video sync.\n\
         # TYPE coordinator_satellite_sync_timestamp_seconds gauge\n\
         coordinator_satellite_sync_timestamp_seconds {}\n\
         # HELP coordinator_satellite_sync_loops_total Total NOAA satellite loops configured.\n\
         # TYPE coordinator_satellite_sync_loops_total gauge\n\
         coordinator_satellite_sync_loops_total {}\n\
         # HELP coordinator_satellite_sync_updated Loops uploaded on the last run.\n\
         # TYPE coordinator_satellite_sync_updated gauge\n\
         coordinator_satellite_sync_updated {}\n\
         # HELP coordinator_satellite_sync_unchanged Loops unchanged on the last run.\n\
         # TYPE coordinator_satellite_sync_unchanged gauge\n\
         coordinator_satellite_sync_unchanged {}\n\
         # HELP coordinator_satellite_sync_failed Loops that failed on the last run.\n\
         # TYPE coordinator_satellite_sync_failed gauge\n\
         coordinator_satellite_sync_failed {}\n\
         # HELP coordinator_satellite_sync_pruned Retired objects deleted on the last run.\n\
         # TYPE coordinator_satellite_sync_pruned gauge\n\
         coordinator_satellite_sync_pruned {}\n",
        now.unix_timestamp(),
        report.total,
        report.updated,
        report.unchanged,
        report.failed,
        report.pruned,
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating metrics directory {}", parent.display()))?;
    }
    fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .map_err(|e| anyhow!("renaming {} to {}: {e}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path as AxumPath, State},
        http::HeaderMap,
        response::IntoResponse,
        routing::get,
        Router,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn fake_mp4(tag: &[u8]) -> Bytes {
        let mut buf = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00".to_vec();
        buf.extend_from_slice(tag);
        Bytes::from(buf)
    }

    #[tokio::test]
    async fn sync_uploads_versioned_mp4s_skips_304_rejects_html_and_prunes_retired() {
        type MockNoaaFile = (StatusCode, &'static str, &'static str, Bytes);
        #[derive(Default)]
        struct NoaaState {
            files: Mutex<HashMap<String, MockNoaaFile>>,
            requests: Mutex<usize>,
        }
        #[derive(Default)]
        struct BucketState {
            objects: Mutex<HashMap<String, (Bytes, String, String)>>,
        }

        let noaa = Arc::new(NoaaState::default());
        {
            let mut files = noaa.files.lock().unwrap();
            files.insert(
                "conus.mp4".into(),
                (StatusCode::OK, "video/mp4", "\"v1\"", fake_mp4(b"conus-v1")),
            );
            files.insert(
                "ne.mp4".into(),
                (StatusCode::OK, "video/mp4", "\"n1\"", fake_mp4(b"ne-v1")),
            );
            files.insert(
                "bad.mp4".into(),
                (
                    StatusCode::OK,
                    "text/html",
                    "\"b1\"",
                    Bytes::from_static(b"<html>503 outage</html>"),
                ),
            );
        }

        let noaa_app = Router::new()
            .route(
                "/{name}",
                get(
                    |State(state): State<Arc<NoaaState>>,
                     AxumPath(name): AxumPath<String>,
                     headers: HeaderMap| async move {
                        *state.requests.lock().unwrap() += 1;
                        let entry = state.files.lock().unwrap().get(&name).cloned();
                        let Some((status, ct, etag, body)) = entry else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        if headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(etag) {
                            return (StatusCode::NOT_MODIFIED, [(ETAG, etag)]).into_response();
                        }
                        (status, [(CONTENT_TYPE, ct), (ETAG, etag)], body).into_response()
                    },
                ),
            )
            .with_state(noaa.clone());
        let noaa_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let noaa_addr = noaa_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(noaa_listener, noaa_app).await.unwrap() });

        let bucket = Arc::new(BucketState::default());
        let s3_app = Router::new()
            .route(
                "/{bucket}/{*key}",
                get(
                    |State(store): State<Arc<BucketState>>,
                     AxumPath((bucket, key)): AxumPath<(String, String)>| async move {
                        match store
                            .objects
                            .lock()
                            .unwrap()
                            .get(&format!("{bucket}/{key}"))
                        {
                            Some((bytes, ..)) => (StatusCode::OK, bytes.clone()),
                            None => (StatusCode::NOT_FOUND, Bytes::new()),
                        }
                    },
                )
                .put(
                    |State(store): State<Arc<BucketState>>,
                     AxumPath((bucket, key)): AxumPath<(String, String)>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        let ct = headers[CONTENT_TYPE].to_str().unwrap().to_owned();
                        let cc = headers[reqwest::header::CACHE_CONTROL]
                            .to_str()
                            .unwrap()
                            .to_owned();
                        store
                            .objects
                            .lock()
                            .unwrap()
                            .insert(format!("{bucket}/{key}"), (body, ct, cc));
                        StatusCode::OK
                    },
                )
                .delete(
                    |State(store): State<Arc<BucketState>>,
                     AxumPath((bucket, key)): AxumPath<(String, String)>| async move {
                        store
                            .objects
                            .lock()
                            .unwrap()
                            .remove(&format!("{bucket}/{key}"));
                        StatusCode::NO_CONTENT
                    },
                ),
            )
            .with_state(bucket.clone());
        let s3_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s3_addr = s3_listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(s3_listener, s3_app).await.unwrap() });

        let s3 = S3Client::new(S3Config {
            endpoint: Url::parse(&format!("http://{s3_addr}")).unwrap(),
            region: "auto".into(),
            bucket: "sat".into(),
            prefix: String::new(),
            access_key_id: "key".into(),
            secret_access_key: SecretString::from("secret"),
            session_token: None,
        })
        .unwrap();
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .unwrap();
        let sources = vec![
            LoopSource {
                key: "conus".into(),
                slug: "conus".into(),
                noaa_path: "/conus.mp4".into(),
            },
            LoopSource {
                key: "ne/geocolor".into(),
                slug: "ne-geocolor".into(),
                noaa_path: "/ne.mp4".into(),
            },
            LoopSource {
                key: "ne/visible".into(),
                slug: "ne-visible".into(),
                noaa_path: "/bad.mp4".into(),
            },
        ];

        let t0 = OffsetDateTime::from_unix_timestamp(1_765_000_000).unwrap();
        let r1 = sync_sources(
            &s3,
            &http,
            &format!("http://{noaa_addr}"),
            &sources,
            2,
            Duration::from_secs(3600),
            t0,
        )
        .await
        .unwrap();
        assert_eq!(r1.updated, 2);
        assert_eq!(r1.failed, 1);
        assert!(r1.manifest_written);

        let manifest1: SatelliteManifestData =
            serde_json::from_slice(&s3.get_object(MANIFEST_KEY).await.unwrap().unwrap()).unwrap();
        assert!(manifest1.loops.contains_key("conus"));
        assert!(manifest1.loops.contains_key("ne/geocolor"));
        assert!(!manifest1.loops.contains_key("ne/visible"));
        let conus_v1_path = manifest1.loops["conus"].path.clone();

        // Second run with nothing changed: 304 skips downloads and does not rewrite manifest.
        let r2 = sync_sources(
            &s3,
            &http,
            &format!("http://{noaa_addr}"),
            &sources,
            2,
            Duration::from_secs(3600),
            t0 + time::Duration::minutes(20),
        )
        .await
        .unwrap();
        assert_eq!(r2.updated, 0);
        assert_eq!(r2.unchanged, 2);
        assert_eq!(r2.failed, 1);
        assert!(!r2.manifest_written);

        // Update conus.mp4 on NOAA: old version is retired (not deleted yet within retention window).
        noaa.files.lock().unwrap().insert(
            "conus.mp4".into(),
            (StatusCode::OK, "video/mp4", "\"v2\"", fake_mp4(b"conus-v2")),
        );
        let t1 = t0 + time::Duration::minutes(40);
        let r3 = sync_sources(
            &s3,
            &http,
            &format!("http://{noaa_addr}"),
            &sources,
            2,
            Duration::from_secs(3600),
            t1,
        )
        .await
        .unwrap();
        assert_eq!(r3.updated, 1);
        assert_eq!(r3.unchanged, 1);
        assert_eq!(r3.pruned, 0);
        assert!(r3.manifest_written);
        assert!(s3.get_object(&conus_v1_path).await.unwrap().is_some());

        // Past retention window: retired conus v1 is deleted from bucket.
        let t2 = t1 + time::Duration::hours(2);
        let r4 = sync_sources(
            &s3,
            &http,
            &format!("http://{noaa_addr}"),
            &sources,
            2,
            Duration::from_secs(3600),
            t2,
        )
        .await
        .unwrap();
        assert_eq!(r4.updated, 0);
        assert_eq!(r4.pruned, 1);
        assert!(r4.manifest_written);
        assert_eq!(s3.get_object(&conus_v1_path).await.unwrap(), None);
    }

    #[test]
    fn versioned_loop_path_rejects_traversal_and_non_loop_keys() {
        assert!(is_valid_versioned_loop_path("v/conus/2f74b3b9325c29d5.mp4"));
        assert!(is_valid_versioned_loop_path(
            "v/ne-geocolor/0123456789abcdef0123456789abcdef.mp4"
        ));
        for bad in [
            "",
            "manifest.json",
            "/v/conus/2f74b3b9325c29d5.mp4",
            "v/conus/../2f74b3b9325c29d5.mp4",
            "../other/secret",
            "v/conus/short.mp4",
            "v/CONUS/2f74b3b9325c29d5.mp4",
            "v/conus/2f74b3b9325c29d5.json",
            "v/conus/2f74b3b9325c29d5.mp4/extra",
        ] {
            assert!(!is_valid_versioned_loop_path(bad), "should reject {bad:?}");
        }
    }
}
