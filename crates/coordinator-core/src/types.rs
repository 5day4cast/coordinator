//! Shared types between coordinator server and WASM client

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Ticket assignment supplied by the coordinator, separate from the Keymeld gateway.
/// Trusted PCR measurements come from the operator's reviewed enclave build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrationAssignment {
    pub session_id: String,
    pub user_id: Uuid,
    pub manifest_hash: Vec<u8>,
    pub enclave_id: u32,
    pub enclave_key_epoch: u64,
    pub enclave_public_key: String,
    pub gateway_url: String,
    pub trusted_pcrs: BTreeMap<u16, String>,
    /// Skip Nitro attestation for simulated enclaves. The coordinator sets this
    /// only from its own development configuration and never on mainnet.
    #[serde(default)]
    pub dangerous_trust_unattested_enclaves: bool,
    /// Exact entry payout policy to authorize inside the attested envelope.
    #[serde(default)]
    pub payout_policy: Option<String>,
}

/// Comparison type for predictions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    Over,
    Equal,
    Under,
}

/// Generic observation choice for predictions
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationChoice {
    /// Generic identifier (station, team, ticker)
    pub source_id: String,
    /// Metric name (temp_high, score, price)
    pub metric: String,
    /// What user predicts
    pub prediction: Comparison,
}

/// Data source configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataSourceConfig {
    /// Unique identifier for this data source
    pub id: String,
    /// Type of data source
    pub source_type: DataSourceType,
}

/// Type of data source - currently Weather only
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DataSourceType {
    Weather { station_code: String },
    // Future variants (not implemented yet):
    // PriceFeed { ticker: String, exchange: String },
    // Sports { event_id: String, provider: String },
    // Custom { provider: String, params: serde_json::Value },
}

/// Observation window for events
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationWindow {
    #[serde(with = "time::serde::rfc3339")]
    pub start: time::OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end: time::OffsetDateTime,
}

/// Metric configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricConfig {
    /// Name of the metric
    pub name: String,
    /// Tolerance for "Equal" comparison
    pub comparison_tolerance: Option<f64>,
}

/// Scoring configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoringConfig {
    /// Points for exact match (Equal/Par)
    pub exact_match_points: u32,
    /// Points for direction match (Over/Under correct)
    pub direction_match_points: u32,
    /// Tiebreaker method
    pub tiebreaker: Tiebreaker,
}

/// Tiebreaker methods
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Tiebreaker {
    /// Older entry wins
    EarliestEntry,
    /// Highest total points wins
    HighestScore,
    /// Deterministic random
    Random { seed: [u8; 32] },
}

/// Competition status for API responses
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompetitionStatusKind {
    Created,
    CollectingEntries,
    AwaitingEscrow,
    EscrowConfirmed,
    AwaitingKeygen,
    AwaitingSigning,
    FundingReady,
    FundingBroadcasted,
    FundingConfirmed,
    AwaitingAttestation,
    OutcomeBroadcasted,
    DeltaBroadcasted,
    Completed,
    Failed,
    Cancelled,
}

/// The player's explicit payout choice, supplied before a ticket invoice exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayoutRegistrationRequest {
    pub entry_id: Uuid,
    pub payout_hash: String,
    pub lightning_address: Option<String>,
    pub allow_invoice_fallback: bool,
    pub release_entry_key_after_payment: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterPayload {
    pub encrypted_bitcoin_private_key: String,
    pub network: String,
    /// LUD-16 address winnings are paid to.
    pub lightning_address: String,
    /// The name this account's own Nostr profile carries, read by the page from
    /// `ui_settings.profile_relays` (`shared/nostr_profile.js`). A Nostr-extension
    /// account has no username to be known by, so this is the name it arrives
    /// with. Best effort: a name this site cannot accept, or one another account
    /// already holds, is dropped and never fails the sign-up.
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PaymentStatus {
    Unknown,
    InFlight,
    Succeeded,
    Failed,
    Initiated,
}

#[cfg(feature = "server")]
#[derive(Debug, Clone, Deserialize)]
pub struct FinalSignatures {
    pub funding_psbt_base64: String,
    pub partial_signatures: dlctix::SigMap<dlctix::musig2::PartialSignature>,
}
