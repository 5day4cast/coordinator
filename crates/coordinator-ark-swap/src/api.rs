//! The HTTP API. Every route except `/health` needs `Authorization: Bearer <token>`.
//!
//! | Route | Use |
//! | --- | --- |
//! | `POST /v1/swaps` | `{ "escrow_address", "amount_sat", "preimage"? }` → the swap and its invoice. Returns the open swap if the escrow already has one, and 503 if the wallet cannot fund a new one; the error says what it can spend and what awaits renewal. |
//! | `GET /v1/swaps/{id}` | A swap's state. |
//! | `GET /v1/swaps?payment_hash=<hex>` | The swap whose invoice pays to that hash, for tracing a payment to its escrow. |
//! | `GET /v1/swaps?without_escrow_vtxo=true` | Swaps in `escrow_paid`, `settled` or `unsettled` that record no escrow VTXO, oldest first. Read-only, for finding money by hand. |
//! | `POST /v1/refunds` | `{ "payment_hash", "amount_sat", "player_key", "deadline" }` → the swap an unused escrow's refund pays. Returns the swap already minted for that invoice. |
//! | `POST /v1/refunds/{id}/paid` | `{ "preimage" }` → records the payment, answering 202 with the refund. The worker claims the swap. |
//! | `GET /v1/refunds/{id}` | A refund's state. |
//! | `GET /v1/wallet` | The Ark wallet's addresses and balance: what is spendable, what of it may pay an escrow (`payable_sat`) or is too close to expiry (`expiring_sat`), what must be recovered in a batch (`recoverable_sat`), when the first spendable VTXO expires (`earliest_expiry`, UNIX seconds), and what has confirmed at the boarding address but no batch has taken yet (`boarding_sat`). Read at most once every 120 seconds. Also how boards and renewals went since the service started: the last one the Arkade server failed (`last_board_failure`, `{ "at", "message" }` with `at` in UNIX seconds), and when a batch last took one (`last_board_success_at`, UNIX seconds). The coordinator pauses Arkade entries on a failure newer than the last success. |
//! | `POST /v1/indexer/permit` | Reserve one shared GetVtxos attempt. `priority=payment` can use all 30 slots; the default background class stops when ten are used. Returns 204 on grant, 429 with `retry_after_ms` when the rolling four-minute window is full, or 503 if the budget cannot be read. |
//! | `GET /v1/indexer/stats` | GetVtxos RPC attempts dispatched by this process, including SDK-internal calls and retries. Reading this counter makes no Arkade request. |
//! | `POST /v1/wallet/board` | Move confirmed boarding coins, and recoverable VTXOs, into VTXOs in the next batch. |

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::swap::{Swapper, Unfunded};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallerScope {
    Full,
    ReadOnly,
}

#[derive(Clone)]
struct AppState {
    swapper: Arc<Swapper>,
    token: Arc<String>,
    read_token: Option<Arc<String>>,
    /// This instance, as a holder of the worker lease.
    holder: Arc<String>,
}

pub fn router(
    swapper: Arc<Swapper>,
    token: String,
    read_token: Option<String>,
    holder: String,
) -> Router {
    let state = AppState {
        swapper,
        token: Arc::new(token),
        read_token: read_token.map(Arc::new),
        holder: Arc::new(holder),
    };
    let authenticated = Router::new()
        .route("/v1/swaps", post(create_swap).get(find_swap))
        .route("/v1/swaps/{id}", get(get_swap))
        .route("/v1/refunds", post(mint_refund))
        .route("/v1/refunds/{id}/paid", post(refund_paid))
        .route("/v1/refunds/{id}", get(get_refund))
        .route("/v1/wallet", get(wallet))
        .route("/v1/indexer/stats", get(indexer_stats))
        .route("/v1/indexer/permit", post(indexer_permit))
        .route("/v1/wallet/board", post(board))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));
    Router::new()
        .route("/health", get(health))
        .merge(authenticated)
        .with_state(state)
        .layer(middleware::from_fn(crate::request_context::request_context))
}

async fn health(State(state): State<AppState>) -> Response {
    match state.swapper.store.ping().await {
        Ok(()) => "ok".into_response(),
        Err(error) => {
            log::warn!("health check failed: {error:#}");
            (StatusCode::SERVICE_UNAVAILABLE, "database unavailable").into_response()
        }
    }
}

async fn indexer_stats(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "process": state.holder.as_str(),
        "grpc_get_vtxos_started_total": ark_grpc::vtxo_requests_started(),
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexerPermit {
    pub priority: Option<String>,
}

async fn indexer_permit(
    State(state): State<AppState>,
    Extension(scope): Extension<CallerScope>,
    Query(request): Query<IndexerPermit>,
) -> Response {
    if scope != CallerScope::Full && request.priority.as_deref() == Some("payment") {
        return StatusCode::FORBIDDEN.into_response();
    }
    reserve_indexer(&state.swapper.store, request).await
}

pub(crate) async fn reserve_indexer(
    store: &crate::store::Store,
    request: IndexerPermit,
) -> Response {
    let priority = match request.priority.as_deref() {
        None | Some("background") => ark_grpc::VtxoRequestPriority::Background,
        Some("payment") => ark_grpc::VtxoRequestPriority::Payment,
        Some(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    match store
        .reserve_indexer_request(crate::indexer_budget::now_ms(), priority)
        .await
    {
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Ok(Some(delay)) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "retry_after_ms": delay.as_millis() as u64 })),
        )
            .into_response(),
        Err(error) => failure(StatusCode::SERVICE_UNAVAILABLE, error),
    }
}

async fn authenticate(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    let scope = if constant_time_eq(presented.as_bytes(), state.token.as_bytes()) {
        Some(CallerScope::Full)
    } else if state
        .read_token
        .as_deref()
        .is_some_and(|read_token| constant_time_eq(presented.as_bytes(), read_token.as_bytes()))
    {
        Some(CallerScope::ReadOnly)
    } else {
        None
    };
    let Some(scope) = scope else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(scope);
    next.run(request).await
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSwap {
    pub escrow_address: String,
    pub amount_sat: u64,
    /// Hex. The invoice pays to its SHA256; the service makes one if absent.
    #[serde(default)]
    pub preimage: Option<String>,
}

async fn create_swap(
    State(state): State<AppState>,
    Extension(scope): Extension<CallerScope>,
    Json(request): Json<CreateSwap>,
) -> Response {
    if scope != CallerScope::Full {
        return StatusCode::FORBIDDEN.into_response();
    }
    let preimage = match request.preimage.as_deref().map(hex::decode).transpose() {
        Ok(Some(bytes)) => match <[u8; 32]>::try_from(bytes) {
            Ok(preimage) => Some(preimage),
            Err(_) => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    anyhow::anyhow!("the preimage must be 32 bytes"),
                )
            }
        },
        Ok(None) => None,
        Err(error) => return failure(StatusCode::BAD_REQUEST, error.into()),
    };
    match coordinator_ark::indexer_budget::payment(state.swapper.create(
        &request.escrow_address,
        request.amount_sat,
        preimage,
    ))
    .await
    {
        Ok(swap) => (StatusCode::CREATED, Json(swap)).into_response(),
        Err(error) => failure(create_failure_status(&error), error),
    }
}

/// A swap the wallet cannot fund may be asked for again once it is topped up; anything else
/// wrong with the request is the caller's.
fn create_failure_status(error: &anyhow::Error) -> StatusCode {
    if error.is::<Unfunded>() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_REQUEST
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindSwap {
    /// Hex. The hash of the invoice the swap issued.
    #[serde(default)]
    pub payment_hash: Option<String>,
    /// List the swaps that paid an escrow without recording its output.
    #[serde(default)]
    pub without_escrow_vtxo: bool,
}

async fn find_swap(State(state): State<AppState>, Query(query): Query<FindSwap>) -> Response {
    let payment_hash = match (query.payment_hash, query.without_escrow_vtxo) {
        (Some(hash), false) => hash,
        (None, true) => {
            return match state.swapper.store.without_escrow_vtxo().await {
                Ok(swaps) => Json(swaps).into_response(),
                Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
            };
        }
        _ => {
            return failure(
                StatusCode::BAD_REQUEST,
                anyhow::anyhow!("give either payment_hash or without_escrow_vtxo=true"),
            )
        }
    };
    let payment_hash = match bytes32(&payment_hash) {
        Ok(hash) => hex::encode(hash),
        Err(error) => return failure(StatusCode::BAD_REQUEST, error),
    };
    match state.swapper.store.for_payment_hash(&payment_hash).await {
        Ok(Some(swap)) => Json(swap).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

async fn get_swap(State(state): State<AppState>, Path(id): Path<Uuid>) -> Response {
    match state.swapper.store.get(id).await {
        Ok(Some(swap)) => Json(swap).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintRefund {
    /// Hex. The invoice the swap service pays, which the swap's claim leaf commits to.
    pub payment_hash: String,
    pub amount_sat: u64,
    /// Hex x-only. The player's entry key, which reclaims the swap after the deadline.
    pub player_key: String,
    /// UNIX seconds. After this the player may take the swap back.
    pub deadline: u32,
}

async fn mint_refund(
    State(state): State<AppState>,
    Extension(scope): Extension<CallerScope>,
    Json(request): Json<MintRefund>,
) -> Response {
    if scope != CallerScope::Full {
        return StatusCode::FORBIDDEN.into_response();
    }
    let payment_hash = match bytes32(&request.payment_hash) {
        Ok(hash) => hash,
        Err(error) => return failure(StatusCode::BAD_REQUEST, error),
    };
    let player = match request.player_key.parse() {
        Ok(key) => key,
        Err(error) => {
            return failure(
                StatusCode::BAD_REQUEST,
                anyhow::anyhow!("the player key must be an x-only public key: {error}"),
            )
        }
    };
    match state
        .swapper
        .mint_refund(payment_hash, request.amount_sat, player, request.deadline)
        .await
    {
        Ok(refund) => (StatusCode::CREATED, Json(refund)).into_response(),
        Err(error) => failure(StatusCode::BAD_REQUEST, error),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefundPaid {
    /// Hex. What paying the player's invoice revealed, and what claims the swap.
    pub preimage: String,
}

async fn refund_paid(
    State(state): State<AppState>,
    Extension(scope): Extension<CallerScope>,
    Path(id): Path<Uuid>,
    Json(request): Json<RefundPaid>,
) -> Response {
    if scope != CallerScope::Full {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Either instance records the payment; the lease holder's worker claims the swap.
    let preimage = match bytes32(&request.preimage) {
        Ok(preimage) => preimage,
        Err(error) => return failure(StatusCode::BAD_REQUEST, error),
    };
    match state.swapper.refund_paid(id, preimage).await {
        Ok(refund) => (StatusCode::ACCEPTED, Json(refund)).into_response(),
        Err(error) => failure(StatusCode::BAD_REQUEST, error),
    }
}

async fn get_refund(State(state): State<AppState>, Path(id): Path<Uuid>) -> Response {
    match state.swapper.store.refund(id).await {
        Ok(Some(refund)) => Json(refund).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
}

fn bytes32(value: &str) -> anyhow::Result<[u8; 32]> {
    <[u8; 32]>::try_from(hex::decode(value)?)
        .map_err(|_| anyhow::anyhow!("expected 32 bytes, hex encoded"))
}

async fn wallet(State(state): State<AppState>) -> Response {
    match state.swapper.wallet.view().await {
        Ok(view) => Json(view).into_response(),
        Err(error) => failure(StatusCode::BAD_GATEWAY, error),
    }
}

async fn board(
    State(state): State<AppState>,
    Extension(scope): Extension<CallerScope>,
) -> Response {
    if scope != CallerScope::Full {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Only the lease holder moves the wallet's coins, so two instances never spend the same one.
    match state.swapper.store.holds_lease(&state.holder).await {
        Ok(true) => {}
        Ok(false) => {
            return failure(
                StatusCode::CONFLICT,
                anyhow::anyhow!("another ark-swapd instance runs the wallet; retry there"),
            )
        }
        Err(error) => return failure(StatusCode::INTERNAL_SERVER_ERROR, error),
    }
    match state.swapper.wallet.board().await {
        Ok(txid) => {
            Json(json!({ "commitment_txid": txid.map(|txid| txid.to_string()) })).into_response()
        }
        Err(error) => failure(StatusCode::BAD_GATEWAY, error),
    }
}

fn failure(status: StatusCode, error: anyhow::Error) -> Response {
    if let Some(deferred) = crate::indexer_budget::deferred(&error) {
        let retry_secs = deferred.retry_after.as_secs().saturating_add(1);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, retry_secs.to_string())],
            Json(json!({ "error": "Ark checks are busy. Please retry shortly.", "retry_after_secs": retry_secs })),
        ).into_response();
    }
    if let Some(write_error) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sole_writer::WriteError>())
    {
        log::error!("database write failed: {error:#}");
        let (db_status, message) = match write_error {
            sole_writer::WriteError::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "database write was not accepted",
            ),
            sole_writer::WriteError::Database(sqlx_error)
                if sole_writer::is_sqlite_busy(sqlx_error) =>
            {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database is busy; please retry shortly",
                )
            }
            sole_writer::WriteError::OutcomeUnknown => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "database write outcome is unknown; do not retry automatically",
            ),
            sole_writer::WriteError::Database(_) | sole_writer::WriteError::Invariant(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "internal database error")
            }
        };
        return (db_status, Json(json!({ "error": message }))).into_response();
    }
    if error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
        .is_some_and(sole_writer::is_sqlite_busy)
    {
        log::warn!("database read busy: {error:#}");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database is busy; please retry shortly" })),
        )
            .into_response();
    }
    log::warn!("{status}: {error:#}");
    (status, Json(json!({ "error": format!("{error:#}") }))).into_response()
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fmt;

    use super::*;

    #[derive(Debug)]
    struct FakeBusyDbError;

    impl fmt::Display for FakeBusyDbError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("database is locked (private path detail)")
        }
    }

    impl std::error::Error for FakeBusyDbError {}

    impl sqlx::error::DatabaseError for FakeBusyDbError {
        fn message(&self) -> &str {
            "database is locked"
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed("5"))
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[tokio::test]
    async fn quota_deferral_is_retryable_and_does_not_blame_the_user_or_upstream() {
        let error = anyhow::Error::new(ark_grpc::VtxoBudgetError {
            retry_after: std::time::Duration::from_millis(239_500),
            message: "internal quota details".into(),
        })
        .context("read wallet");
        let response = failure(StatusCode::BAD_REQUEST, error);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "240");
        let body = axum::body::to_bytes(response.into_body(), 1_024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["retry_after_secs"], 240);
        assert_eq!(body["error"], "Ark checks are busy. Please retry shortly.");
    }

    #[tokio::test]
    async fn database_write_and_busy_errors_map_to_503_or_500_without_leaking_details() {
        for (error, expected_status, expected_message) in [
            (
                anyhow::Error::new(sole_writer::WriteError::Unavailable).context("insert swap"),
                StatusCode::SERVICE_UNAVAILABLE,
                "database write was not accepted",
            ),
            (
                anyhow::Error::new(sole_writer::WriteError::Database(sqlx::Error::Database(
                    Box::new(FakeBusyDbError),
                )))
                .context("insert swap"),
                StatusCode::SERVICE_UNAVAILABLE,
                "database is busy; please retry shortly",
            ),
            (
                anyhow::Error::new(sole_writer::WriteError::OutcomeUnknown).context("insert swap"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "database write outcome is unknown; do not retry automatically",
            ),
            (
                anyhow::Error::new(sole_writer::WriteError::Database(sqlx::Error::Protocol(
                    "private sqlite detail".into(),
                ))),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal database error",
            ),
            (
                anyhow::Error::new(sqlx::Error::Database(Box::new(FakeBusyDbError)))
                    .context("read swap"),
                StatusCode::SERVICE_UNAVAILABLE,
                "database is busy; please retry shortly",
            ),
        ] {
            let response = failure(StatusCode::BAD_REQUEST, error);
            assert_eq!(response.status(), expected_status);
            let body = axum::body::to_bytes(response.into_body(), 1_024)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], expected_message);
        }
    }

    #[test]
    fn an_unfunded_swap_is_unavailable_not_a_bad_request() {
        let unfunded = anyhow::Error::new(Unfunded {
            spendable_sat: 712,
            awaiting_renewal_sat: 0,
            needed_sat: 6_848,
        });
        assert_eq!(
            create_failure_status(&unfunded),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            create_failure_status(&anyhow::anyhow!("the amount is below dust")),
            StatusCode::BAD_REQUEST
        );
    }
}
