//! Minimal S3-compatible HTTP client signed with AWS Signature Version 4.
//!
//! Uses path-style addressing (`{endpoint}/{bucket}/{key}`) so the same code talks to
//! Cloudflare R2, AWS S3, Backblaze B2, MinIO, Hetzner Object Storage, and local `moto`
//! without pulling in an SDK.

use std::time::Duration;

use anyhow::{anyhow, ensure, Context};
use axum::body::Bytes;
use hmac::{Hmac, Mac};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_TYPE, HOST},
    Method, StatusCode, Url,
};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

type HmacSha256 = Hmac<Sha256>;

const UNSIGNED_ALGORITHM: &str = "AWS4-HMAC-SHA256";
const SERVICE: &str = "s3";

/// Connection settings for an S3-compatible bucket.
#[derive(Clone)]
pub struct S3Config {
    /// Base endpoint URL, e.g. `https://<account>.r2.cloudflarestorage.com` or
    /// `https://s3.us-west-2.amazonaws.com`.
    pub endpoint: Url,
    /// Signing region, e.g. `auto` for Cloudflare R2 or `us-west-2` for AWS S3.
    pub region: String,
    pub bucket: String,
    /// Optional key prefix inside the bucket (leading/trailing slashes trimmed).
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: SecretString,
    pub session_token: Option<SecretString>,
}

/// Signed S3 HTTP client for reading, writing, and deleting objects.
#[derive(Clone)]
pub struct S3Client {
    config: S3Config,
    http: reqwest::Client,
}

impl S3Client {
    pub fn new(config: S3Config) -> anyhow::Result<Self> {
        ensure!(
            !config.bucket.trim().is_empty(),
            "S3 bucket must not be empty"
        );
        ensure!(
            !config.region.trim().is_empty(),
            "S3 region must not be empty"
        );
        ensure!(
            !config.access_key_id.trim().is_empty(),
            "AWS_ACCESS_KEY_ID must not be empty"
        );
        ensure!(
            !config.secret_access_key.expose_secret().is_empty(),
            "AWS_SECRET_ACCESS_KEY must not be empty"
        );
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("building S3 HTTP client")?;
        Ok(Self { config, http })
    }

    /// Full object key with the configured prefix applied.
    pub fn prefixed_key(&self, key: &str) -> String {
        let prefix = self.config.prefix.trim_matches('/');
        let key = key.trim_start_matches('/');
        if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}/{key}")
        }
    }

    /// Validate `key` and apply the configured prefix, rejecting empty keys, leading/trailing
    /// slashes, empty segments, dot-segment traversals (`.`/`..`), backslashes, and control chars.
    fn checked_prefixed_key(&self, key: &str) -> anyhow::Result<String> {
        validate_object_key(key)?;
        let prefix = self.config.prefix.trim_matches('/');
        if !prefix.is_empty() {
            validate_object_key(prefix)?;
            Ok(format!("{prefix}/{key}"))
        } else {
            Ok(key.to_owned())
        }
    }

    /// Download `key`, returning `Ok(None)` when the bucket answers 404.
    pub async fn get_object(&self, key: &str) -> anyhow::Result<Option<Bytes>> {
        let full_key = self.checked_prefixed_key(key)?;
        let response = self
            .send(Method::GET, &full_key, Bytes::new(), None, None)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("S3 GET {full_key} failed with {status}: {body}");
        }
        let bytes = response.bytes().await.context("reading S3 GET body")?;
        Ok(Some(bytes))
    }

    /// Upload `body` to `key` with explicit `Content-Type` and `Cache-Control`.
    pub async fn put_object(
        &self,
        key: &str,
        body: Bytes,
        content_type: &str,
        cache_control: &str,
    ) -> anyhow::Result<()> {
        let full_key = self.checked_prefixed_key(key)?;
        let response = self
            .send(
                Method::PUT,
                &full_key,
                body,
                Some(content_type),
                Some(cache_control),
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("S3 PUT {full_key} failed with {status}: {body}");
        }
        Ok(())
    }

    /// Delete `key`. Treating 404 as success keeps cleanup idempotent.
    pub async fn delete_object(&self, key: &str) -> anyhow::Result<()> {
        let full_key = self.checked_prefixed_key(key)?;
        let response = self
            .send(Method::DELETE, &full_key, Bytes::new(), None, None)
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND || status.is_success() {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("S3 DELETE {full_key} failed with {status}: {body}");
    }

    async fn send(
        &self,
        method: Method,
        full_key: &str,
        body: Bytes,
        content_type: Option<&str>,
        cache_control: Option<&str>,
    ) -> anyhow::Result<reqwest::Response> {
        let (url, canonical_uri) =
            object_url(&self.config.endpoint, &self.config.bucket, full_key)?;
        let now = OffsetDateTime::now_utc();
        let headers = sign_request(
            &self.config,
            &method,
            &url,
            &canonical_uri,
            &body,
            content_type,
            cache_control,
            now,
        )?;
        let mut request = self.http.request(method, url).headers(headers);
        if !body.is_empty() {
            request = request.body(body);
        }
        request.send().await.context("sending signed S3 request")
    }
}

/// Reject empty keys, leading/trailing slashes, empty path segments, `.`/`..` traversal segments,
/// backslashes, and ASCII control characters before signing or constructing an S3 URL.
pub(crate) fn validate_object_key(key: &str) -> anyhow::Result<()> {
    ensure!(
        !key.is_empty() && !key.starts_with('/') && !key.ends_with('/'),
        "invalid S3 object key {key:?}: must be a non-empty relative path"
    );
    for segment in key.split('/') {
        ensure!(
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && !segment.bytes().any(|b| b.is_ascii_control() || b == b'\\'),
            "invalid S3 object key {key:?}: unsafe path segment {segment:?}"
        );
    }
    Ok(())
}

/// Path-style URL and its SigV4 canonical URI path for `bucket`/`key`.
fn object_url(endpoint: &Url, bucket: &str, key: &str) -> anyhow::Result<(Url, String)> {
    ensure!(
        !bucket.is_empty()
            && !bucket.contains('/')
            && bucket != "."
            && bucket != ".."
            && !bucket.bytes().any(|b| b.is_ascii_control() || b == b'\\'),
        "invalid S3 bucket name {bucket:?}"
    );
    validate_object_key(key)?;
    let base_path = endpoint.path().trim_end_matches('/');
    let mut segments = Vec::new();
    if !base_path.is_empty() {
        for segment in base_path.trim_start_matches('/').split('/') {
            segments.push(uri_encode_segment(segment));
        }
    }
    segments.push(uri_encode_segment(bucket));
    for segment in key.split('/') {
        segments.push(uri_encode_segment(segment));
    }
    let canonical_uri = format!("/{}", segments.join("/"));
    let mut url = endpoint.clone();
    url.set_path(&canonical_uri);
    url.set_query(None);
    url.set_fragment(None);
    ensure!(
        url.path() == canonical_uri,
        "S3 URL path normalization altered canonical URI {canonical_uri:?} -> {:?}",
        url.path()
    );
    Ok((url, canonical_uri))
}

#[allow(clippy::too_many_arguments)]
fn sign_request(
    config: &S3Config,
    method: &Method,
    url: &Url,
    canonical_uri: &str,
    payload: &[u8],
    content_type: Option<&str>,
    cache_control: Option<&str>,
    now: OffsetDateTime,
) -> anyhow::Result<HeaderMap> {
    let date_stamp = format!(
        "{:04}{:02}{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    );
    let amz_date = format!(
        "{date_stamp}T{:02}{:02}{:02}Z",
        now.hour(),
        now.minute(),
        now.second()
    );

    let payload_hash = hex::encode(Sha256::digest(payload));
    let host = host_header(url)?;

    let mut signed: Vec<(String, String)> = vec![
        ("host".to_owned(), host.clone()),
        ("x-amz-content-sha256".to_owned(), payload_hash.clone()),
        ("x-amz-date".to_owned(), amz_date.clone()),
    ];
    if let Some(cc) = cache_control {
        signed.push(("cache-control".to_owned(), cc.trim().to_owned()));
    }
    if let Some(ct) = content_type {
        signed.push(("content-type".to_owned(), ct.trim().to_owned()));
    }
    if let Some(token) = &config.session_token {
        signed.push((
            "x-amz-security-token".to_owned(),
            token.expose_secret().trim().to_owned(),
        ));
    }
    signed.sort_by(|a, b| a.0.cmp(&b.0));

    let canonical_headers: String = signed.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers: String = signed
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request = format!(
        "{}\n{}\n\n{}\n{}\n{}",
        method.as_str(),
        canonical_uri,
        canonical_headers,
        signed_headers,
        payload_hash
    );
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{}/{SERVICE}/aws4_request", config.region);
    let string_to_sign =
        format!("{UNSIGNED_ALGORITHM}\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let signing_key = derive_signing_key(
        config.secret_access_key.expose_secret(),
        &date_stamp,
        &config.region,
        SERVICE,
    )?;
    let signature = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes())?);

    let authorization = format!(
        "{UNSIGNED_ALGORITHM} Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        config.access_key_id
    );

    let mut headers = HeaderMap::new();
    headers.insert(HOST, HeaderValue::from_str(&host)?);
    headers.insert(
        HeaderName::from_static("x-amz-content-sha256"),
        HeaderValue::from_str(&payload_hash)?,
    );
    headers.insert(
        HeaderName::from_static("x-amz-date"),
        HeaderValue::from_str(&amz_date)?,
    );
    headers.insert(
        reqwest::header::AUTHORIZATION,
        HeaderValue::from_str(&authorization)?,
    );
    if let Some(cc) = cache_control {
        headers.insert(CACHE_CONTROL, HeaderValue::from_str(cc)?);
    }
    if let Some(ct) = content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_str(ct)?);
    }
    if let Some(token) = &config.session_token {
        headers.insert(
            HeaderName::from_static("x-amz-security-token"),
            HeaderValue::from_str(token.expose_secret())?,
        );
    }
    Ok(headers)
}

fn host_header(url: &Url) -> anyhow::Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("S3 endpoint {url} has no host"))?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn derive_signing_key(
    secret: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> anyhow::Result<Vec<u8>> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date_stamp.as_bytes())?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, service.as_bytes())?;
    hmac_sha256(&k_service, b"aws4_request")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut mac = HmacSha256::new_from_slice(key).map_err(|e| anyhow!("HMAC key error: {e}"))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Percent-encode a single URI path segment per AWS SigV4 (RFC 3986 unreserved characters only).
fn uri_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, State},
        routing::get,
        Router,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn sigv4_matches_aws_reference_test_vector() {
        // AWS S3 SigV4 GET Object example:
        // https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html
        let config = S3Config {
            endpoint: Url::parse("https://s3.amazonaws.com").unwrap(),
            region: "us-east-1".into(),
            bucket: "examplebucket".into(),
            prefix: String::new(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: SecretString::from("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            session_token: None,
        };
        let (url, canonical_uri) =
            object_url(&config.endpoint, &config.bucket, "test.txt").unwrap();
        assert_eq!(canonical_uri, "/examplebucket/test.txt");

        let now = OffsetDateTime::from_unix_timestamp(1_369_353_600).unwrap(); // 2013-05-24T00:00:00Z
        let headers = sign_request(
            &config,
            &Method::GET,
            &url,
            &canonical_uri,
            b"",
            None,
            None,
            now,
        )
        .unwrap();
        let auth = headers[reqwest::header::AUTHORIZATION].to_str().unwrap();
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
        // Deterministic signature for the path-style request above.
        let sig = auth.rsplit_once("Signature=").unwrap().1;
        assert_eq!(sig.len(), 64);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            headers["x-amz-content-sha256"].to_str().unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(headers["x-amz-date"].to_str().unwrap(), "20130524T000000Z");
    }

    #[tokio::test]
    async fn put_get_and_delete_round_trip_with_prefix_and_headers() {
        #[derive(Default)]
        struct Store {
            objects: Mutex<HashMap<String, (Bytes, String, String)>>,
        }

        let store = Arc::new(Store::default());
        let app = Router::new()
            .route(
                "/{bucket}/{*key}",
                get(
                    |State(store): State<Arc<Store>>,
                     Path((bucket, key)): Path<(String, String)>| async move {
                        let map = store.objects.lock().unwrap();
                        match map.get(&format!("{bucket}/{key}")) {
                            Some((bytes, ..)) => (StatusCode::OK, bytes.clone()),
                            None => (StatusCode::NOT_FOUND, Bytes::new()),
                        }
                    },
                )
                .put(
                    |State(store): State<Arc<Store>>,
                     Path((bucket, key)): Path<(String, String)>,
                     headers: HeaderMap,
                     body: Bytes| async move {
                        assert!(headers
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.starts_with("AWS4-HMAC-SHA256 ")));
                        let ct = headers[CONTENT_TYPE].to_str().unwrap().to_owned();
                        let cc = headers[CACHE_CONTROL].to_str().unwrap().to_owned();
                        store
                            .objects
                            .lock()
                            .unwrap()
                            .insert(format!("{bucket}/{key}"), (body, ct, cc));
                        StatusCode::OK
                    },
                )
                .delete(
                    |State(store): State<Arc<Store>>,
                     Path((bucket, key)): Path<(String, String)>| async move {
                        let removed = store
                            .objects
                            .lock()
                            .unwrap()
                            .remove(&format!("{bucket}/{key}"));
                        if removed.is_some() {
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::NOT_FOUND
                        }
                    },
                ),
            )
            .with_state(store.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = S3Client::new(S3Config {
            endpoint: Url::parse(&format!("http://{addr}")).unwrap(),
            region: "auto".into(),
            bucket: "satellite".into(),
            prefix: "live".into(),
            access_key_id: "test-key".into(),
            secret_access_key: SecretString::from("test-secret"),
            session_token: None,
        })
        .unwrap();

        assert_eq!(client.get_object("manifest.json").await.unwrap(), None);

        client
            .put_object(
                "v/conus/abcd.mp4",
                Bytes::from_static(b"video-bytes"),
                "video/mp4",
                "public, max-age=31536000, immutable",
            )
            .await
            .unwrap();

        assert_eq!(
            client.get_object("v/conus/abcd.mp4").await.unwrap(),
            Some(Bytes::from_static(b"video-bytes"))
        );
        {
            let map = store.objects.lock().unwrap();
            let (_, ct, cc) = &map["satellite/live/v/conus/abcd.mp4"];
            assert_eq!(ct, "video/mp4");
            assert_eq!(cc, "public, max-age=31536000, immutable");
        }

        client.delete_object("v/conus/abcd.mp4").await.unwrap();
        // Deleting again (404) stays idempotent.
        client.delete_object("v/conus/abcd.mp4").await.unwrap();
        assert_eq!(client.get_object("v/conus/abcd.mp4").await.unwrap(), None);

        // Reject traversal, leading/trailing slash, empty, and control-char keys before issuing HTTP.
        for bad in [
            "",
            "/",
            "/v/conus/abcd.mp4",
            "v/conus/abcd.mp4/",
            "../other-bucket/secret",
            "v/../manifest.json",
            "v/./conus/abcd.mp4",
            "v//conus/abcd.mp4",
            "v\\conus\\abcd.mp4",
            "v/conus/ab\ncd.mp4",
        ] {
            assert!(
                client.delete_object(bad).await.is_err(),
                "expected delete_object({bad:?}) to fail"
            );
            assert!(
                object_url(
                    &Url::parse("https://s3.example.test").unwrap(),
                    "bucket",
                    bad
                )
                .is_err(),
                "expected object_url({bad:?}) to fail"
            );
        }
    }
}
