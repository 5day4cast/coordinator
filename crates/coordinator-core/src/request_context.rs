//! Shared per-request context task-local and outbound `X-Parent-Request-Id` propagation.
//!
//! Kept in `coordinator-core` so `infra` clients, `templates`, and `api` middleware all share
//! one `REQUEST_CONTEXT` task-local without reverse imports from `infra` into `api`.

use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
};

use axum::{
    extract::FromRequestParts,
    http::{request::Parts, HeaderName, StatusCode},
};

/// Set by the edge proxy, echoed on every response.
pub const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");
/// The caller's request id on calls between our own services.
pub const PARENT_REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-parent-request-id");
/// The browser tab's session id, sent by the beacon and by htmx requests.
pub const SESSION_ID_HEADER: HeaderName = HeaderName::from_static("x-session-id");

/// Log targets whose lines carry their own `rid=` field, so the logger adds none.
pub const OWN_RID_TARGETS: &[&str] = &["http", "ui_event", "feedback"];

#[derive(Clone, Debug)]
pub struct RequestContext {
    pub rid: String,
    pub prid: Option<String>,
    pub sid: Option<String>,
    pub ip: IpAddr,
    // shared cell the http line reads when the handler is done
    pub user: Arc<Mutex<Option<String>>>,
}

tokio::task_local! {
    pub static REQUEST_CONTEXT: RequestContext;
}

/// The context of the request being handled, or `None` outside a request.
pub fn current() -> Option<RequestContext> {
    REQUEST_CONTEXT.try_with(Clone::clone).ok()
}

/// The current request id, or `None` outside a request.
pub fn current_rid() -> Option<String> {
    REQUEST_CONTEXT.try_with(|context| context.rid.clone()).ok()
}

/// Note the authenticated user for the request's `http` line. Only the first 16 hex
/// characters of the public key are kept, and the first user recorded wins.
pub fn record_user(pubkey_hex: &str) {
    let prefix: String = pubkey_hex.chars().take(16).collect();
    if prefix.len() != 16 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let _ = REQUEST_CONTEXT.try_with(|context| {
        if let Ok(mut user) = context.user.lock() {
            user.get_or_insert(prefix.to_ascii_lowercase());
        }
    });
}

/// Tags a call to one of our own services (oracle, ark-swapd) with the current request id
/// as `X-Parent-Request-Id`. Calls to LND and third-party hosts never carry it.
pub trait ParentRequestId {
    fn parent_request_id(self) -> Self;
}

impl ParentRequestId for reqwest::RequestBuilder {
    fn parent_request_id(self) -> Self {
        match current_rid() {
            Some(rid) => self.header(PARENT_REQUEST_ID_HEADER, rid),
            None => self,
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for RequestContext {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<RequestContext>()
            .cloned()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn parent_request_id_propagates_only_inside_request_scope() {
        let client = reqwest::Client::new();
        let outside = client
            .get("http://oracle.invalid/")
            .parent_request_id()
            .build()
            .unwrap();
        assert!(outside.headers().get(PARENT_REQUEST_ID_HEADER).is_none());

        let ctx = RequestContext {
            rid: "rid-core-1234".into(),
            prid: None,
            sid: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            user: Arc::new(Mutex::new(None)),
        };
        let inside = REQUEST_CONTEXT.sync_scope(ctx, || {
            client
                .get("http://oracle.invalid/")
                .parent_request_id()
                .build()
                .unwrap()
        });
        assert_eq!(
            inside.headers().get(PARENT_REQUEST_ID_HEADER).unwrap(),
            "rid-core-1234"
        );
    }
}
