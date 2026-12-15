use anyhow::anyhow;
use bitcoin::Network;
use fern::colors::{Color, ColoredLevelConfig};
use log::LevelFilter;
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
};
use time::{format_description::well_known::Iso8601, OffsetDateTime};

pub use coordinator_config::{
    BitcoinSettings, CheckpointFormat, CpfpSettings, DBSettings, FeedbackSettings, KeymeldSettings,
    KickoffCheckSettings, LnSettings, LogsSettings, MonitoringSettings, NetworkFeeSettings, Pacing,
    PowSettings, RecoverySettings, Retention, SettleOnlyUnstarted, SigningStateSettings,
    SqliteConfigSerde, DEFAULT_ARKADE_OUTAGE_SECS, DEFAULT_ESCROW_EXPIRY_MARGIN_SECS,
    DEFAULT_REFUND_AFTER_START_SECS, PROTOCOL_PARTS_ENV,
};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Settings {
    pub config: Option<String>,
    pub level: Option<String>,
    pub db_settings: DBSettings,
    pub api_settings: APISettings,
    pub ui_settings: UISettings,
    pub coordinator_settings: CoordinatorSettings,
    pub bitcoin_settings: BitcoinSettings,
    pub ln_settings: LnSettings,
    pub keymeld_settings: KeymeldSettings,
    #[serde(default)]
    pub admin_settings: AdminSettings,
    #[serde(default)]
    pub ark_settings: ArkSettings,
    #[serde(default)]
    pub metrics_settings: MetricsSettings,
    #[serde(default)]
    pub network_fee_settings: NetworkFeeSettings,
    #[serde(default)]
    pub cpfp_settings: CpfpSettings,
    #[serde(default)]
    pub kickoff_check_settings: KickoffCheckSettings,
    #[serde(default, rename = "recovery")]
    pub recovery_settings: RecoverySettings,
    #[serde(default, rename = "signing_state")]
    pub signing_state_settings: SigningStateSettings,
    #[serde(default, rename = "pow")]
    pub pow_settings: PowSettings,
    #[serde(default)]
    pub http_context: HttpContextSettings,
    #[serde(default)]
    pub telemetry: TelemetrySettings,
    #[serde(default, rename = "feedback")]
    pub feedback_settings: FeedbackSettings,
    #[serde(default, rename = "mainnet_signup")]
    pub mainnet_signup_settings: MainnetSignupSettings,
}

/// Environment variable that sets `http_context.trusted_proxies`, overriding the file.
pub const TRUSTED_PROXIES_ENV: &str = "COORDINATOR_TRUSTED_PROXIES";
/// Environment variable that sets `http_context.client_ip_header`, overriding the file.
pub const CLIENT_IP_HEADER_ENV: &str = "COORDINATOR_CLIENT_IP_HEADER";

/// Who may vouch for a request's client address and id. See docs/REQUEST_CONTEXT.md.
///
/// A request whose TCP peer is in `trusted_proxies` takes its client address from
/// `client_ip_header` and its request id from `X-Request-Id`. Every other request is logged
/// with the peer address and a fresh id. Nobody is trusted by default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpContextSettings {
    /// Addresses or CIDR ranges of the reverse proxies in front of the listeners.
    pub trusted_proxies: Vec<String>,
    /// The header a trusted proxy puts the client address in.
    pub client_ip_header: String,
}

impl Default for HttpContextSettings {
    fn default() -> Self {
        Self {
            trusted_proxies: Vec::new(),
            client_ip_header: String::from("X-Real-IP"),
        }
    }
}

impl HttpContextSettings {
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        for proxy in &self.trusted_proxies {
            crate::api::request_context::Cidr::parse(proxy)
                .map_err(|e| anyhow!("http_context.trusted_proxies: {e}"))?;
        }
        let header = self.client_ip_header.trim();
        axum::http::HeaderName::try_from(header)
            .map_err(|_| anyhow!("http_context.client_ip_header is not a header name"))?;
        // Clients can send these themselves, and the first one may hold a list.
        if ["x-forwarded-for", "cf-connecting-ip", "forwarded"]
            .iter()
            .any(|name| header.eq_ignore_ascii_case(name))
        {
            return Err(anyhow!(
                "http_context.client_ip_header must be a header the proxy overwrites, such as X-Real-IP"
            ));
        }
        Ok(())
    }

    /// Apply `COORDINATOR_TRUSTED_PROXIES` (comma-separated; empty trusts nobody) and
    /// `COORDINATOR_CLIENT_IP_HEADER`, when set.
    pub fn apply_env_overrides(
        &mut self,
        trusted_proxies: Option<String>,
        client_ip_header: Option<String>,
    ) {
        if let Some(value) = trusted_proxies {
            self.trusted_proxies = value
                .split(',')
                .map(str::trim)
                .filter(|proxy| !proxy.is_empty())
                .map(str::to_owned)
                .collect();
        }
        if let Some(value) = client_ip_header.filter(|value| !value.trim().is_empty()) {
            self.client_ip_header = value.trim().to_owned();
        }
    }
}

#[cfg(test)]
mod http_context_settings_tests {
    use super::*;

    #[test]
    fn nobody_is_trusted_unless_configured() {
        let settings = HttpContextSettings::default();
        assert!(settings.trusted_proxies.is_empty());
        assert_eq!(settings.client_ip_header, "X-Real-IP");
        settings.validate().unwrap();

        let text = toml::to_string(&Settings::default()).unwrap();
        let without: String = text.split("[http_context]").next().unwrap().to_string();
        let parsed: Settings = toml::from_str(&without).unwrap();
        assert_eq!(parsed.http_context, HttpContextSettings::default());
    }

    #[test]
    fn environment_overrides_the_proxies_and_header() {
        let mut settings = HttpContextSettings::default();
        settings.apply_env_overrides(
            Some("127.0.0.1, 10.0.0.0/8,".into()),
            Some("X-Client-IP".into()),
        );
        assert_eq!(settings.trusted_proxies, vec!["127.0.0.1", "10.0.0.0/8"]);
        assert_eq!(settings.client_ip_header, "X-Client-IP");
        settings.validate().unwrap();

        settings.apply_env_overrides(Some(String::new()), None);
        assert!(settings.trusted_proxies.is_empty());
        assert_eq!(settings.client_ip_header, "X-Client-IP");

        settings.trusted_proxies = vec!["proxy.local".into()];
        assert!(settings.validate().is_err());
        settings.trusted_proxies.clear();
        settings.client_ip_header = "X-Forwarded-For".into();
        assert!(settings.validate().is_err());
    }
}

/// Environment variable that sets `telemetry.enabled`, overriding the file.
pub const TELEMETRY_ENABLED_ENV: &str = "COORDINATOR_TELEMETRY_ENABLED";

/// Browser telemetry: `shared/telemetry.js` and `POST /api/v1/telemetry`. Off by default.
/// See docs/REQUEST_CONTEXT.md.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetrySettings {
    pub enabled: bool,
}

impl TelemetrySettings {
    /// Apply `COORDINATOR_TELEMETRY_ENABLED` (`true` or `false`), when set.
    pub fn apply_env_override(&mut self, value: Option<String>) -> Result<(), anyhow::Error> {
        let Some(value) = value else {
            return Ok(());
        };
        self.enabled = match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" | "" => false,
            _ => return Err(anyhow!("{TELEMETRY_ENABLED_ENV} must be true or false")),
        };
        Ok(())
    }
}

#[cfg(test)]
mod telemetry_settings_tests {
    use super::*;

    #[test]
    fn telemetry_is_off_unless_configured() {
        assert!(!TelemetrySettings::default().enabled);
        let text = toml::to_string(&Settings::default()).unwrap();
        let without: String = text.split("[telemetry]").next().unwrap().to_string();
        let parsed: Settings = toml::from_str(&without).unwrap();
        assert!(!parsed.telemetry.enabled);

        let mut settings = TelemetrySettings::default();
        settings.apply_env_override(Some("true".into())).unwrap();
        assert!(settings.enabled);
        settings.apply_env_override(None).unwrap();
        assert!(settings.enabled);
        settings.apply_env_override(Some("false".into())).unwrap();
        assert!(!settings.enabled);
        assert!(settings.apply_env_override(Some("yes".into())).is_err());
    }
}

#[cfg(test)]
mod pow_settings_tests {
    use super::*;

    #[test]
    fn proof_of_work_is_off_unless_configured_and_settings_are_checked() {
        let defaults = PowSettings::default();
        let text = toml::to_string(&Settings::default()).unwrap();
        let without: String = text.split("[pow]").next().unwrap().to_string();
        let parsed: Settings = toml::from_str(&without).unwrap();
        assert_eq!(parsed.pow_settings, defaults);

        let configured: Settings = toml::from_str(&format!(
            "{without}\n[pow]\nenabled = true\nbase_bits = 20\n"
        ))
        .unwrap();
        assert!(configured.pow_settings.enabled);
        assert_eq!(configured.pow_settings.base_bits, 20);
        assert_eq!(configured.pow_settings.max_bits, 22);
        configured.validate().unwrap();

        let enabled = PowSettings {
            enabled: true,
            ..PowSettings::default()
        };
        for invalid in [
            PowSettings {
                max_bits: 33,
                ..enabled.clone()
            },
            PowSettings {
                base_bits: 23,
                ..enabled.clone()
            },
            PowSettings {
                step_signups: 0,
                ..enabled
            },
        ] {
            let settings = Settings {
                pow_settings: invalid,
                ..Settings::default()
            };
            assert!(settings.validate().is_err());
        }
    }
}

/// Environment variable that sets `metrics_settings.listen_addr`, overriding the file.
pub const METRICS_LISTEN_ADDR_ENV: &str = "COORDINATOR_METRICS_LISTEN_ADDR";

/// Prometheus metrics listener, serving only `GET /metrics`.
///
/// Unset by default: no metrics listener runs. Metrics never share the public listener,
/// which a public gateway proxies in full. The listener has no authentication, so bind it
/// to loopback or a private network that only the scraper reaches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricsSettings {
    /// Socket address of the metrics listener, for example "127.0.0.1:9992".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_addr: Option<SocketAddr>,
}

impl MetricsSettings {
    /// Apply the value of `COORDINATOR_METRICS_LISTEN_ADDR`, when set. An empty value
    /// turns the listener off.
    pub fn apply_env_override(&mut self, value: Option<String>) -> Result<(), anyhow::Error> {
        let Some(value) = value else {
            return Ok(());
        };
        let value = value.trim();
        self.listen_addr = if value.is_empty() {
            None
        } else {
            Some(value.parse().map_err(|e| {
                anyhow!("{METRICS_LISTEN_ADDR_ENV} must be a socket address such as 127.0.0.1:9992: {e}")
            })?)
        };
        Ok(())
    }
}

#[cfg(test)]
mod metrics_settings_tests {
    use super::*;

    #[test]
    fn metrics_listener_is_off_unless_configured() {
        assert_eq!(MetricsSettings::default().listen_addr, None);

        // A config written before this setting existed loads with the listener off.
        let text = toml::to_string(&Settings::default()).unwrap();
        let without_metrics: String = text.split("[metrics_settings]").next().unwrap().to_string();
        let parsed: Settings = toml::from_str(&without_metrics).unwrap();
        assert_eq!(parsed.metrics_settings.listen_addr, None);

        let configured: MetricsSettings =
            toml::from_str("listen_addr = \"127.0.0.1:9992\"").unwrap();
        assert_eq!(
            configured.listen_addr,
            Some("127.0.0.1:9992".parse().unwrap())
        );
    }

    #[test]
    fn environment_overrides_the_metrics_listener() {
        let mut settings = MetricsSettings::default();
        settings.apply_env_override(None).unwrap();
        assert_eq!(settings.listen_addr, None);

        settings
            .apply_env_override(Some("127.0.0.1:9992".into()))
            .unwrap();
        assert_eq!(
            settings.listen_addr,
            Some("127.0.0.1:9992".parse().unwrap())
        );

        settings.apply_env_override(Some(" ".into())).unwrap();
        assert_eq!(settings.listen_addr, None);

        assert!(settings
            .apply_env_override(Some("not an address".into()))
            .is_err());
    }
}

/// Arkade funding: each entry's buy-in is swapped into an escrow VTXO, and a competition's pool
/// is funded in one Arkade batch. See `docs/QUEUED_COMPETITIONS.md`.
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ArkSettings {
    /// Fund new competitions from Arkade escrows. Needs Keymeld with automatic payouts.
    #[serde(default)]
    pub enabled: bool,
    /// arkd's URL, for example `https://mutinynet.arkade.sh`.
    #[serde(default)]
    pub server_url: String,
    /// `ark-swapd`'s URL.
    #[serde(default)]
    pub swap_url: String,
    /// Optional public Arkade explorer for the server's network. A player's entries link their
    /// escrow VTXO and refund transaction to `<url>/tx/<txid>`; without one they show the IDs
    /// to copy.
    #[serde(default)]
    pub explorer_url: Option<String>,
    /// A file holding `ark-swapd`'s bearer token.
    #[serde(default)]
    pub swap_token_file: String,
    /// How long after the observation window starts an escrow's refund leaf opens.
    #[serde(default = "default_refund_after_start_secs")]
    pub refund_after_start_secs: u64,
    /// How much longer than its refund locktime an escrow's VTXO must live, as Arkade lists it
    /// when the ticket's payment is confirmed.
    #[serde(default = "default_escrow_expiry_margin_secs")]
    pub escrow_expiry_margin_secs: u64,
    /// The most the swap service may keep from a refunded escrow for paying the player's
    /// Lightning Address. The player consents to this cap when entering.
    #[serde(default = "default_max_refund_fee_sats")]
    pub max_refund_fee_sats: u64,
    /// How long after the Arkade server fails a batch step entries stay paused when nothing
    /// succeeds after it. The next success lifts the pause sooner.
    #[serde(default = "default_arkade_outage_secs")]
    pub arkade_outage_secs: u64,
}

fn default_refund_after_start_secs() -> u64 {
    DEFAULT_REFUND_AFTER_START_SECS
}

fn default_escrow_expiry_margin_secs() -> u64 {
    DEFAULT_ESCROW_EXPIRY_MARGIN_SECS
}

fn default_max_refund_fee_sats() -> u64 {
    100
}

fn default_arkade_outage_secs() -> u64 {
    DEFAULT_ARKADE_OUTAGE_SECS
}

impl ArkSettings {
    pub fn validate(&self, keymeld: &KeymeldSettings) -> Result<(), anyhow::Error> {
        if !self.enabled {
            return Ok(());
        }
        if !keymeld.enabled || !keymeld.automatic_payouts {
            return Err(anyhow::anyhow!(
                "Arkade funding needs Keymeld with automatic payouts: the escrow consent is part of the payout policy"
            ));
        }
        if self.server_url.is_empty() || self.swap_url.is_empty() || self.swap_token_file.is_empty()
        {
            return Err(anyhow::anyhow!(
                "Arkade funding needs server_url, swap_url, and swap_token_file"
            ));
        }
        Ok(())
    }

    /// `ark-swapd`'s bearer token.
    pub fn swap_token(&self) -> Result<String, anyhow::Error> {
        let token = std::fs::read_to_string(&self.swap_token_file)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", self.swap_token_file))?;
        Ok(token.trim().to_owned())
    }
}

impl ConfigurableSettings for Settings {
    fn apply_cli_overrides(&mut self, cli_settings: &CliSettings) {
        if let Some(level) = &cli_settings.level {
            self.level = Some(level.clone());
        }
    }

    fn default_config_path() -> PathBuf {
        PathBuf::from("./config/local.toml")
    }
}

impl Settings {
    /// Reject configurations that are unsafe with real funds or that expose
    /// operator routes without authentication.
    pub fn validate(&self) -> Result<(), anyhow::Error> {
        let network = self.bitcoin_settings.network;
        self.api_settings.validate(&self.ui_settings)?;
        self.ui_settings.validate(network)?;
        self.ln_settings.validate(network)?;
        self.coordinator_settings.validate(network)?;
        self.admin_settings.validate(network)?;
        self.ark_settings.validate(&self.keymeld_settings)?;
        self.network_fee_settings.validate()?;
        self.kickoff_check_settings.validate()?;
        self.recovery_settings
            .validate(&self.coordinator_settings.private_key_file)?;
        self.signing_state_settings.validate()?;
        self.pow_settings.validate()?;
        self.http_context.validate()?;
        self.feedback_settings.validate()?;
        self.admin_settings.logs.validate()?;
        self.keymeld_settings.validate(network)
    }
}

impl APISettings {
    pub fn validate(&self, ui: &UISettings) -> Result<(), anyhow::Error> {
        crate::api::nip98_origins::Nip98Origins::new(
            self.origins
                .iter()
                .map(String::as_str)
                .chain([ui.remote_url.as_str(), ui.private_url.as_str()]),
        )?;
        let limits = &self.rate_limit;
        if limits.enabled
            && [
                limits.per_second,
                limits.burst,
                limits.auth_per_second,
                limits.auth_burst,
            ]
            .contains(&0)
        {
            anyhow::bail!("api_settings.rate_limit rates and bursts must be at least 1");
        }
        if self.replay_capacity == 0 {
            anyhow::bail!("api_settings.replay_capacity must be at least 1");
        }
        Ok(())
    }
}

impl CoordinatorSettings {
    /// Apply the value of `COORDINATOR_SETTLE_ONLY`, when set: `true` or `1` turns settle-only
    /// mode on, `false` or `0` off, and an empty value leaves the file's setting.
    pub fn apply_settle_only_env(&mut self, value: Option<String>) -> Result<(), anyhow::Error> {
        let Some(value) = value else {
            return Ok(());
        };
        self.settle_only = match value.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(()),
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            other => {
                return Err(anyhow!(
                    "{SETTLE_ONLY_ENV} must be true or false, not {other:?}"
                ))
            }
        };
        Ok(())
    }

    pub fn validate(&self, network: Network) -> Result<(), anyhow::Error> {
        if !(1..=coordinator_escrow::capacity::MAX_COMPETITION_WINNING_PLACES)
            .contains(&self.max_winning_places)
        {
            return Err(anyhow::anyhow!(
                "coordinator_settings.max_winning_places must be 1 or 2"
            ));
        }
        if self.escrow_enabled && network == Network::Bitcoin {
            return Err(anyhow::anyhow!(
                "coordinator_settings.escrow_enabled is refused on mainnet until the escrow flow has been exercised end to end on a test network"
            ));
        }
        Ok(())
    }
}

/// Operator listener serving `/admin/*`, the wallet API, and competition creation.
///
/// Operator routes never share the public listener. Keep `listen_addr` on loopback or a
/// private network and reach it through a tunnel or an operator-only gateway name.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdminSettings {
    /// Optional server-side Grafana signals for the operator dashboard.
    #[serde(default)]
    pub monitoring: Option<MonitoringSettings>,
    /// Socket address of the operator listener, for example "127.0.0.1:9991".
    pub listen_addr: SocketAddr,
    /// File holding the operator bearer token: at least 32 characters, surrounding
    /// whitespace ignored. The coordinator refuses to start when it is missing or empty.
    pub token_file: String,
    /// Serve operator routes without authentication, for local development only.
    /// Refused on mainnet and on non-loopback addresses.
    #[serde(default)]
    pub dangerous_allow_unauthenticated: bool,
    /// Where the Visitors page reads visitor logs.
    #[serde(default)]
    pub logs: LogsSettings,
}

impl Default for AdminSettings {
    fn default() -> Self {
        AdminSettings {
            monitoring: None,
            listen_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 9991)),
            token_file: String::from("./creds/admin_token"),
            dangerous_allow_unauthenticated: false,
            logs: LogsSettings::default(),
        }
    }
}

/// Operator listener settings that must stop startup.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AdminSettingsError {
    #[error("admin_settings.dangerous_allow_unauthenticated is refused on mainnet")]
    UnauthenticatedOnMainnet,
    #[error(
        "admin_settings.dangerous_allow_unauthenticated requires a loopback listen_addr, not {0}"
    )]
    UnauthenticatedOffLoopback(SocketAddr),
}

impl AdminSettings {
    pub fn validate(&self, network: Network) -> Result<(), AdminSettingsError> {
        if !self.dangerous_allow_unauthenticated {
            return Ok(());
        }
        if network == Network::Bitcoin {
            return Err(AdminSettingsError::UnauthenticatedOnMainnet);
        }
        if !self.listen_addr.ip().is_loopback() {
            return Err(AdminSettingsError::UnauthenticatedOffLoopback(
                self.listen_addr,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod admin_settings_tests {
    use super::*;

    #[test]
    fn operator_listener_defaults_to_loopback_with_authentication() {
        let settings = AdminSettings::default();
        assert!(settings.listen_addr.ip().is_loopback());
        assert!(!settings.dangerous_allow_unauthenticated);
        assert_eq!(settings.validate(Network::Bitcoin), Ok(()));
        assert_eq!(
            UISettings::default().private_url,
            format!("http://{}", settings.listen_addr)
        );
    }

    #[test]
    fn configs_without_admin_section_load_the_authenticated_default() {
        let text = toml::to_string(&Settings::default()).unwrap();
        let without_admin: String = text.split("[admin_settings]").next().unwrap().to_string();
        let parsed: Settings = toml::from_str(&without_admin).unwrap();
        assert_eq!(
            parsed.admin_settings.listen_addr,
            AdminSettings::default().listen_addr
        );
        assert!(!parsed.admin_settings.dangerous_allow_unauthenticated);
    }

    #[test]
    fn unauthenticated_operator_routes_are_refused_on_mainnet_and_off_loopback() {
        let unauthenticated = AdminSettings {
            dangerous_allow_unauthenticated: true,
            ..AdminSettings::default()
        };
        assert_eq!(unauthenticated.validate(Network::Regtest), Ok(()));
        assert_eq!(unauthenticated.validate(Network::Signet), Ok(()));
        assert_eq!(
            unauthenticated.validate(Network::Bitcoin),
            Err(AdminSettingsError::UnauthenticatedOnMainnet)
        );

        let exposed = AdminSettings {
            listen_addr: "0.0.0.0:9991".parse().unwrap(),
            ..unauthenticated
        };
        assert_eq!(
            exposed.validate(Network::Regtest),
            Err(AdminSettingsError::UnauthenticatedOffLoopback(
                exposed.listen_addr
            ))
        );

        let settings = Settings {
            admin_settings: exposed,
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
    }
}

#[cfg(test)]
mod keymeld_settings_tests {
    use super::*;

    #[test]
    fn simulation_settings_validate_inside_full_settings() {
        let simulation = KeymeldSettings {
            enabled: true,
            dangerous_trust_unattested_enclaves: true,
            ..KeymeldSettings::default()
        };
        let settings = Settings {
            keymeld_settings: simulation,
            ..Settings::default()
        };
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn network_fee_and_kickoff_check_default_when_omitted_from_settings() {
        let config = toml::to_string(&Settings::default()).unwrap();
        let parsed: Settings =
            toml::from_str(config.split("[network_fee_settings]").next().unwrap()).unwrap();
        assert_eq!(parsed.network_fee_settings, NetworkFeeSettings::default());
        assert_eq!(
            parsed.kickoff_check_settings,
            KickoffCheckSettings::default()
        );
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoordinatorSettings {
    pub name: String,
    pub oracle_url: String,
    /// Key to use to sign nostr notes and auth, may also be used for the bitcoin private key
    /// The service will generate one for the bitcoin wallet and use as the signing key for nostr by default
    pub private_key_file: String,

    /// A reasonable number of blocks within which a transaction can confirm.
    pub relative_locktime_block_delta: u16,

    /// The number of confirmations required for a transaction to be considered confirmed
    /// by the coordinator system
    pub required_confirmations: u32,
    /// The longest a waiting competition sleeps before it is checked again.
    pub sync_interval_secs: u64,

    /// How often the competition runners' sweep restarts missing runners and cleans up dead
    /// competitions.
    #[serde(default = "default_sweep_interval_secs")]
    pub sweep_interval_secs: u64,

    /// How long a coordinator's lease on a competition lasts without renewal.
    #[serde(default = "default_lease_ttl_secs")]
    pub lease_ttl_secs: u64,

    /// How many competition steps run at once.
    #[serde(default = "default_max_concurrent_steps")]
    pub max_concurrent_steps: usize,

    /// Names this process in leases and logs, such as its blue/green slot.
    #[serde(default)]
    pub instance_name: Option<String>,

    /// Enable on-chain escrow transactions (default: false)
    #[serde(default)]
    pub escrow_enabled: bool,

    /// Enable mock oracle for E2E testing (no real oracle server required)
    #[serde(default)]
    pub mock_oracle: bool,

    /// Number of confirmations to wait before settling hold invoices after funding broadcast.
    #[serde(default)]
    pub invoice_settlement_confirmations: u32,

    /// Settle what is owed and take no new money, as after a restore from backups.
    #[serde(default)]
    pub settle_only: bool,

    /// In settle-only mode, what happens to a competition or pool that has not kicked off.
    #[serde(default)]
    pub settle_only_unstarted: SettleOnlyUnstarted,

    /// The most winning places a new competition or queued competition may pay: 1 (the
    /// default) or 2.
    #[serde(default = "default_max_winning_places")]
    pub max_winning_places: usize,
}

fn default_max_winning_places() -> usize {
    1
}

/// Environment variable that sets `coordinator_settings.settle_only`, overriding the file.
pub const SETTLE_ONLY_ENV: &str = "COORDINATOR_SETTLE_ONLY";

fn default_sweep_interval_secs() -> u64 {
    60
}

fn default_lease_ttl_secs() -> u64 {
    120
}

fn default_max_concurrent_steps() -> usize {
    8
}

impl CoordinatorSettings {
    pub fn pacing(&self) -> Pacing {
        Pacing {
            idle: std::time::Duration::from_secs(self.sync_interval_secs.max(1)),
            sweep: std::time::Duration::from_secs(self.sweep_interval_secs.max(1)),
            lease_ttl: std::time::Duration::from_secs(self.lease_ttl_secs.max(3)),
            max_concurrent_steps: self.max_concurrent_steps.max(1),
            ..Default::default()
        }
    }

    /// This process as a lease holder: its instance name and a fresh ID, so a restarted
    /// process never mistakes a previous run's leases for its own.
    pub fn lease_holder(&self) -> String {
        format!(
            "{}-{}",
            self.instance_name.as_deref().unwrap_or(&self.name),
            uuid::Uuid::now_v7()
        )
    }
}

impl Default for CoordinatorSettings {
    fn default() -> Self {
        CoordinatorSettings {
            name: String::from("coordinator"),
            oracle_url: String::from("http://127.0.0.1:9800"),
            private_key_file: String::from("./creds/coordinator_private_key.pem"),
            relative_locktime_block_delta: 432,
            required_confirmations: 1,
            sync_interval_secs: 15,
            sweep_interval_secs: default_sweep_interval_secs(),
            lease_ttl_secs: default_lease_ttl_secs(),
            max_concurrent_steps: default_max_concurrent_steps(),
            instance_name: None,
            escrow_enabled: false,
            mock_oracle: false,
            invoice_settlement_confirmations: 0,
            settle_only: false,
            settle_only_unstarted: SettleOnlyUnstarted::Refund,
            max_winning_places: default_max_winning_places(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UISettings {
    pub private_url: String,
    pub remote_url: String,
    pub ui_dir: String,
    #[serde(default)]
    pub satchel_url: Option<String>,
    #[serde(default)]
    pub chat_relay_url: Option<String>,
    #[serde(default)]
    pub profile_relays: Vec<String>,
    #[serde(default)]
    pub music: Option<MediaFolderSettings>,
    #[serde(default)]
    pub loops: Option<MediaFolderSettings>,
    #[serde(default)]
    pub satellite: Option<MediaFolderSettings>,
    #[serde(default)]
    pub google_drive_client_id: Option<String>,
    #[serde(default)]
    pub google_drive_oauth_url: Option<String>,
    #[serde(default)]
    pub google_drive_api_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFolderSettings {
    /// A public S3 folder that anyone may list, at the bucket's regional address, such as
    /// `https://bucket.s3.us-east-1.amazonaws.com/songs`. Spaces stay as they are.
    pub url: String,
}

impl MediaFolderSettings {
    /// Refuse a `url` that is not an `https://` one with no credentials, query or fragment.
    /// `name` is the setting's, for the error.
    fn validate(&self, name: &str) -> Result<(), anyhow::Error> {
        let url = &self.url;
        let parsed = reqwest::Url::parse(url)
            .map_err(|error| anyhow!("{name}.url {url:?} is not a URL: {error}"))?;
        if parsed.scheme() != "https" {
            anyhow::bail!("{name}.url must be https://, not {url:?}");
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            anyhow::bail!("{name}.url must have no credentials, query or fragment: {url:?}");
        }
        Ok(())
    }
}

impl Default for UISettings {
    fn default() -> Self {
        UISettings {
            private_url: String::from("http://127.0.0.1:9991"),
            remote_url: String::from("http://127.0.0.1:9990"),
            ui_dir: String::from("./crates/public_ui"),
            satchel_url: None,
            chat_relay_url: None,
            profile_relays: Vec::new(),
            music: None,
            loops: None,
            satellite: None,
            google_drive_client_id: None,
            google_drive_oauth_url: None,
            google_drive_api_url: None,
        }
    }
}

impl UISettings {
    /// Refuse a `satchel_url` that is not a bare `https://` origin, and any on mainnet:
    /// Satchel pays only test-network invoices. Refuse a `music` address that cannot hold songs.
    pub fn validate(&self, network: Network) -> Result<(), anyhow::Error> {
        if let Some(music) = &self.music {
            music.validate("ui_settings.music")?;
        }
        if let Some(loops) = &self.loops {
            loops.validate("ui_settings.loops")?;
        }
        if let Some(satellite) = &self.satellite {
            satellite.validate("ui_settings.satellite")?;
        }
        if let Some(url) = &self.chat_relay_url {
            chat_relay_address(url)?;
        }
        for url in &self.profile_relays {
            relay_address("ui_settings.profile_relays", url)?;
        }
        if let Some(id) = &self.google_drive_client_id {
            if id.trim().is_empty() {
                anyhow::bail!("ui_settings.google_drive_client_id must not be empty");
            }
        }
        if let Some(url) = &self.google_drive_oauth_url {
            google_drive_endpoint("ui_settings.google_drive_oauth_url", url, network)?;
        }
        if let Some(url) = &self.google_drive_api_url {
            google_drive_endpoint("ui_settings.google_drive_api_url", url, network)?;
        }
        let Some(url) = &self.satchel_url else {
            return Ok(());
        };
        if network == Network::Bitcoin {
            anyhow::bail!("ui_settings.satchel_url is refused on mainnet: Satchel is a wallet for test networks");
        }
        satchel_origin(url).map(|_| ())
    }

    pub fn satchel_origin(&self) -> Option<String> {
        self.satchel_url
            .as_deref()
            .and_then(|url| satchel_origin(url).ok())
    }

    pub fn chat_relay(&self) -> Option<String> {
        self.chat_relay_url
            .as_deref()
            .and_then(|url| chat_relay_address(url).ok())
    }

    pub fn profile_relays(&self) -> Vec<String> {
        self.profile_relays
            .iter()
            .filter_map(|url| relay_address("ui_settings.profile_relays", url).ok())
            .collect()
    }

    pub fn google_drive_client_id(&self) -> Option<String> {
        self.google_drive_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub fn google_drive_connect_origin(&self) -> Option<String> {
        self.google_drive_client_id()?;
        Some(
            self.google_drive_api_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://www.googleapis.com")
                .trim_end_matches('/')
                .to_owned(),
        )
    }
}

fn google_drive_endpoint(
    setting: &str,
    url: &str,
    network: Network,
) -> Result<String, anyhow::Error> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| anyhow!("{setting} {url:?} is not a URL: {error}"))?;
    let loopback = parsed
        .host_str()
        .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");
    let allowed = parsed.scheme() == "https"
        || (network != Network::Bitcoin && parsed.scheme() == "http" && loopback);
    if !allowed || parsed.host_str().is_none() {
        anyhow::bail!("{setting} must be https:// (or loopback http:// off mainnet), not {url:?}");
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        anyhow::bail!("{setting} must carry no credentials, query or fragment: {url:?}");
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

fn chat_relay_address(url: &str) -> Result<String, anyhow::Error> {
    relay_address("ui_settings.chat_relay_url", url)
}

fn relay_address(setting: &str, url: &str) -> Result<String, anyhow::Error> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| anyhow!("{setting} {url:?} is not a URL: {error}"))?;
    let loopback = parsed
        .host_str()
        .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");
    let secure = parsed.scheme() == "wss" || (parsed.scheme() == "ws" && loopback);
    if !secure || parsed.host_str().is_none() {
        anyhow::bail!(
            "{setting} must be a wss:// address, or ws:// on a loopback host, not {url:?}"
        );
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        anyhow::bail!("{setting} must carry no credentials, query or fragment: {url:?}");
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

fn satchel_origin(url: &str) -> Result<String, anyhow::Error> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| anyhow!("ui_settings.satchel_url {url:?} is not a URL: {error}"))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        anyhow::bail!("ui_settings.satchel_url must be an https:// origin, not {url:?}");
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        anyhow::bail!(
            "ui_settings.satchel_url must be an origin alone, with no credentials, path or query: {url:?}"
        );
    }
    Ok(parsed.origin().ascii_serialization())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct APISettings {
    pub domain: String,
    pub port: String,
    pub origins: Vec<String>,
    #[serde(default)]
    pub rate_limit: RateLimitSettings,
    #[serde(default = "APISettings::default_replay_capacity")]
    pub replay_capacity: usize,
}

impl APISettings {
    fn default_replay_capacity() -> usize {
        crate::api::nip98_replay::DEFAULT_REPLAY_CAPACITY
    }
}

impl Default for APISettings {
    fn default() -> Self {
        APISettings {
            domain: String::from("127.0.0.1"),
            port: String::from("9990"),
            origins: vec![String::from("http://localhost:9990")],
            rate_limit: RateLimitSettings::default(),
            replay_capacity: Self::default_replay_capacity(),
        }
    }
}

/// Public requests are keyed by the TCP peer address. Forwarded IP headers
/// are never trusted. A reverse proxy therefore shares one limit across clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimitSettings {
    pub enabled: bool,
    pub per_second: u32,
    pub burst: u32,
    pub auth_per_second: u32,
    pub auth_burst: u32,
}

impl RateLimitSettings {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

impl Default for RateLimitSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            per_second: 20,
            burst: 60,
            auth_per_second: 2,
            auth_burst: 10,
        }
    }
}

/// Load server settings after command dispatch, including runtime environment overrides.
/// Keep this distinct from the generic loader used by the wallet CLI.
pub fn get_server_settings_with_cli(cli: CliSettings) -> Result<Settings, anyhow::Error> {
    server_settings_with_env(cli, |name| env::var(name).ok())
}

fn server_settings_with_env(
    cli: CliSettings,
    var: impl Fn(&str) -> Option<String>,
) -> Result<Settings, anyhow::Error> {
    let mut settings: Settings = get_settings_with_cli(cli)?;
    settings
        .metrics_settings
        .apply_env_override(var(METRICS_LISTEN_ADDR_ENV))?;
    settings
        .coordinator_settings
        .apply_settle_only_env(var(SETTLE_ONLY_ENV))?;
    settings
        .telemetry
        .apply_env_override(var(TELEMETRY_ENABLED_ENV))?;
    settings
        .http_context
        .apply_env_overrides(var(TRUSTED_PROXIES_ENV), var(CLIENT_IP_HEADER_ENV));
    settings
        .keymeld_settings
        .apply_protocol_parts_env(var(PROTOCOL_PARTS_ENV))?;
    settings.feedback_settings.apply_env(&var)?;
    settings.admin_settings.logs.apply_env(var);
    Ok(settings)
}

pub struct CliSettings {
    pub config: Option<String>,
    pub level: Option<String>,
}

pub trait ConfigurableSettings: Serialize + for<'de> Deserialize<'de> + Default {
    /// Apply CLI settings after loading from file
    fn apply_cli_overrides(&mut self, cli_settings: &CliSettings);

    /// Get the default config file path
    fn default_config_path() -> PathBuf {
        PathBuf::from("./config/settings.toml")
    }

    /// Get the config directory path
    fn config_directory() -> PathBuf {
        PathBuf::from("./config")
    }
}

pub fn get_settings_with_cli<T: ConfigurableSettings>(
    cli_settings: CliSettings,
) -> Result<T, anyhow::Error> {
    let mut settings = if let Some(config_path) = cli_settings.config.clone() {
        let path = PathBuf::from(config_path);

        let absolute_path = if path.is_absolute() {
            path
        } else {
            env::current_dir()?.join(path)
        };

        let file_settings = match File::open(absolute_path) {
            Ok(mut file) => {
                let mut content = String::new();
                file.read_to_string(&mut content)
                    .map_err(|e| anyhow!("Failed to read config: {}", e))?;
                toml::from_str(&content)
                    .map_err(|e| anyhow!("Failed to map config to settings: {}", e))?
            }
            Err(err) => return Err(anyhow!("Failed to find file: {}", err)),
        };
        file_settings
    } else {
        let default_path = T::default_config_path();
        match File::open(&default_path) {
            Ok(mut file) => {
                let mut content = String::new();
                file.read_to_string(&mut content)
                    .map_err(|e| anyhow!("Failed to read default config: {}", e))?;
                toml::from_str(&content)
                    .map_err(|e| anyhow!("Failed to parse default config: {}", e))?
            }
            Err(_) => {
                // Create default settings
                let default_settings = T::default();

                // Create config directory if it doesn't exist
                fs::create_dir_all(T::config_directory())
                    .map_err(|e| anyhow!("Failed to create config directory: {}", e))?;

                let toml_content = toml::to_string(&default_settings)
                    .map_err(|e| anyhow!("Failed to serialize default settings: {}", e))?;

                let mut file = fs::File::create(&default_path)
                    .map_err(|e| anyhow!("Failed to create config file: {}", e))?;
                file.write_all(toml_content.as_bytes())
                    .map_err(|e| anyhow!("Failed to write default config: {}", e))?;

                default_settings
            }
        }
    };

    settings.apply_cli_overrides(&cli_settings);

    Ok(settings)
}

pub fn setup_logger(
    level: Option<String>,
    filter_targets: Vec<String>,
) -> Result<(), fern::InitError> {
    let rust_log = get_log_level(level);
    let colors = ColoredLevelConfig::new()
        .trace(Color::White)
        .debug(Color::Cyan)
        .info(Color::Blue)
        .warn(Color::Yellow)
        .error(Color::Magenta);

    fern::Dispatch::new()
        .format(move |out, message, record| {
            // Lines written while handling a request end with its id, except the
            // lines that carry their own `rid=` field.
            let rid = crate::api::request_context::REQUEST_CONTEXT
                .try_with(|context| context.rid.clone())
                .ok()
                .filter(|_| {
                    !crate::api::request_context::OWN_RID_TARGETS.contains(&record.target())
                });
            match rid {
                Some(rid) => out.finish(format_args!(
                    "[{} {}] {}: {} rid={}",
                    OffsetDateTime::now_utc().format(&Iso8601::DEFAULT).unwrap(),
                    colors.color(record.level()),
                    record.target(),
                    message,
                    rid
                )),
                None => out.finish(format_args!(
                    "[{} {}] {}: {}",
                    OffsetDateTime::now_utc().format(&Iso8601::DEFAULT).unwrap(),
                    colors.color(record.level()),
                    record.target(),
                    message
                )),
            }
        })
        .level(rust_log)
        .filter(move |metadata| {
            !filter_targets
                .iter()
                .any(|filter| metadata.target().starts_with(filter))
        })
        .chain(std::io::stdout())
        .apply()?;
    Ok(())
}

pub fn get_log_level(level: Option<String>) -> LevelFilter {
    if let Some(level) = &level {
        match level.as_ref() {
            "trace" => LevelFilter::Trace,
            "debug" => LevelFilter::Debug,
            "info" => LevelFilter::Info,
            "warn" => LevelFilter::Warn,
            "error" => LevelFilter::Error,
            _ => LevelFilter::Info,
        }
    } else {
        let rust_log = env::var("RUST_LOG").unwrap_or_else(|_| String::from(""));
        match rust_log.to_lowercase().as_str() {
            "trace" => LevelFilter::Trace,
            "debug" => LevelFilter::Debug,
            "info" => LevelFilter::Info,
            "warn" => LevelFilter::Warn,
            "error" => LevelFilter::Error,
            _ => LevelFilter::Info,
        }
    }
}

#[cfg(test)]
mod mainnet_guards {
    use super::*;

    #[test]
    fn escrow_mode_is_refused_on_mainnet_only() {
        let escrow = CoordinatorSettings {
            escrow_enabled: true,
            ..Default::default()
        };
        assert!(escrow.validate(Network::Bitcoin).is_err());
        assert!(escrow.validate(Network::Signet).is_ok());
        assert!(CoordinatorSettings::default()
            .validate(Network::Bitcoin)
            .is_ok());
    }

    #[test]
    fn winning_places_default_to_one_and_allow_two() {
        // A config written before the setting existed loads with one place.
        let text = toml::to_string(&Settings::default()).unwrap();
        let without: String = text
            .lines()
            .filter(|line| !line.starts_with("max_winning_places"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: Settings = toml::from_str(&without).unwrap();
        assert_eq!(parsed.coordinator_settings.max_winning_places, 1);

        for (places, valid) in [(0, false), (1, true), (2, true), (3, false)] {
            let settings = CoordinatorSettings {
                max_winning_places: places,
                ..Default::default()
            };
            assert_eq!(
                settings.validate(Network::Signet).is_ok(),
                valid,
                "{places}"
            );
        }
    }
}

#[cfg(test)]
mod settle_only_settings_tests {
    use super::*;

    #[test]
    fn settle_only_is_off_and_refunds_unstarted_pools_by_default() {
        let defaults = CoordinatorSettings::default();
        assert!(!defaults.settle_only);
        assert_eq!(defaults.settle_only_unstarted, SettleOnlyUnstarted::Refund);

        let text = toml::to_string(&Settings::default()).unwrap();
        let without: String = text
            .lines()
            .filter(|line| !line.starts_with("settle_only"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: Settings = toml::from_str(&without).unwrap();
        assert!(!parsed.coordinator_settings.settle_only);
        assert_eq!(
            parsed.coordinator_settings.settle_only_unstarted,
            SettleOnlyUnstarted::Refund
        );

        let configured: Settings = toml::from_str(&text.replace(
            "settle_only_unstarted = \"refund\"",
            "settle_only_unstarted = \"kickoff\"",
        ))
        .unwrap();
        assert_eq!(
            configured.coordinator_settings.settle_only_unstarted,
            SettleOnlyUnstarted::Kickoff
        );
    }

    #[test]
    fn environment_overrides_settle_only() {
        let mut settings = CoordinatorSettings::default();
        settings.apply_settle_only_env(None).unwrap();
        assert!(!settings.settle_only);
        settings.apply_settle_only_env(Some("true".into())).unwrap();
        assert!(settings.settle_only);
        settings.apply_settle_only_env(Some(" ".into())).unwrap();
        assert!(settings.settle_only);
        settings.apply_settle_only_env(Some("0".into())).unwrap();
        assert!(!settings.settle_only);
        assert!(settings
            .apply_settle_only_env(Some("maybe".into()))
            .is_err());
    }
}

#[cfg(test)]
mod music_settings_tests {
    use super::*;

    #[test]
    fn music_is_off_unless_configured() {
        assert_eq!(UISettings::default().music, None);
        let text = toml::to_string(&Settings::default()).unwrap();
        assert!(!text.contains("music"));
        let configured: Settings = toml::from_str(&format!(
            "{text}\n[ui_settings.music]\nurl = \"https://songs.example/5day Songs\"\n"
        ))
        .unwrap();
        assert_eq!(
            configured.ui_settings.music.as_ref().unwrap().url,
            "https://songs.example/5day Songs"
        );
        assert!(configured.ui_settings.validate(Network::Bitcoin).is_ok());
    }

    #[test]
    fn music_needs_a_bare_https_address() {
        for url in [
            "http://songs.example",
            "songs.example",
            "https://alice:secret@songs.example",
            "https://songs.example/?list-type=2",
            "https://songs.example/#songs",
        ] {
            let ui = UISettings {
                music: Some(MediaFolderSettings { url: url.into() }),
                ..Default::default()
            };
            let refused = ui.validate(Network::Signet).unwrap_err().to_string();
            assert!(refused.contains("ui_settings.music"), "{refused}");
            let ui = UISettings {
                loops: Some(MediaFolderSettings { url: url.into() }),
                ..Default::default()
            };
            let refused = ui.validate(Network::Signet).unwrap_err().to_string();
            assert!(refused.contains("ui_settings.loops"), "{refused}");
        }
    }

    #[test]
    fn loops_are_off_unless_configured() {
        assert_eq!(UISettings::default().loops, None);
        let text = toml::to_string(&Settings::default()).unwrap();
        let configured: Settings = toml::from_str(&format!(
            "{text}\n[ui_settings.loops]\nurl = \"https://songs.example/Satellite loops\"\n"
        ))
        .unwrap();
        assert_eq!(
            configured.ui_settings.loops.as_ref().unwrap().url,
            "https://songs.example/Satellite loops"
        );
        assert!(configured.ui_settings.validate(Network::Bitcoin).is_ok());
    }
}

#[cfg(test)]
mod satchel_settings_tests {
    use super::*;

    fn with_satchel(url: &str, network: Network) -> Settings {
        let mut settings = Settings::default();
        settings.ui_settings.satchel_url = Some(url.into());
        settings.bitcoin_settings.network = network;
        settings
    }

    #[test]
    fn satchel_is_off_unless_configured() {
        assert_eq!(UISettings::default().satchel_url, None);
        assert_eq!(UISettings::default().satchel_origin(), None);
        let text = toml::to_string(&Settings::default()).unwrap();
        assert!(!text.contains("satchel_url"));
        let parsed: Settings = toml::from_str(&text).unwrap();
        assert_eq!(parsed.ui_settings.satchel_url, None);

        let configured: Settings = toml::from_str(&text.replace(
            "[ui_settings]",
            "[ui_settings]\nsatchel_url = \"https://wallet.5day4cast.com\"",
        ))
        .unwrap();
        assert_eq!(
            configured.ui_settings.satchel_origin().as_deref(),
            Some("https://wallet.5day4cast.com")
        );
    }

    #[test]
    fn satchel_is_refused_on_mainnet() {
        let url = "https://wallet.5day4cast.com";
        let refused = with_satchel(url, Network::Bitcoin).validate().unwrap_err();
        assert!(refused.to_string().contains("satchel_url"), "{refused}");
        for network in [Network::Signet, Network::Testnet, Network::Regtest] {
            assert!(with_satchel(url, network).validate().is_ok(), "{network}");
        }
        assert!(UISettings::default().validate(Network::Bitcoin).is_ok());
    }

    #[test]
    fn satchel_must_be_a_bare_https_origin() {
        for url in [
            "http://wallet.5day4cast.com",
            "ftp://wallet.5day4cast.com",
            "wallet.5day4cast.com",
            "https://",
            "https://wallet.5day4cast.com/wallet",
            "https://wallet.5day4cast.com/?next=/wallet",
            "https://wallet.5day4cast.com/#wallet",
            "https://alice:secret@wallet.5day4cast.com",
            "https://alice@wallet.5day4cast.com",
            "not a url",
        ] {
            assert!(
                with_satchel(url, Network::Signet).validate().is_err(),
                "{url}"
            );
            let ui = UISettings {
                satchel_url: Some(url.into()),
                ..Default::default()
            };
            assert_eq!(ui.satchel_origin(), None, "{url}");
        }
        for (url, origin) in [
            (
                "https://wallet.5day4cast.com",
                "https://wallet.5day4cast.com",
            ),
            (
                "https://wallet.5day4cast.com/",
                "https://wallet.5day4cast.com",
            ),
            (
                "https://Wallet.Example.org:8443",
                "https://wallet.example.org:8443",
            ),
        ] {
            let settings = with_satchel(url, Network::Signet);
            assert!(settings.validate().is_ok(), "{url}");
            assert_eq!(
                settings.ui_settings.satchel_origin().as_deref(),
                Some(origin),
                "{url}"
            );
        }
    }
}

/// Collect launch notification emails. Disable this form after the mainnet launch.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MainnetSignupSettings {
    pub enabled: bool,
}

impl Default for MainnetSignupSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[cfg(test)]
mod server_loader_tests {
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
    fn server_loader_applies_runtime_environment_after_file_and_cli() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), toml::to_string(&Settings::default()).unwrap()).unwrap();
        let settings = server_settings_with_env(
            CliSettings {
                config: Some(file.path().to_string_lossy().into_owned()),
                level: Some("debug".into()),
            },
            env(&[
                (METRICS_LISTEN_ADDR_ENV, "127.0.0.1:9989"),
                (SETTLE_ONLY_ENV, "true"),
                (TELEMETRY_ENABLED_ENV, "true"),
                (TRUSTED_PROXIES_ENV, "127.0.0.1/32"),
                (CLIENT_IP_HEADER_ENV, "X-Real-IP"),
                ("COORDINATOR_FEEDBACK_ENABLED", "true"),
                (
                    "COORDINATOR_FEEDBACK_NTFY_URL",
                    "https://notify.example.com",
                ),
                ("COORDINATOR_LOGS_URL", "https://monitoring.example.com"),
                (PROTOCOL_PARTS_ENV, "1"),
            ]),
        )
        .unwrap();
        assert_eq!(settings.level.as_deref(), Some("debug"));
        assert_eq!(
            settings.metrics_settings.listen_addr,
            Some("127.0.0.1:9989".parse().unwrap())
        );
        assert!(settings.coordinator_settings.settle_only);
        assert!(settings.telemetry.enabled);
        assert_eq!(settings.http_context.trusted_proxies, ["127.0.0.1/32"]);
        assert_eq!(settings.http_context.client_ip_header, "X-Real-IP");
        assert!(settings.feedback_settings.enabled);
        assert_eq!(
            settings.feedback_settings.ntfy_url.as_deref(),
            Some("https://notify.example.com")
        );
        assert_eq!(
            settings.admin_settings.logs.url.as_deref(),
            Some("https://monitoring.example.com")
        );
        assert_eq!(
            settings.keymeld_settings.checkpoint_format,
            CheckpointFormat::Parts
        );
    }

    #[test]
    fn signing_state_round_trips_inside_settings() {
        let defaults = SigningStateSettings::default();
        assert!(!defaults.delete_paid_out);
        assert_eq!(defaults.paid_out_retention_days, 3);
        assert_eq!(defaults.grace_secs(), 3 * 24 * 60 * 60);

        let text = toml::to_string(&Settings::default()).unwrap();
        let without: String = text
            .split("\n[")
            .filter(|section| !section.starts_with("signing_state]"))
            .collect::<Vec<_>>()
            .join("\n[");
        assert!(!without.contains("paid_out_retention_days"));
        let parsed: Settings = toml::from_str(&without).unwrap();
        assert_eq!(parsed.signing_state_settings, defaults);

        let configured: Settings = toml::from_str(&format!(
            "{without}\n[signing_state]\ndelete_paid_out = true\npaid_out_retention_days = 14\n"
        ))
        .unwrap();
        assert!(configured.signing_state_settings.delete_paid_out);
        assert_eq!(
            configured.signing_state_settings.paid_out_retention_days,
            14
        );

        for days in [0, 3651] {
            let whole = Settings {
                signing_state_settings: SigningStateSettings {
                    paid_out_retention_days: days,
                    ..SigningStateSettings::default()
                },
                ..Settings::default()
            };
            let refused = whole.validate().unwrap_err();
            assert!(
                refused.to_string().contains("paid_out_retention_days"),
                "{refused}"
            );
        }
        Settings::default().validate().unwrap();
    }
}
