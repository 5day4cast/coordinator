//! Operator write protection: explicit API bearer token or authenticated same-origin browser session.
//!
//! When `server.operator_token_file` is configured, unauthenticated `GET` responses never emit a
//! write-authorizing CSRF cookie; browser operators authenticate once at `POST /login` to obtain
//! an `HttpOnly` signed session cookie (`synth_session`) paired with a session-bound `synth_csrf`
//! cookie. When `server.allowed_origins` is empty, only exact loopback origins on `server.port`
//! are accepted (arbitrary `Host` headers are rejected to block DNS rebinding).
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    extract::{Form, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use maud::{html, DOCTYPE};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::config::ServerConfig;

const COOKIE: &str = "synth_csrf";
const SESSION_COOKIE: &str = "synth_session";
const CSRF_HEADER: &str = "x-synth-csrf";
const SESSION_TTL_SECS: i64 = 12 * 3600;

#[derive(Clone)]
pub(super) struct OperatorAccess {
    /// Static CSRF nonce used ONLY when `token_digest` is `None` (unauthenticated local dev).
    dev_nonce: Arc<str>,
    /// Per-process 32-byte key for MACing browser sessions and deriving session-bound CSRF tokens.
    signing_key: [u8; 32],
    origins: Arc<[String]>,
    port: u16,
    token_digest: Option<[u8; 32]>,
}

impl OperatorAccess {
    pub fn new(config: &ServerConfig) -> Result<Self> {
        for origin in &config.allowed_origins {
            let url = reqwest::Url::parse(origin).context("parse server.allowed_origins")?;
            anyhow::ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.origin().ascii_serialization() == *origin,
                "server.allowed_origins must contain exact HTTP origins without paths"
            );
        }
        let token_digest = config
            .operator_token_file
            .as_ref()
            .map(|path| {
                let secret = zeroize::Zeroizing::new(
                    std::fs::read_to_string(path).context("read server.operator_token_file")?,
                );
                anyhow::ensure!(
                    secret.trim().len() >= 32,
                    "operator token must have at least 32 characters"
                );
                Ok::<_, anyhow::Error>(Sha256::digest(secret.trim().as_bytes()).into())
            })
            .transpose()?;
        let mut nonce_bytes = [0u8; 32];
        let mut signing_key = [0u8; 32];
        rand::rng().fill_bytes(&mut nonce_bytes);
        rand::rng().fill_bytes(&mut signing_key);
        Ok(Self {
            dev_nonce: hex::encode(nonce_bytes).into(),
            signing_key,
            origins: config.allowed_origins.clone().into(),
            port: config.port,
            token_digest,
        })
    }

    fn accepts_bearer(&self, token: &str) -> bool {
        let Some(expected) = self.token_digest else {
            return false;
        };
        let actual: [u8; 32] = Sha256::digest(token.trim().as_bytes()).into();
        ct_eq(&actual, &expected)
    }

    fn issue_session(&self, now: i64) -> String {
        let mut id = [0u8; 16];
        rand::rng().fill_bytes(&mut id);
        let payload = format!("{}.{}", hex::encode(id), now + SESSION_TTL_SECS);
        let mac = self.mac(b"session", payload.as_bytes());
        format!("{payload}.{}", hex::encode(mac))
    }

    fn accepts_session(&self, session: &str, now: i64) -> bool {
        let mut parts = session.split('.');
        let (Some(id), Some(exp_str), Some(mac_hex), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(exp) = exp_str.parse::<i64>() else {
            return false;
        };
        if exp <= now {
            return false;
        }
        let Ok(provided) = hex::decode(mac_hex) else {
            return false;
        };
        let payload = format!("{id}.{exp_str}");
        let expected = self.mac(b"session", payload.as_bytes());
        ct_eq(&provided, &expected)
    }

    fn csrf_for_session(&self, session: &str) -> String {
        hex::encode(self.mac(b"csrf", session.as_bytes()))
    }

    fn mac(&self, purpose: &[u8], data: &[u8]) -> [u8; 32] {
        // RFC 2104 HMAC-SHA256 keyed with `self.signing_key`.
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for (i, &k) in self.signing_key.iter().enumerate() {
            ipad[i] ^= k;
            opad[i] ^= k;
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(purpose);
        inner.update(b":");
        inner.update(data);
        let inner_digest = inner.finalize();

        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_digest);
        outer.finalize().into()
    }

    fn valid_session<'a>(&self, headers: &'a HeaderMap, now: i64) -> Option<&'a str> {
        cookie_value(headers, SESSION_COOKIE).filter(|session| self.accepts_session(session, now))
    }

    fn authorized(&self, headers: &HeaderMap, now: i64) -> bool {
        // A browser never bypasses origin validation by attaching an API credential.
        if headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site") {
            if !self.browser_origin(headers) {
                return false;
            }
            let Some(csrf) = single_header(headers, CSRF_HEADER) else {
                return false;
            };
            if self.token_digest.is_some() {
                // When an operator token is configured, browser writes MUST carry an
                // authenticated HttpOnly session cookie AND its session-bound CSRF token.
                let Some(session) = self.valid_session(headers, now) else {
                    return false;
                };
                let expected = self.csrf_for_session(session);
                return ct_eq(csrf.as_bytes(), expected.as_bytes());
            }
            return ct_eq(csrf.as_bytes(), self.dev_nonce.as_bytes());
        }
        let Some(token) = single_header(headers, header::AUTHORIZATION.as_str())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        self.accepts_bearer(token)
    }

    fn host_allowed(&self, host: &str) -> bool {
        if !self.origins.is_empty() {
            return self.origins.iter().any(|allowed| {
                reqwest::Url::parse(allowed)
                    .ok()
                    .and_then(|u| url_host_port(&u))
                    .is_some_and(|allowed_hp| allowed_hp.eq_ignore_ascii_case(host))
            });
        }
        is_loopback_host(host, self.port)
    }

    fn browser_origin(&self, headers: &HeaderMap) -> bool {
        if single_header(headers, "sec-fetch-site").is_some_and(|value| value != "same-origin") {
            return false;
        }
        let Some(origin) = single_header(headers, header::ORIGIN.as_str()) else {
            return false;
        };
        let Ok(url) = reqwest::Url::parse(origin) else {
            return false;
        };
        if !matches!(url.scheme(), "http" | "https") || url.origin().ascii_serialization() != origin
        {
            return false;
        }
        if !self.origins.is_empty() {
            return self.origins.iter().any(|allowed| allowed == origin);
        }
        // When `allowed_origins` is empty, allow ONLY exact loopback origins matching our bound
        // port (and the Host header when present) to prevent DNS-rebinding CSRF.
        let Some(origin_hp) = url_host_port(&url) else {
            return false;
        };
        if !is_loopback_host(&origin_hp, self.port) {
            return false;
        }
        match single_header(headers, header::HOST.as_str()) {
            Some(host) => origin_hp.eq_ignore_ascii_case(host),
            None => true,
        }
    }

    /// Emit `; Secure` on cookies for all non-loopback origins.
    fn secure_cookies(&self) -> bool {
        if self.origins.is_empty() {
            // Empty `allowed_origins` is strictly loopback-only.
            return false;
        }
        self.origins.iter().all(|origin| {
            reqwest::Url::parse(origin).ok().is_some_and(|u| {
                u.scheme() == "https"
                    || !u
                        .host_str()
                        .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "[::1]" | "::1"))
            })
        })
    }
}

fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

fn url_host_port(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_owned()),
    }
}

fn is_loopback_host(host: &str, expected_port: u16) -> bool {
    let Ok(url) = reqwest::Url::parse(&format!("http://{host}")) else {
        return false;
    };
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    let Some(h) = url.host_str() else {
        return false;
    };
    let is_loopback = matches!(h, "127.0.0.1" | "localhost" | "[::1]" | "::1");
    if !is_loopback {
        return false;
    }
    expected_port == 0 || url.port_or_known_default() == Some(expected_port)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn cookie_value<'a>(headers: &'a HeaderMap, target: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == target)
        .map(|(_, value)| value)
}

pub(super) fn login_router(access: OperatorAccess) -> Router {
    Router::new()
        .route("/login", get(login_page).post(login_submit))
        .with_state(access)
}

#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
struct LoginForm {
    token: String,
}

async fn login_page(State(access): State<OperatorAccess>) -> Response {
    if access.token_digest.is_none() {
        return Redirect::to("/").into_response();
    }
    render_login(None).into_response()
}

async fn login_submit(
    State(access): State<OperatorAccess>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if access.token_digest.is_none() {
        return Redirect::to("/").into_response();
    }
    if (headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site"))
        && !access.browser_origin(&headers)
    {
        return (StatusCode::FORBIDDEN, "Cross-origin login rejected").into_response();
    }
    if !access.accepts_bearer(&form.token) {
        return (
            StatusCode::UNAUTHORIZED,
            render_login(Some("That operator token was not accepted.")),
        )
            .into_response();
    }
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let session = access.issue_session(now);
    let csrf = access.csrf_for_session(&session);
    let secure = if access.secure_cookies() {
        "; Secure"
    } else {
        ""
    };
    let session_cookie = format!(
        "{SESSION_COOKIE}={session}; Path=/; Max-Age={SESSION_TTL_SECS}; HttpOnly; SameSite=Strict{secure}"
    );
    let csrf_cookie =
        format!("{COOKIE}={csrf}; Path=/; Max-Age={SESSION_TTL_SECS}; SameSite=Strict{secure}");
    let mut response = Redirect::to("/").into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let (Ok(s), Ok(c)) = (
        HeaderValue::from_str(&session_cookie),
        HeaderValue::from_str(&csrf_cookie),
    ) {
        response.headers_mut().append(header::SET_COOKIE, s);
        response.headers_mut().append(header::SET_COOKIE, c);
    }
    response
}

fn render_login(error: Option<&str>) -> Html<String> {
    Html(
        html! {
            (DOCTYPE)
            html lang="en" {
                head {
                    meta charset="utf-8";
                    title { "Synth operator sign-in" }
                }
                body {
                    main {
                        h1 { "Synth operator sign-in" }
                        @if let Some(msg) = error {
                            p role="alert" { (msg) }
                        }
                        form method="post" action="/login" {
                            label for="token" { "Operator token" }
                            input id="token" name="token" type="password" autocomplete="current-password" required;
                            button type="submit" { "Sign in" }
                        }
                    }
                }
            }
        }
        .into_string(),
    )
}

pub(super) async fn authorize(
    State(access): State<OperatorAccess>,
    request: Request,
    next: Next,
) -> Response {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    // Reject unexpected Host headers (DNS rebinding) even on safe GET requests.
    if let Some(host) = single_header(request.headers(), header::HOST.as_str()) {
        if !access.host_allowed(host) {
            return (StatusCode::FORBIDDEN, "Untrusted Host header").into_response();
        }
    }
    let safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !safe && !access.authorized(request.headers(), now) {
        return (
            StatusCode::FORBIDDEN,
            "Operator writes require an authenticated session or bearer token",
        )
            .into_response();
    }
    let csrf_to_set = if safe {
        if access.token_digest.is_some() {
            // Never emit a write-authorizing CSRF cookie for unauthenticated GETs when an
            // operator token is configured.
            access
                .valid_session(request.headers(), now)
                .map(|session| access.csrf_for_session(session))
        } else {
            Some(access.dev_nonce.to_string())
        }
    } else {
        None
    };

    let mut response = next.run(request).await;
    if let Some(csrf_value) = csrf_to_set {
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value.starts_with("text/html") || value.starts_with("text/event-stream")
            })
        {
            let secure = if access.secure_cookies() {
                "; Secure"
            } else {
                ""
            };
            let cookie = format!("{COOKIE}={csrf_value}; Path=/; SameSite=Strict{secure}");
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response.headers_mut().append(
                header::SET_COOKIE,
                HeaderValue::from_str(&cookie).expect("hex csrf token"),
            );
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access_with_token() -> OperatorAccess {
        OperatorAccess {
            dev_nonce: "dev-nonce".into(),
            signing_key: [0x42; 32],
            origins: vec!["https://synth.example:9443".into()].into(),
            port: 9980,
            token_digest: Some(Sha256::digest(b"api secret").into()),
        }
    }

    fn access_local_dev() -> OperatorAccess {
        OperatorAccess {
            dev_nonce: "dev-nonce".into(),
            signing_key: [0x42; 32],
            origins: Vec::new().into(),
            port: 9980,
            token_digest: None,
        }
    }

    #[test]
    fn browser_write_with_configured_token_requires_authenticated_session_and_csrf() {
        let access = access_with_token();
        let now = 1_700_000_000;
        let mut headers = HeaderMap::new();
        assert!(!access.authorized(&headers, now));

        // Spoofing Origin + dev_nonce without a session cookie must be rejected!
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://synth.example:9443"),
        );
        headers.insert(CSRF_HEADER, HeaderValue::from_static("dev-nonce"));
        assert!(!access.authorized(&headers, now));

        // A valid session cookie + its bound CSRF token on an allowed origin succeeds.
        let session = access.issue_session(now);
        let csrf = access.csrf_for_session(&session);
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE}={session}")).unwrap(),
        );
        headers.insert(CSRF_HEADER, HeaderValue::from_str(&csrf).unwrap());
        assert!(access.authorized(&headers, now));

        // Cross-site Sec-Fetch-Site or cross-origin Origin is rejected even with valid session.
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!access.authorized(&headers, now));
        headers.remove("sec-fetch-site");
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!access.authorized(&headers, now));
    }

    #[test]
    fn empty_allowed_origins_rejects_non_loopback_hosts_and_dns_rebinding() {
        let access = access_local_dev();
        let now = 1_700_000_000;
        let mut rebind = HeaderMap::new();
        rebind.insert(header::HOST, HeaderValue::from_static("rebind.evil:9980"));
        rebind.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://rebind.evil:9980"),
        );
        rebind.insert(CSRF_HEADER, HeaderValue::from_static("dev-nonce"));
        assert!(!access.host_allowed("rebind.evil:9980"));
        assert!(!access.authorized(&rebind, now));

        // Exact loopback on configured port is allowed in local dev mode.
        let mut local = HeaderMap::new();
        local.insert(header::HOST, HeaderValue::from_static("127.0.0.1:9980"));
        local.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9980"),
        );
        local.insert(CSRF_HEADER, HeaderValue::from_static("dev-nonce"));
        assert!(access.host_allowed("127.0.0.1:9980"));
        assert!(access.authorized(&local, now));
    }

    #[test]
    fn api_calls_require_the_configured_bearer_token() {
        let access = access_with_token();
        let now = 1_700_000_000;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong"),
        );
        assert!(!access.authorized(&headers, now));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer api secret"),
        );
        assert!(access.authorized(&headers, now));
        headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert!(!access.authorized(&headers, now));
    }

    #[tokio::test]
    async fn unauthenticated_get_never_discloses_csrf_when_operator_token_is_configured() {
        use axum::{body::Body, routing::get, Router};
        use tower::ServiceExt;

        let access = access_with_token();
        let router = Router::new()
            .route("/", get(|| async { Html("<h1>ok</h1>") }))
            .layer(axum::middleware::from_fn_with_state(
                access.clone(),
                authorize,
            ));

        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::HOST, "synth.example:9443")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers().get(header::SET_COOKIE).is_none(),
            "unauthenticated GET must not issue synth_csrf when operator_token_file is set"
        );
    }

    #[tokio::test]
    async fn rejected_post_never_reaches_the_operator_handler() {
        use axum::{body::Body, routing::post, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt;

        let starts = Arc::new(AtomicUsize::new(0));
        let handler_starts = starts.clone();
        let access = access_with_token();
        let router = Router::new()
            .route(
                "/api/run",
                post(move || {
                    let starts = handler_starts.clone();
                    async move {
                        starts.fetch_add(1, Ordering::SeqCst);
                        StatusCode::ACCEPTED
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                access.clone(),
                authorize,
            ));
        let attack = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(attack).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(starts.load(Ordering::SeqCst), 0);

        let now = OffsetDateTime::now_utc().unix_timestamp();
        let session = access.issue_session(now);
        let csrf = access.csrf_for_session(&session);
        let operator = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header(header::HOST, "synth.example:9443")
            .header(header::ORIGIN, "https://synth.example:9443")
            .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
            .header(CSRF_HEADER, csrf)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.oneshot(operator).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }
}
