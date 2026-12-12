//! Recovery records: the key and relays they are published with, and a player's recovery file.
//! See docs/RECOVERY.md.

use axum::{
    extract::State,
    http::{
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE},
        HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
    Json,
};
use log::error;
use nostr::{ToBech32, Url};
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use time::OffsetDateTime;

use crate::{
    api::{
        extractors::{AuthedJson, NostrAuth},
        routes::ApiError,
    },
    domain::{
        self,
        recovery::{
            kit_file_name, publish_and_read_back, validate_player_relay_url, MAX_PLAYER_RELAYS,
        },
        PlayerRecoveryRelay,
    },
    startup::AppState,
};

/// Timeout for a player-initiated relay test (`POST /api/v1/recovery/destinations/test`).
const PLAYER_RELAY_TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Publishes one wallet record event to a player-chosen relay and reads it back.
pub trait PlayerRelayTester: Send + Sync {
    fn test_relay(
        &self,
        url: String,
        event_id: String,
        event_json: String,
        own_hosts: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
}

/// Production tester that resolves public addresses, checks SSRF rules, publishes via NIP-01
/// `EVENT`, waits for `OK`, and reads the event back via `REQ`.
pub struct LivePlayerRelayTester;

impl PlayerRelayTester for LivePlayerRelayTester {
    fn test_relay(
        &self,
        url: String,
        event_id: String,
        event_json: String,
        own_hosts: Vec<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async move {
            publish_and_read_back(
                &url,
                &event_id,
                &event_json,
                PLAYER_RELAY_TEST_TIMEOUT,
                &own_hosts,
            )
            .await
        })
    }
}

fn own_hosts(state: &AppState) -> Vec<String> {
    let mut hosts = Vec::new();
    for raw in [&state.remote_url, &state.private_url, &state.oracle_url] {
        if let Ok(url) = Url::parse(raw) {
            if let Some(host) = url.host_str() {
                let lower = host.trim_end_matches('.').to_ascii_lowercase();
                if !lower.is_empty() && !hosts.contains(&lower) {
                    hosts.push(lower);
                }
            }
        }
    }
    hosts
}

/// The recovery key, network and relays, so a recovery tool can find the records. Not found
/// while recovery records are off.
pub async fn get_recovery_info(State(state): State<Arc<AppState>>) -> Response {
    match &state.recovery {
        Some(recovery) => Json(recovery.info()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The signed-in player's recovery file: their wallet backup and entry records, encrypted to
/// them, and the contracts of the competitions they entered. Only the player's own records.
pub async fn get_recovery_kit(
    NostrAuth { pubkey, .. }: NostrAuth,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let Some(recovery) = &state.recovery else {
        return Err(ApiError::Status(StatusCode::NOT_FOUND));
    };
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let user_pubkey = pubkey.to_hex();
    let (user, events, summary, player_relays, passkey_copies) = tokio::join!(
        state.users_info.login(npub.clone()),
        state
            .coordinator
            .competition_store
            .recovery_kit_events(&user_pubkey),
        state
            .coordinator
            .competition_store
            .recovery_record_summary(&user_pubkey),
        state
            .coordinator
            .competition_store
            .player_recovery_relays(&user_pubkey),
        state.users_info.get_passkey_copies(&npub),
    );
    let wallet_blob = user.ok().map(|user| user.encrypted_bitcoin_private_key);
    let passkey_copies = passkey_copies.unwrap_or_default();
    let events = events.map_err(domain::Error::from)?;
    let player_relay_urls: Vec<String> = player_relays
        .map_err(domain::Error::from)?
        .into_iter()
        .map(|r| r.url)
        .collect();
    let now = OffsetDateTime::now_utc().unix_timestamp().max(0) as u64;
    let kit = recovery
        .kit_with_options(
            &pubkey,
            wallet_blob.as_deref(),
            &passkey_copies,
            &events,
            &player_relay_urls,
            now,
        )
        .map_err(|e| {
            error!("Cannot build a recovery file: {e:#}");
            ApiError::Status(StatusCode::INTERNAL_SERVER_ERROR)
        })?;
    let body = serde_json::to_vec_pretty(&kit).map_err(domain::Error::from)?;
    let recorded_at = summary
        .ok()
        .and_then(|s| s.latest_record_at)
        .map(|latest| latest.max(now as i64))
        .unwrap_or(now as i64);
    if let Err(err) = state
        .users_info
        .record_recovery_kit_downloaded(&npub, recorded_at)
        .await
    {
        error!("Could not record recovery file download time for {npub}: {err}");
    }
    let disposition =
        HeaderValue::try_from(format!("attachment; filename=\"{}\"", kit_file_name(&npub)))
            .unwrap_or(HeaderValue::from_static("attachment"));
    Ok((
        [
            (CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (CONTENT_DISPOSITION, disposition),
            (CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryDestinationsResponse {
    pub max_relays: usize,
    pub relays: Vec<PlayerRecoveryRelay>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutRecoveryDestinationsRequest {
    pub relays: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestRecoveryDestinationRequest {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestRecoveryDestinationResponse {
    pub url: String,
    pub ok: bool,
    pub last_accepted_at: Option<i64>,
    pub last_error: Option<String>,
}

/// `GET /api/v1/recovery/destinations` — list the signed-in player's chosen recovery relays.
pub async fn get_recovery_destinations(
    NostrAuth { pubkey, .. }: NostrAuth,
    State(state): State<Arc<AppState>>,
) -> Result<Json<RecoveryDestinationsResponse>, ApiError> {
    if state.recovery.is_none() {
        return Err(ApiError::Status(StatusCode::NOT_FOUND));
    }
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    state.users_info.login(npub).await?;
    let user_pubkey = pubkey.to_hex();
    let relays = state
        .coordinator
        .competition_store
        .player_recovery_relays(&user_pubkey)
        .await
        .map_err(domain::Error::from)?;
    Ok(Json(RecoveryDestinationsResponse {
        max_relays: MAX_PLAYER_RELAYS,
        relays,
    }))
}

/// `PUT /api/v1/recovery/destinations` — replace the signed-in player's chosen recovery relays.
pub async fn put_recovery_destinations(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<PutRecoveryDestinationsRequest>,
) -> Result<Json<RecoveryDestinationsResponse>, ApiError> {
    if state.recovery.is_none() {
        return Err(ApiError::Status(StatusCode::NOT_FOUND));
    }
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    state.users_info.login(npub).await?;
    let hosts = own_hosts(&state);
    let mut normalized = Vec::new();
    for raw in &body.relays {
        let url = validate_player_relay_url(raw, &hosts).map_err(domain::Error::BadRequest)?;
        if !normalized.contains(&url) {
            normalized.push(url);
        }
    }
    if normalized.len() > MAX_PLAYER_RELAYS {
        return Err(ApiError::from(domain::Error::BadRequest(format!(
            "You can add at most {MAX_PLAYER_RELAYS} recovery relays"
        ))));
    }
    let user_pubkey = pubkey.to_hex();
    let existing_urls: Vec<String> = state
        .coordinator
        .competition_store
        .player_recovery_relays(&user_pubkey)
        .await
        .map_err(domain::Error::from)?
        .into_iter()
        .map(|r| r.url)
        .collect();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let relays = state
        .coordinator
        .competition_store
        .set_player_recovery_relays(user_pubkey.clone(), normalized.clone(), now)
        .await
        .map_err(domain::Error::from)?;
    // Backfill live records at the republish pace for every newly added relay.
    for url in &normalized {
        if !existing_urls.contains(url) {
            if let Err(err) = state
                .coordinator
                .competition_store
                .backfill_player_recovery_relay(
                    user_pubkey.clone(),
                    url.clone(),
                    now,
                    domain::recovery::PLAYER_BACKFILL_PER_TICK,
                    domain::recovery::PLAYER_BACKFILL_TICK_SECS,
                )
                .await
            {
                error!("Could not backfill recovery records for {user_pubkey} -> {url}: {err}");
            }
        }
    }
    Ok(Json(RecoveryDestinationsResponse {
        max_relays: MAX_PLAYER_RELAYS,
        relays,
    }))
}

/// `POST /api/v1/recovery/destinations/test` — publish the player's wallet record to one of their
/// saved relays and read it back, recording the acceptance timestamp or refusal reason.
pub async fn test_recovery_destination(
    State(state): State<Arc<AppState>>,
    AuthedJson {
        auth: NostrAuth { pubkey, .. },
        body,
    }: AuthedJson<TestRecoveryDestinationRequest>,
) -> Result<Json<TestRecoveryDestinationResponse>, ApiError> {
    let Some(recovery) = &state.recovery else {
        return Err(ApiError::Status(StatusCode::NOT_FOUND));
    };
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    state.users_info.login(npub).await?;
    let hosts = own_hosts(&state);
    let normalized =
        validate_player_relay_url(&body.url, &hosts).map_err(domain::Error::BadRequest)?;
    let user_pubkey = pubkey.to_hex();
    let saved = state
        .coordinator
        .competition_store
        .player_recovery_relays(&user_pubkey)
        .await
        .map_err(domain::Error::from)?;
    let Some(existing) = saved.into_iter().find(|r| r.url == normalized) else {
        return Err(ApiError::from(domain::Error::NotFound(
            "relay is not in your recovery destinations".into(),
        )));
    };
    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
    let user = state
        .users_info
        .login(npub)
        .await
        .map_err(|_| domain::Error::BadRequest("Account wallet backup not found".into()))?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let wallet_record = recovery.wallet_record(&user.encrypted_bitcoin_private_key);
    let event = recovery
        .wallet_event(&pubkey, &wallet_record, now)
        .map_err(|e| {
            error!("Cannot build wallet record for relay test: {e:#}");
            ApiError::Status(StatusCode::INTERNAL_SERVER_ERROR)
        })?;
    let event_id = event.id.to_hex();
    let event_json = serde_json::to_string(&event).map_err(domain::Error::from)?;

    match state
        .player_relay_tester
        .test_relay(normalized.clone(), event_id, event_json, hosts)
        .await
    {
        Ok(()) => {
            state
                .coordinator
                .competition_store
                .record_player_relay_result(user_pubkey, normalized.clone(), Some(now), None)
                .await
                .map_err(domain::Error::from)?;
            Ok(Json(TestRecoveryDestinationResponse {
                url: normalized,
                ok: true,
                last_accepted_at: Some(now),
                last_error: None,
            }))
        }
        Err(reason) => {
            state
                .coordinator
                .competition_store
                .record_player_relay_result(
                    user_pubkey,
                    normalized.clone(),
                    None,
                    Some(reason.clone()),
                )
                .await
                .map_err(domain::Error::from)?;
            Ok(Json(TestRecoveryDestinationResponse {
                url: normalized,
                ok: false,
                last_accepted_at: existing.last_accepted_at,
                last_error: Some(reason),
            }))
        }
    }
}
