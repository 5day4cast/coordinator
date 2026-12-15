//! Pure configuration structs, constants, and validation shared across coordinator workspace crates.
//!
//! Runtime config loading, logging setup, and HTTP/API-coupled settings stay in `coordinator::config`.

use anyhow::anyhow;
use bitcoin::Network;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// Default pause duration after the Arkade server fails a batch step (15 minutes).
pub const DEFAULT_ARKADE_OUTAGE_SECS: u64 = 15 * 60;

/// 45 minutes: a kickoff runs within minutes of the start, and a pool waits at most an hour for
/// fees to fall before it is cancelled.
pub const DEFAULT_REFUND_AFTER_START_SECS: u64 = 45 * 60;

/// Six hours: time for the competition to fail, the chain's time to pass the locktime, and the
/// refund to be signed and paid.
pub const DEFAULT_ESCROW_EXPIRY_MARGIN_SECS: u64 = 6 * 60 * 60;

/// Environment variable that selects the confidential checkpoint format. See
/// `docs/protocol-checkpoints.md`.
pub const PROTOCOL_PARTS_ENV: &str = "COORDINATOR_PROTOCOL_PARTS";

/// The most leading zero bits a proof of work may be asked for: four billion hashes on average.
const MAX_POW_BITS: u8 = 32;

/// The longest `settled_retention_days` allowed: ten years.
const MAX_SETTLED_RETENTION_DAYS: u32 = 3650;

/// The shortest `paid_out_retention_days` allowed: a day.
const MIN_PAID_OUT_RETENTION_DAYS: u32 = 1;

/// The longest `paid_out_retention_days` allowed: ten years.
const MAX_PAID_OUT_RETENTION_DAYS: u32 = 3650;

/// Anchor output virtual bytes for new contracts (`ContractOptions::NEW.outcome_anchor_cost().vbytes`).
const NEW_ANCHOR_VBYTES: u64 = 13;

/// Anchor output value in sats for new contracts (`ContractOptions::NEW.outcome_anchor_cost().sats`).
const NEW_ANCHOR_SATS: u64 = 240;

const FEEDBACK_ENV_PREFIX: &str = "COORDINATOR_FEEDBACK_";

const DEFAULT_LOGS_QUERY_PATH: &str = "/api/datasources/proxy/uid/visitors/loki/api/v1/query_range";

/// Optional server-side Grafana signals configuration for the operator dashboard.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitoringSettings {
    pub grafana_url: String,
    pub datasource_uid: String,
    pub token_file: String,
}

/// Proof of work for new accounts. Off by default. See `docs/REQUEST_HARDENING.md`.
///
/// When enabled, every account creation (username and password, or a Nostr extension) must
/// carry a solved challenge from `POST /api/v1/users/pow`: a nonce whose SHA-256 with the
/// challenge starts with `base_bits` zero bits, plus one bit for every `step_signups` accounts
/// created in the last hour across the whole service, up to `max_bits`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PowSettings {
    pub enabled: bool,
    pub base_bits: u8,
    pub max_bits: u8,
    pub step_signups: u64,
}

impl Default for PowSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_bits: 18,
            max_bits: 22,
            step_signups: 200,
        }
    }
}

impl PowSettings {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.max_bits > MAX_POW_BITS {
            return Err(anyhow!("pow.max_bits must be at most {MAX_POW_BITS}"));
        }
        if self.base_bits > self.max_bits {
            return Err(anyhow!("pow.base_bits must not exceed pow.max_bits"));
        }
        if self.step_signups == 0 {
            return Err(anyhow!("pow.step_signups must be at least 1"));
        }
        Ok(())
    }
}

/// When recovery records whose money is settled are deleted from the relays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Publish NIP-09 deletions for them at all.
    pub delete_settled: bool,
    /// Seconds a record stays after its money is settled.
    pub grace_secs: i64,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            delete_settled: true,
            grace_secs: 7 * 24 * 60 * 60,
        }
    }
}

/// Recovery records published to Nostr relays, and the recovery file players download. Off by
/// default. See `docs/RECOVERY.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoverySettings {
    pub enabled: bool,
    /// `wss://` relays the records go to. Empty keeps them for the recovery file only.
    pub relays: Vec<String>,
    pub key_file: String,
    /// Delete records from the relays once their money is settled. On by default.
    pub delete_settled: bool,
    /// Days a record stays on the relays after its money is settled.
    pub settled_retention_days: u32,
}

impl Default for RecoverySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            relays: Vec::new(),
            key_file: String::from("./creds/coordinator_recovery_key.pem"),
            delete_settled: true,
            settled_retention_days: 7,
        }
    }
}

impl RecoverySettings {
    pub fn validate(&self, coordinator_private_key_file: &str) -> Result<(), anyhow::Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.key_file == coordinator_private_key_file {
            return Err(anyhow!(
                "recovery.key_file must be its own key, not coordinator_settings.private_key_file"
            ));
        }
        for relay in &self.relays {
            let url = reqwest::Url::parse(relay)
                .map_err(|e| anyhow!("recovery relay {relay} is not a URL: {e}"))?;
            if !matches!(url.scheme(), "wss" | "ws") || url.host_str().is_none() {
                return Err(anyhow!(
                    "recovery relay {relay} must be a ws:// or wss:// URL"
                ));
            }
        }
        if self.settled_retention_days > MAX_SETTLED_RETENTION_DAYS {
            return Err(anyhow!(
                "recovery.settled_retention_days must be at most {MAX_SETTLED_RETENTION_DAYS}"
            ));
        }
        Ok(())
    }

    /// When the publisher deletes records whose money is settled.
    pub fn retention(&self) -> Retention {
        Retention {
            delete_settled: self.delete_settled,
            grace_secs: i64::from(self.settled_retention_days) * 24 * 60 * 60,
        }
    }
}

/// Retention of the Keymeld signing state the coordinator keeps for each competition: its
/// checkpoint row, the row's parts and manifest nodes, and its refund invoice authorizations.
/// See `docs/protocol-checkpoints.md`, "Retention".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SigningStateSettings {
    /// Delete the signing state of competitions that are fully paid out. Off by default.
    pub delete_paid_out: bool,
    /// Days the state stays after the competition is first found fully paid out.
    pub paid_out_retention_days: u32,
}

impl Default for SigningStateSettings {
    fn default() -> Self {
        Self {
            delete_paid_out: false,
            paid_out_retention_days: 3,
        }
    }
}

impl SigningStateSettings {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if !(MIN_PAID_OUT_RETENTION_DAYS..=MAX_PAID_OUT_RETENTION_DAYS)
            .contains(&self.paid_out_retention_days)
        {
            return Err(anyhow!(
                "signing_state.paid_out_retention_days must be from \
                 {MIN_PAID_OUT_RETENTION_DAYS} to {MAX_PAID_OUT_RETENTION_DAYS}"
            ));
        }
        Ok(())
    }

    /// How long the state stays after its competition is found paid out, in seconds.
    pub fn grace_secs(&self) -> i64 {
        i64::from(self.paid_out_retention_days) * 24 * 60 * 60
    }
}

/// Each ticket's share of the Bitcoin network fees, added to its price as its own line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkFeeSettings {
    pub enabled: bool,
    pub pool_players: u64,
    pub multiplier_percent: u64,
    pub base_vbytes: u64,
    pub vbytes_per_player: u64,
    pub conf_target: u16,
    pub min_sat_per_vb: u64,
    pub pause_above_entry_bps: u64,
}

impl Default for NetworkFeeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            pool_players: 5,
            multiplier_percent: 150,
            base_vbytes: 342,
            vbytes_per_player: 26,
            conf_target: 2,
            min_sat_per_vb: 1,
            pause_above_entry_bps: 1_000,
        }
    }
}

impl NetworkFeeSettings {
    /// `ceil(((base + per_player * n + anchor_vbytes) * rate * multiplier / 100 + anchor_sats) / n)`
    /// sats, `n` the priced pool size, the rate floored at `min_sat_per_vb`. Zero when disabled.
    pub fn fee_sats_for_anchor(
        &self,
        sat_per_vb: f64,
        anchor_vbytes: u64,
        anchor_sats: u64,
    ) -> Result<u64, anyhow::Error> {
        if !self.enabled {
            return Ok(0);
        }
        if !sat_per_vb.is_finite() || sat_per_vb < 0.0 {
            return Err(anyhow!("invalid fee estimate: {sat_per_vb} sat/vB"));
        }
        let players = u128::from(self.pool_players);
        if players == 0 {
            return Err(anyhow!(
                "network_fee_settings.pool_players must be at least 1"
            ));
        }
        let floor = u128::from(self.min_sat_per_vb) * 1_000;
        let rate_milli = ((sat_per_vb * 1_000.0).round() as u128).max(floor);
        let vbytes = u128::from(self.base_vbytes)
            + u128::from(self.vbytes_per_player) * players
            + u128::from(anchor_vbytes);
        let numerator = vbytes
            .checked_mul(rate_milli)
            .and_then(|v| v.checked_mul(u128::from(self.multiplier_percent)))
            .and_then(|v| v.checked_add(u128::from(anchor_sats) * 1_000 * 100))
            .ok_or_else(|| anyhow!("network fee overflows"))?;
        let denominator = 1_000 * 100 * players;
        u64::try_from(numerator.div_ceil(denominator)).map_err(|_| anyhow!("network fee overflows"))
    }

    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.pool_players == 0
            || self.conf_target == 0
            || self.min_sat_per_vb == 0
            || self.multiplier_percent == 0
        {
            return Err(anyhow!(
                "network_fee_settings.pool_players, multiplier_percent, conf_target and \
                 min_sat_per_vb must be at least 1"
            ));
        }
        if self.base_vbytes == 0 && self.vbytes_per_player == 0 {
            return Err(anyhow!(
                "network_fee_settings needs base_vbytes or vbytes_per_player"
            ));
        }
        // The largest fee it can compute must not overflow, at any rate LND could report.
        self.fee_sats_for_anchor(1_000_000.0, NEW_ANCHOR_VBYTES, NEW_ANCHOR_SATS)?;
        Ok(())
    }

    /// Whether a ticket with `network_fee_sats` for an `entry_fee_sats` entry is refused: the fee
    /// is more than `pause_above_entry_bps` of the entry.
    pub fn pauses(&self, network_fee_sats: u64, entry_fee_sats: u64) -> bool {
        self.enabled
            && self.pause_above_entry_bps > 0
            && u128::from(network_fee_sats) * 10_000
                > u128::from(entry_fee_sats) * u128::from(self.pause_above_entry_bps)
    }
}

/// Fee-bumping the coordinator's own settlement transactions through their pay-to-anchor
/// outputs: the outcome, expiry and split transactions of contracts built since dlctix 0.2.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CpfpSettings {
    pub enabled: bool,
    pub after_secs: u64,
    pub conf_target: u16,
    pub urgent_conf_target: u16,
    pub urgent_within_secs: u64,
    pub max_fee_percent: u64,
}

impl Default for CpfpSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            after_secs: 1_800,
            conf_target: 6,
            urgent_conf_target: 1,
            urgent_within_secs: 6 * 3_600,
            max_fee_percent: 10,
        }
    }
}

impl CpfpSettings {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if self.conf_target == 0 || self.urgent_conf_target == 0 {
            return Err(anyhow!(
                "cpfp_settings confirmation targets must be at least one block"
            ));
        }
        if self.urgent_conf_target > self.conf_target {
            return Err(anyhow!(
                "cpfp_settings.urgent_conf_target must not exceed conf_target"
            ));
        }
        if !(1..=100).contains(&self.max_fee_percent) {
            return Err(anyhow!(
                "cpfp_settings.max_fee_percent must be between 1 and 100"
            ));
        }
        Ok(())
    }
}

/// The check an Arkade pool passes before its contract is built.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KickoffCheckSettings {
    pub enabled: bool,
    pub routing_and_liquidity_bps: u64,
    pub min_players: u64,
    pub small_pools_max_sat_per_vb: u64,
    /// How long after registration closes a failing pool waits for fees to fall before it is
    /// cancelled.
    pub fee_wait_secs: u64,
}

impl Default for KickoffCheckSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            routing_and_liquidity_bps: 50,
            min_players: 5,
            small_pools_max_sat_per_vb: 2,
            fee_wait_secs: 3600,
        }
    }
}

impl KickoffCheckSettings {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if self.routing_and_liquidity_bps > 10_000 {
            return Err(anyhow!(
                "kickoff_check_settings.routing_and_liquidity_bps exceeds the pot"
            ));
        }
        Ok(())
    }

    /// The fewest players a pool may start with at `sat_per_vb`: its terms' `template_min` while
    /// fees are at most `small_pools_max_sat_per_vb`, otherwise at least `min_players`.
    pub fn min_players_at(&self, template_min: u64, sat_per_vb: u64) -> u64 {
        if !self.enabled || sat_per_vb <= self.small_pools_max_sat_per_vb {
            template_min
        } else {
            template_min.max(self.min_players)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DBSettings {
    pub data_folder: String,
    pub read_max_connections: u32,
    pub read_min_connections: u32,
    pub write_max_connections: u32,
    pub write_min_connections: u32,
    pub idle_timeout_secs: u64,
    pub acquire_timeout_secs: u64,
    pub sqlite_config: SqliteConfigSerde,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SqliteConfigSerde {
    pub mode: String,
    pub cache: String,
    pub busy_timeout_ms: u32,
    pub journal_mode: String,
    pub synchronous: String,
    pub cache_size: i32,
    pub foreign_keys: bool,
    pub wal_autocheckpoint: Option<u32>,
    pub temp_store: String,
    pub mmap_size: Option<u64>,
    pub page_size: Option<u32>,
}

impl Default for DBSettings {
    fn default() -> Self {
        DBSettings {
            data_folder: String::from("./data"),
            read_max_connections: 12,
            read_min_connections: 2,
            write_max_connections: 1,
            write_min_connections: 1,
            idle_timeout_secs: 600,   // 10 minutes
            acquire_timeout_secs: 15, // 15 seconds
            sqlite_config: SqliteConfigSerde::default(),
        }
    }
}

impl Default for SqliteConfigSerde {
    fn default() -> Self {
        Self {
            mode: "ReadWriteCreate".to_string(),
            cache: "Private".to_string(),
            busy_timeout_ms: 5000,
            journal_mode: "WAL".to_string(),
            synchronous: "NORMAL".to_string(),
            cache_size: 1000000,
            foreign_keys: true,
            wal_autocheckpoint: Some(1000),
            temp_store: "Memory".to_string(),
            mmap_size: Some(268435456), // 256MB
            page_size: Some(4096),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LnSettings {
    /// Url to find the lnd lightning node's REST api
    pub base_url: String,
    /// File path to the lnd macaroon that has the needed permissions
    pub macaroon_file_path: String,
    /// Optional file path to the lnd tls cert (typically only used in local development, with self signed certs)
    pub tls_cert_path: Option<String>,
    /// Accept any TLS certificate from LND. Only for local development against a
    /// self-signed cert without matching SANs; refused on mainnet, because the
    /// admin macaroon travels on this connection.
    #[serde(default)]
    pub dangerous_accept_invalid_tls: bool,
    /// Interval in seconds to check for new invoices while the invoice subscription is down
    pub invoice_watch_interval: u64,
    /// Interval in seconds to check for new invoices while the invoice subscription is up;
    /// the check only reconciles events the subscription missed
    #[serde(default = "default_watch_interval_subscribed")]
    pub invoice_watch_interval_subscribed: u64,
    /// Interval in seconds to check for new payouts while the payment subscription is down
    pub payout_watch_interval: u64,
    /// Interval in seconds to check for new payouts while the payment subscription is up;
    /// the check only reconciles events the subscription missed
    #[serde(default = "default_watch_interval_subscribed")]
    pub payout_watch_interval_subscribed: u64,
    /// Enable mock LN client for E2E testing (no real LND required)
    #[serde(default)]
    pub mock_enabled: bool,
    /// Auto-accept invoices after this many seconds (only when mock_enabled=true)
    /// If not set, invoices must be manually accepted via test endpoints
    #[serde(default)]
    pub mock_auto_accept_secs: Option<u64>,
}

impl Default for LnSettings {
    fn default() -> Self {
        LnSettings {
            base_url: String::from("https://localhost:9095"),
            macaroon_file_path: String::from("./creds/admin.macaroon"),
            tls_cert_path: Some(String::from("./creds/tls.cert")),
            dangerous_accept_invalid_tls: false,
            invoice_watch_interval: 5,
            invoice_watch_interval_subscribed: default_watch_interval_subscribed(),
            payout_watch_interval: 5,
            payout_watch_interval_subscribed: default_watch_interval_subscribed(),
            mock_enabled: false,
            mock_auto_accept_secs: None,
        }
    }
}

fn default_watch_interval_subscribed() -> u64 {
    60
}

impl LnSettings {
    pub fn validate(&self, network: Network) -> Result<(), anyhow::Error> {
        if !self.mock_enabled
            && network == Network::Bitcoin
            && reqwest::Url::parse(&self.base_url)?.scheme() != "https"
        {
            return Err(anyhow!("ln_settings.base_url must use HTTPS on mainnet"));
        }
        if self.dangerous_accept_invalid_tls && network == Network::Bitcoin {
            return Err(anyhow!(
                "ln_settings.dangerous_accept_invalid_tls is refused on mainnet"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeymeldSettings {
    /// Require payout escrow for new competitions. Existing competitions retain their original protocol.
    #[serde(default)]
    pub automatic_payouts: bool,
    /// Fee ceiling signed by entrants before they pay for a ticket.
    #[serde(default = "default_automatic_payout_fee_ceiling")]
    pub automatic_payout_max_fee_rate_sat_vb: u64,
    /// Trusted Nitro PCR measurements from the reviewed enclave build; PCR0 or PCR8 is required when enabled.
    #[serde(default, with = "pcr_measurements")]
    pub trusted_pcrs: BTreeMap<u16, String>,
    /// URL of the Keymeld gateway server
    pub gateway_url: String,
    /// Gateway URL reachable by browsers for fresh enclave attestation.
    #[serde(default)]
    pub public_gateway_url: Option<String>,
    /// Trust simulated enclaves that produce no Nitro attestation, as in local
    /// development and Moto-backed staging. Refused on mainnet and alongside
    /// pinned measurements; forwarded to browsers in the ticket response.
    #[serde(default)]
    pub dangerous_trust_unattested_enclaves: bool,
    /// Whether Keymeld integration is enabled
    pub enabled: bool,
    /// Expiration time in seconds for keygen sessions
    pub keygen_session_expiry_secs: u64,
    /// Expiration time in seconds for signing sessions
    pub signing_session_expiry_secs: u64,
    /// Maximum polling attempts for session completion
    pub max_polling_attempts: u32,
    /// Initial polling delay in milliseconds
    pub initial_polling_delay_ms: u64,
    /// Maximum polling delay in milliseconds
    pub max_polling_delay_ms: u64,
    /// Polling backoff multiplier
    pub polling_backoff_multiplier: f64,
    /// How new confidential protocol checkpoints are written. Only `COORDINATOR_PROTOCOL_PARTS`
    /// sets it; see [`KeymeldSettings::apply_protocol_parts_env`].
    #[serde(skip)]
    pub checkpoint_format: CheckpointFormat,
}

/// How the coordinator writes confidential protocol checkpoints. It reads every format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckpointFormat {
    /// Format 1: one encrypted JSON document.
    #[default]
    Monolithic,
    /// Format 2: an encrypted manifest over compressed, encrypted parts.
    Parts,
    /// Format 3: the parts of format 2, under a manifest kept in compressed, encrypted nodes
    /// and an encrypted root, so a write stores what changed instead of the whole manifest.
    Tree,
}

fn default_automatic_payout_fee_ceiling() -> u64 {
    100
}

impl Default for KeymeldSettings {
    fn default() -> Self {
        KeymeldSettings {
            automatic_payouts: false,
            automatic_payout_max_fee_rate_sat_vb: default_automatic_payout_fee_ceiling(),
            trusted_pcrs: BTreeMap::new(),
            gateway_url: String::from("http://localhost:8080"),
            public_gateway_url: None,
            dangerous_trust_unattested_enclaves: false,
            enabled: false,
            keygen_session_expiry_secs: 3600,
            signing_session_expiry_secs: 300,
            max_polling_attempts: 60,
            initial_polling_delay_ms: 500,
            max_polling_delay_ms: 5000,
            polling_backoff_multiplier: 1.5,
            checkpoint_format: CheckpointFormat::Monolithic,
        }
    }
}

impl KeymeldSettings {
    /// The gateway browsers call for fresh enclave attestation: the public
    /// URL when one is set, otherwise the one the coordinator uses.
    pub fn browser_gateway_url(&self) -> &str {
        self.public_gateway_url
            .as_deref()
            .unwrap_or(&self.gateway_url)
    }

    /// Apply `COORDINATOR_PROTOCOL_PARTS`: unset, `0` or `false` writes format 1, `1` or
    /// `true` writes format 2, and `tree` writes format 3. Any other value is refused, so a
    /// mistyped value stops startup instead of silently choosing a format.
    pub fn apply_protocol_parts_env(&mut self, value: Option<String>) -> Result<(), anyhow::Error> {
        self.checkpoint_format = match value.as_deref() {
            None | Some("0" | "false") => CheckpointFormat::Monolithic,
            Some("1" | "true") => CheckpointFormat::Parts,
            Some("tree") => CheckpointFormat::Tree,
            Some(other) => {
                return Err(anyhow!(
                    "{PROTOCOL_PARTS_ENV} must be unset, 0, false, 1, true or tree, not {other:?}"
                ))
            }
        };
        Ok(())
    }

    pub fn validate(&self, network: Network) -> Result<(), anyhow::Error> {
        if self.automatic_payouts && !self.enabled {
            return Err(anyhow!("Automatic payouts require Keymeld"));
        }
        if self.automatic_payout_max_fee_rate_sat_vb == 0
            || bitcoin::FeeRate::from_sat_per_vb(self.automatic_payout_max_fee_rate_sat_vb)
                .is_none()
        {
            return Err(anyhow!("Invalid automatic payout fee ceiling"));
        }
        if !self.enabled {
            return Ok(());
        }
        if self.dangerous_trust_unattested_enclaves {
            if network == Network::Bitcoin {
                return Err(anyhow!(
                    "keymeld_settings.dangerous_trust_unattested_enclaves is refused on mainnet"
                ));
            }
            if !self.trusted_pcrs.is_empty() {
                return Err(anyhow!(
                    "keymeld_settings.trusted_pcrs must be empty when trusting unattested enclaves"
                ));
            }
        } else if self.trusted_pcrs.is_empty() {
            return Err(anyhow!(
                "keymeld_settings.trusted_pcrs must pin PCR0 or PCR8; set dangerous_trust_unattested_enclaves only for simulated enclaves"
            ));
        }
        Ok(())
    }
}

mod pcr_measurements {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S>(values: &BTreeMap<u16, String>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        values
            .iter()
            .map(|(index, value)| (index.to_string(), value))
            .collect::<BTreeMap<_, _>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<u16, String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        BTreeMap::<String, String>::deserialize(deserializer)?
            .into_iter()
            .map(|(index, value)| {
                index
                    .parse()
                    .map(|index| (index, value))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BitcoinSettings {
    /// On-chain network to use
    pub network: Network,
    /// Electrum server (electrs) used for chain lookups LND cannot answer,
    /// such as escrow and outcome transactions: "tcp://host:50001" or "ssl://host:50002"
    pub electrum_url: String,
    /// Optional public block explorer, such as `https://mempool.space`.
    #[serde(default)]
    pub explorer_url: Option<String>,
    /// Path to the coordinator's private key (can be the same as the nostr private key file).
    /// It signs DLC escrow inputs and nostr events; the on-chain wallet itself lives in LND.
    pub seed_path: String,
    /// Frequency in seconds for how often to refresh block data with on-chain
    pub refresh_blocks_secs: u64,
    /// Frequency in seconds of the same refresh while the Electrum block header
    /// subscription is up; a new block also triggers a refresh at once
    #[serde(default = "default_refresh_blocks_secs_subscribed")]
    pub refresh_blocks_secs_subscribed: u64,
    /// Enable mock Bitcoin client for E2E testing (no real Bitcoin infrastructure required)
    #[serde(default)]
    pub mock_enabled: bool,
}

fn default_refresh_blocks_secs_subscribed() -> u64 {
    120
}

impl Default for BitcoinSettings {
    fn default() -> Self {
        BitcoinSettings {
            network: Network::Regtest,
            electrum_url: String::from("tcp://127.0.0.1:50001"),
            explorer_url: None,
            seed_path: String::from("./creds/coordinator_private_key.pem"),
            refresh_blocks_secs: 15,
            refresh_blocks_secs_subscribed: default_refresh_blocks_secs_subscribed(),
            mock_enabled: false,
        }
    }
}

/// What settle-only mode does with a competition that has not kicked off yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleOnlyUnstarted {
    /// Cancel it before its contract is built, and refund its entries.
    #[default]
    Refund,
    /// Kick it off as usual once its paid entries are in.
    Kickoff,
}

/// How competition runners pace their work.
#[derive(Debug, Clone)]
pub struct Pacing {
    /// The longest a waiting competition sleeps before it is checked again, unless its state
    /// says otherwise.
    pub idle: Duration,
    /// How often the sweep starts missing runners and cleans up dead competitions.
    pub sweep: Duration,
    /// How long a lease lasts without renewal. Runners renew at a third of this.
    pub lease_ttl: Duration,
    /// How often a runner retries a lease another coordinator holds.
    pub lease_retry: Duration,
    /// The longest backoff after repeated failed steps.
    pub max_backoff: Duration,
    /// How many steps run at once across all competitions.
    pub max_concurrent_steps: usize,
    /// How many immediate steps a runner takes before it yields.
    pub max_immediate_steps: usize,
    /// How often a coordinator picks up wakes another coordinator recorded.
    pub wake_poll: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(15),
            sweep: Duration::from_secs(60),
            lease_ttl: Duration::from_secs(30),
            lease_retry: Duration::from_secs(2),
            max_backoff: Duration::from_secs(300),
            max_concurrent_steps: 8,
            max_immediate_steps: 10,
            wake_poll: Duration::from_secs(1),
        }
    }
}

/// The feedback form and its alerts. Off by default.
///
/// Each key can also be set by an environment variable, which wins: `COORDINATOR_FEEDBACK_`
/// and the key in capitals, for example `COORDINATOR_FEEDBACK_NTFY_URL`. Without an ntfy URL
/// messages are stored and shown on the operator's Feedback page, and no alert is sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackSettings {
    pub enabled: bool,
    /// The ntfy server alerts are posted to, for example `https://ntfy.example.com`.
    pub ntfy_url: Option<String>,
    pub ntfy_topic: String,
    /// File holding an ntfy access token allowed to publish to the topic.
    pub ntfy_token_file: Option<String>,
    /// Sent as ntfy's `Email` header, so the server emails a copy too.
    pub notify_email: Option<String>,
    /// The operator origin alerts link to, for example `https://admin.example.com:9443`.
    pub admin_url: Option<String>,
}

impl Default for FeedbackSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            ntfy_url: None,
            ntfy_topic: String::from("feedback"),
            ntfy_token_file: None,
            notify_email: None,
            admin_url: None,
        }
    }
}

impl FeedbackSettings {
    /// Apply the `COORDINATOR_FEEDBACK_*` variables `var` finds. An empty value unsets an
    /// optional key.
    pub fn apply_env(&mut self, var: impl Fn(&str) -> Option<String>) -> Result<(), anyhow::Error> {
        let var = |key: &str| var(&format!("{FEEDBACK_ENV_PREFIX}{key}"));
        if let Some(enabled) = var("ENABLED") {
            self.enabled = match enabled.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" | "" => false,
                other => {
                    return Err(anyhow!(
                        "{FEEDBACK_ENV_PREFIX}ENABLED must be true or false, not {other:?}"
                    ))
                }
            };
        }
        let optional = |value: String| Some(value.trim().to_owned()).filter(|v| !v.is_empty());
        if let Some(value) = var("NTFY_URL") {
            self.ntfy_url = optional(value);
        }
        if let Some(value) = var("NTFY_TOPIC").and_then(optional) {
            self.ntfy_topic = value;
        }
        if let Some(value) = var("NTFY_TOKEN_FILE") {
            self.ntfy_token_file = optional(value);
        }
        if let Some(value) = var("NOTIFY_EMAIL") {
            self.notify_email = optional(value);
        }
        if let Some(value) = var("ADMIN_URL") {
            self.admin_url = optional(value);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.ntfy_topic.is_empty()
            || self.ntfy_topic.len() > 64
            || !self
                .ntfy_topic
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(anyhow!(
                "feedback.ntfy_topic must be 1-64 letters, digits, - or _"
            ));
        }
        for (key, url) in [
            ("feedback.ntfy_url", &self.ntfy_url),
            ("feedback.admin_url", &self.admin_url),
        ] {
            if let Some(url) = url {
                let parsed = reqwest::Url::parse(url).map_err(|e| anyhow!("{key}: {e}"))?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || !parsed.username().is_empty()
                {
                    return Err(anyhow!(
                        "{key} must be an http(s) URL without credentials, query or fragment"
                    ));
                }
            }
        }
        if let Some(email) = &self.notify_email {
            if email.len() > 254 || email.contains(char::is_whitespace) || !email.contains('@') {
                return Err(anyhow!("feedback.notify_email is not an email address"));
            }
        }
        Ok(())
    }
}

/// Where the operator's Visitors page reads visitor logs: a Grafana-shaped base URL whose
/// `query_path` answers Loki's `query_range`. Unset, the page says logs are not configured.
/// Environment variables win: `COORDINATOR_LOGS_URL`, `COORDINATOR_LOGS_QUERY_PATH` and
/// `COORDINATOR_LOGS_EXPLORE_URL`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogsSettings {
    pub url: Option<String>,
    pub query_path: String,
    /// The operator's Grafana, for "Open in Explore" links.
    pub explore_url: Option<String>,
}

impl Default for LogsSettings {
    fn default() -> Self {
        Self {
            url: None,
            query_path: String::from(DEFAULT_LOGS_QUERY_PATH),
            explore_url: None,
        }
    }
}

impl LogsSettings {
    pub fn apply_env(&mut self, var: impl Fn(&str) -> Option<String>) {
        let optional = |value: String| Some(value.trim().to_owned()).filter(|v| !v.is_empty());
        if let Some(value) = var("COORDINATOR_LOGS_URL") {
            self.url = optional(value);
        }
        if let Some(value) = var("COORDINATOR_LOGS_QUERY_PATH").and_then(optional) {
            self.query_path = value;
        }
        if let Some(value) = var("COORDINATOR_LOGS_EXPLORE_URL") {
            self.explore_url = optional(value);
        }
    }

    pub fn validate(&self) -> Result<(), anyhow::Error> {
        if !self.query_path.starts_with('/')
            || self.query_path.contains(['?', '#'])
            || self.query_path.contains("..")
        {
            return Err(anyhow!(
                "admin_settings.logs.query_path must be an absolute path without a query"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn pow_defaults_and_validation() {
        let defaults = PowSettings::default();
        assert!(!defaults.enabled);
        assert_eq!(
            (defaults.base_bits, defaults.max_bits, defaults.step_signups),
            (18, 22, 200)
        );
        let enabled = PowSettings {
            enabled: true,
            ..defaults
        };
        enabled.validate().unwrap();
        for invalid in [
            PowSettings {
                max_bits: MAX_POW_BITS + 1,
                ..enabled.clone()
            },
            PowSettings {
                base_bits: 23,
                ..enabled.clone()
            },
            PowSettings {
                step_signups: 0,
                ..enabled.clone()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
            // Nothing is checked while proofs are off.
            PowSettings {
                enabled: false,
                ..invalid
            }
            .validate()
            .unwrap();
        }
    }

    #[test]
    fn defaults_bump_and_settings_are_checked() {
        let defaults = CpfpSettings::default();
        assert!(defaults.enabled);
        defaults.validate().unwrap();
        let parsed: CpfpSettings = toml::from_str("enabled = false\nconf_target = 3").unwrap();
        assert!(!parsed.enabled);
        assert_eq!(parsed.conf_target, 3);
        assert_eq!(parsed.max_fee_percent, defaults.max_fee_percent);
        for invalid in [
            CpfpSettings {
                conf_target: 0,
                ..CpfpSettings::default()
            },
            CpfpSettings {
                urgent_conf_target: 12,
                ..CpfpSettings::default()
            },
            CpfpSettings {
                max_fee_percent: 0,
                ..CpfpSettings::default()
            },
            CpfpSettings {
                max_fee_percent: 101,
                ..CpfpSettings::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn trusted_measurements_round_trip_through_operator_toml() {
        let settings = KeymeldSettings {
            trusted_pcrs: BTreeMap::from([(0, "ab".repeat(48)), (8, "cd".repeat(48))]),
            public_gateway_url: Some("https://keymeld.example.com".into()),
            ..KeymeldSettings::default()
        };
        let text = toml::to_string(&settings).unwrap();
        let parsed: KeymeldSettings = toml::from_str(&text).unwrap();
        assert_eq!(parsed.trusted_pcrs, settings.trusted_pcrs);
        assert_eq!(parsed.public_gateway_url, settings.public_gateway_url);
    }

    #[test]
    fn protocol_parts_variable_selects_the_checkpoint_format_or_stops_startup() {
        let selected = |value: Option<&str>| {
            let mut settings = KeymeldSettings::default();
            settings
                .apply_protocol_parts_env(value.map(String::from))
                .map(|()| settings.checkpoint_format)
        };
        assert_eq!(selected(None).unwrap(), CheckpointFormat::Monolithic);
        for value in ["0", "false"] {
            assert_eq!(selected(Some(value)).unwrap(), CheckpointFormat::Monolithic);
        }
        for value in ["1", "true"] {
            assert_eq!(selected(Some(value)).unwrap(), CheckpointFormat::Parts);
        }
        assert_eq!(selected(Some("tree")).unwrap(), CheckpointFormat::Tree);
        // These once fell back to format 1 without a word.
        for value in ["", "yes", "TRUE", " 1", "2", "3", "Tree", "tree "] {
            let refused = selected(Some(value)).unwrap_err();
            assert!(
                refused.to_string().contains(PROTOCOL_PARTS_ENV),
                "{refused}"
            );
        }
        // Only the variable chooses the format, never the settings file.
        let text = toml::to_string(&KeymeldSettings::default()).unwrap();
        let parsed: KeymeldSettings =
            toml::from_str(&format!("checkpoint_format = \"Parts\"\n{text}")).unwrap();
        assert_eq!(parsed.checkpoint_format, CheckpointFormat::Monolithic);
    }

    #[test]
    fn browsers_use_the_public_gateway_when_there_is_one() {
        let mut settings = KeymeldSettings {
            gateway_url: "http://keymeld.internal:8080".into(),
            ..KeymeldSettings::default()
        };
        assert_eq!(
            settings.browser_gateway_url(),
            "http://keymeld.internal:8080"
        );
        settings.public_gateway_url = Some("https://keymeld.example.com".into());
        assert_eq!(
            settings.browser_gateway_url(),
            "https://keymeld.example.com"
        );
    }

    #[test]
    fn simulation_trust_is_explicit_and_refused_on_mainnet_or_with_pins() {
        let simulation = KeymeldSettings {
            enabled: true,
            dangerous_trust_unattested_enclaves: true,
            ..KeymeldSettings::default()
        };
        let parsed: KeymeldSettings =
            toml::from_str(&toml::to_string(&simulation).unwrap()).unwrap();
        assert!(parsed.dangerous_trust_unattested_enclaves);
        let mut without_flag = toml::to_string(&simulation).unwrap();
        without_flag = without_flag
            .lines()
            .filter(|line| !line.starts_with("dangerous_trust_unattested_enclaves"))
            .collect::<Vec<_>>()
            .join("\n");
        let legacy: KeymeldSettings = toml::from_str(&without_flag).unwrap();
        assert!(!legacy.dangerous_trust_unattested_enclaves);

        assert!(simulation.validate(Network::Regtest).is_ok());
        assert!(simulation.validate(Network::Signet).is_ok());
        assert!(simulation.validate(Network::Bitcoin).is_err());
        let pinned_and_unattested = KeymeldSettings {
            trusted_pcrs: BTreeMap::from([(0, "ab".repeat(48))]),
            ..simulation
        };
        assert!(pinned_and_unattested.validate(Network::Regtest).is_err());

        let unpinned = KeymeldSettings {
            enabled: true,
            ..KeymeldSettings::default()
        };
        assert!(unpinned.validate(Network::Regtest).is_err());
        let pinned = KeymeldSettings {
            trusted_pcrs: BTreeMap::from([(0, "ab".repeat(48))]),
            ..unpinned
        };
        assert!(pinned.validate(Network::Bitcoin).is_ok());
        assert!(KeymeldSettings::default()
            .validate(Network::Bitcoin)
            .is_ok());
    }

    #[test]
    fn unverified_lnd_tls_is_refused_on_mainnet_only() {
        let unverified = LnSettings {
            dangerous_accept_invalid_tls: true,
            ..Default::default()
        };
        assert!(unverified.validate(Network::Bitcoin).is_err());
        assert!(unverified.validate(Network::Signet).is_ok());
        assert!(LnSettings::default().validate(Network::Bitcoin).is_ok());
    }

    #[test]
    fn plaintext_lnd_connections_are_refused_on_mainnet() {
        let plaintext = LnSettings {
            base_url: "http://localhost:9095".into(),
            ..Default::default()
        };
        assert!(plaintext.validate(Network::Bitcoin).is_err());
        assert!(plaintext.validate(Network::Signet).is_ok());
        assert!(LnSettings::default().validate(Network::Bitcoin).is_ok());
    }

    #[test]
    fn feedback_is_off_by_default_and_read_from_toml_and_the_environment() {
        let defaults = FeedbackSettings::default();
        assert!(!defaults.enabled);
        assert_eq!(defaults.ntfy_topic, "feedback");
        assert!(defaults.validate().is_ok());

        let mut settings: FeedbackSettings =
            toml::from_str("enabled = true\nntfy_url = \"https://ntfy.example.com\"\n").unwrap();
        assert!(settings.enabled);
        assert_eq!(settings.ntfy_topic, "feedback");
        settings
            .apply_env(env(&[
                ("COORDINATOR_FEEDBACK_NTFY_TOPIC", "feedback-test"),
                ("COORDINATOR_FEEDBACK_NTFY_URL", ""),
                (
                    "COORDINATOR_FEEDBACK_ADMIN_URL",
                    "https://admin.example.com:9443",
                ),
                ("COORDINATOR_FEEDBACK_NOTIFY_EMAIL", "ops@example.com"),
            ]))
            .unwrap();
        assert_eq!(settings.ntfy_topic, "feedback-test");
        assert_eq!(settings.ntfy_url, None);
        assert_eq!(
            settings.admin_url.as_deref(),
            Some("https://admin.example.com:9443")
        );
        assert!(settings.validate().is_ok());

        settings
            .apply_env(env(&[("COORDINATOR_FEEDBACK_ENABLED", "false")]))
            .unwrap();
        assert!(!settings.enabled);
        assert!(settings
            .apply_env(env(&[("COORDINATOR_FEEDBACK_ENABLED", "maybe")]))
            .is_err());
    }

    #[test]
    fn bad_feedback_settings_are_refused_when_enabled() {
        for bad in [
            FeedbackSettings {
                ntfy_topic: "a/b".into(),
                ..FeedbackSettings::default()
            },
            FeedbackSettings {
                ntfy_url: Some("ftp://ntfy.example.com".into()),
                ..FeedbackSettings::default()
            },
            FeedbackSettings {
                admin_url: Some("https://user:pw@admin.example.com".into()),
                ..FeedbackSettings::default()
            },
            FeedbackSettings {
                notify_email: Some("not an email".into()),
                ..FeedbackSettings::default()
            },
        ] {
            assert!(bad.validate().is_ok(), "ignored while disabled");
            let enabled = FeedbackSettings {
                enabled: true,
                ..bad
            };
            assert!(enabled.validate().is_err(), "{enabled:?}");
        }
    }

    #[test]
    fn logs_settings_default_to_the_visitors_datasource() {
        let mut logs = LogsSettings::default();
        assert_eq!(logs.url, None);
        assert_eq!(logs.query_path, DEFAULT_LOGS_QUERY_PATH);
        logs.apply_env(env(&[
            ("COORDINATOR_LOGS_URL", "https://monitoring.example.com"),
            (
                "COORDINATOR_LOGS_EXPLORE_URL",
                "https://grafana.example.com",
            ),
        ]));
        assert_eq!(logs.url.as_deref(), Some("https://monitoring.example.com"));
        assert!(logs.validate().is_ok());
        logs.query_path = "/x?y=1".into();
        assert!(logs.validate().is_err());
    }

    #[test]
    fn paid_out_signing_state_is_kept_by_default_with_a_three_day_period() {
        let defaults = SigningStateSettings::default();
        assert!(!defaults.delete_paid_out);
        assert_eq!(defaults.paid_out_retention_days, 3);
        assert_eq!(defaults.grace_secs(), 3 * 24 * 60 * 60);
    }

    #[test]
    fn retention_must_be_between_a_day_and_ten_years() {
        for days in [1, 3, MAX_PAID_OUT_RETENTION_DAYS] {
            let settings = SigningStateSettings {
                paid_out_retention_days: days,
                ..SigningStateSettings::default()
            };
            assert!(settings.validate().is_ok(), "{days}");
        }
        for days in [0, MAX_PAID_OUT_RETENTION_DAYS + 1] {
            let settings = SigningStateSettings {
                paid_out_retention_days: days,
                ..SigningStateSettings::default()
            };
            let refused = settings.validate().unwrap_err();
            assert!(
                refused.to_string().contains("paid_out_retention_days"),
                "{refused}"
            );
        }
    }

    #[test]
    fn recovery_settings_validation_and_retention() {
        let recovery = RecoverySettings {
            enabled: true,
            relays: vec!["wss://relay.example.com".into()],
            ..RecoverySettings::default()
        };
        assert!(recovery.validate("./creds/other.pem").is_ok());
        assert!(recovery.validate(&recovery.key_file).is_err());
        assert_eq!(
            recovery.retention(),
            Retention {
                delete_settled: true,
                grace_secs: 7 * 24 * 60 * 60,
            }
        );
    }
}
