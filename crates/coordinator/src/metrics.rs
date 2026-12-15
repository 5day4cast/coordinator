//! Prometheus metrics, served by an optional listener of their own.
//!
//! The listener answers only `GET /metrics`; it is never merged into the public router.
//! Gauges derived from the database are refreshed at scrape time at most every
//! [`DB_REFRESH_INTERVAL`], so frequent scrapes do not load SQLite. Counters for in-process
//! events are process-wide statics defined in `coordinator-metrics`, incremented where the
//! events happen.

use axum::{
    extract::State,
    http::{header::CONTENT_TYPE, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use coordinator_metrics::{memory, ArkWalletSnapshot};
use log::warn;
use prometheus::{Encoder, IntGauge, IntGaugeVec, Opts, Registry, TextEncoder};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{
    domain::{ArkadeHealth, CompetitionStore, Coordinator, TicketStatus},
    infra::{ark_swap::SwapWallet, lightning::PAYMENT_FAILURE_REASONS},
};

pub use coordinator_metrics::{
    allocator_trimmed, anonymous_footprint_bytes, checkpoint_bytes, checkpoint_deleted,
    checkpoint_encode_buffer_bytes, checkpoint_retention, checkpoint_written_bytes,
    competitions_db_free_bytes, record_payment_persist_failure, record_payout_result,
    record_payout_send_failure, record_settled_outputs, ARKADE_UNAVAILABLE,
    COMPETITION_STEP_FAILURES, CPFP_BUMPS, CPFP_FEES_SAT, ENTRY_FORM_UNAVAILABLE, ESCROW_EVENTS,
    ESCROW_SUBSCRIPTION_ESCROWS, ESCROW_SUBSCRIPTION_UP, LN_INVOICE_SUBSCRIPTION_UP,
    LN_PAYMENT_SUBSCRIPTION_UP, OPERATOR_INVENTORY_LOADED, OPERATOR_INVENTORY_LOADS,
    OPERATOR_INVENTORY_LOAD_SECONDS, OPERATOR_INVENTORY_UNAVAILABLE, PAYMENT_PERSIST_FAILURES,
    PAYOUT_HOLDS, PAYOUT_SEND_FAILURES, RECOVERY_DELETIONS, RECOVERY_DELIVERY_PUBLISHES,
    RECOVERY_OUTBOX_DEPTH, RECOVERY_RECORDS_LIVE, RECOVERY_RECORDS_SETTLED, RECOVERY_RECORD_KINDS,
    RECOVERY_RELAY_MISSING, RECOVERY_RELAY_PUBLISHES, RECOVERY_REPUBLISHED, SETTLE_ONLY,
    SIGNUP_POW_CHECKS, SIGNUP_POW_DIFFICULTY, TELEMETRY_EVENTS_DROPPED,
};

/// How long database-derived gauges are reused between scrapes.
pub const DB_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Every name `CompetitionStatus::state_name` returns, so each state reports 0 when empty.
const COMPETITION_STATES: [&str; 20] = [
    "created",
    "collecting_entries",
    "awaiting_escrow",
    "escrow_confirmed",
    "event_created",
    "entries_submitted",
    "contract_created",
    "awaiting_signatures",
    "signing_complete",
    "funding_broadcasted",
    "funding_confirmed",
    "funding_settled",
    "awaiting_attestation",
    "attested",
    "expiry_broadcasted",
    "outcome_broadcasted",
    "delta_broadcasted",
    "completed",
    "failed",
    "cancelled",
];

const TICKET_STATUSES: [TicketStatus; 7] = [
    TicketStatus::Created,
    TicketStatus::Reserved,
    TicketStatus::Paid,
    TicketStatus::Settled,
    TicketStatus::Used,
    TicketStatus::Expired,
    TicketStatus::Cancelled,
];

fn ticket_status_label(status: &TicketStatus) -> &'static str {
    match status {
        TicketStatus::Created => "created",
        TicketStatus::Reserved => "reserved",
        TicketStatus::Paid => "paid",
        TicketStatus::Settled => "settled",
        TicketStatus::Used => "used",
        TicketStatus::Expired => "expired",
        TicketStatus::Cancelled => "cancelled",
    }
}

/// Record what a read of ark-swapd's wallet reported. A field an older ark-swapd leaves out
/// reads NaN.
pub fn record_ark_wallet(wallet: &SwapWallet, read_at: time::OffsetDateTime) {
    coordinator_metrics::record_ark_wallet_snapshot(
        &ArkWalletSnapshot {
            payable_sat: wallet.payable_sat,
            boarding_sat: wallet.boarding_sat,
            expiring_sat: wallet.expiring_sat,
            recoverable_sat: wallet.recoverable_sat,
            earliest_expiry: wallet.earliest_expiry,
            last_board_success_at: wallet.last_board_success_at,
            last_board_failure_at: wallet.last_board_failure.as_ref().map(|failure| failure.at),
        },
        read_at,
    );
}

/// The coordinator's metrics and what they are computed from.
pub struct Metrics {
    registry: Registry,
    store: Arc<CompetitionStore>,
    background_threads: Arc<HashMap<String, JoinHandle<()>>>,
    /// Decided again at each scrape, so a pause that lapsed with nothing running reads 0.
    arkade: Option<Arc<ArkadeHealth>>,
    /// Reads the outputs at its key's address again when a scrape finds the last read old.
    coordinator: Option<Arc<Coordinator>>,
    last_refresh: Mutex<Option<Instant>>,
    allocator: memory::AllocatorSample,
    competitions: IntGaugeVec,
    entries: IntGaugeVec,
    tickets: IntGaugeVec,
    payouts: IntGaugeVec,
    payout_jobs_open: IntGauge,
    payout_jobs_failed: IntGauge,
    payout_jobs_retrying: IntGauge,
    payout_job_oldest_open_age: IntGauge,
    /// Competitions waiting for funding to confirm whose last check could not read the chain.
    funding_checks_failing: IntGauge,
    winners_owed: IntGauge,
    winners_owed_sat: IntGauge,
    winner_sweeps_held: IntGauge,
    background_thread_up: IntGaugeVec,
}

impl Metrics {
    pub fn new(
        store: Arc<CompetitionStore>,
        background_threads: Arc<HashMap<String, JoinHandle<()>>>,
    ) -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        coordinator_metrics::register_process_metrics(&registry)?;
        registry.register(Box::new(PAYOUT_SEND_FAILURES.clone()))?;
        for reason in PAYMENT_FAILURE_REASONS {
            PAYOUT_SEND_FAILURES.with_label_values(&[reason]);
        }

        let gauge_vec = |name: &str, help: &str, label: &str| {
            let gauge = IntGaugeVec::new(Opts::new(name, help), &[label])?;
            registry.register(Box::new(gauge.clone()))?;
            Ok::<_, prometheus::Error>(gauge)
        };
        let gauge = |name: &str, help: &str| {
            let gauge = IntGauge::new(name, help)?;
            registry.register(Box::new(gauge.clone()))?;
            Ok::<_, prometheus::Error>(gauge)
        };

        let metrics = Self {
            competitions: gauge_vec(
                "coordinator_competitions",
                "Competitions by lifecycle state",
                "state",
            )?,
            entries: gauge_vec(
                "coordinator_entries",
                "Entries with a paid ticket (paid) and entries whose owner signed (signed)",
                "status",
            )?,
            tickets: gauge_vec("coordinator_tickets", "Tickets by status", "status")?,
            payouts: gauge_vec(
                "coordinator_payouts",
                "Lightning payouts by status",
                "status",
            )?,
            payout_jobs_open: gauge(
                "coordinator_payout_jobs_open",
                "Automatic payout jobs neither completed nor failed",
            )?,
            payout_jobs_failed: gauge(
                "coordinator_payout_jobs_failed",
                "Failed automatic payout jobs whose entry is still unpaid and has no later job",
            )?,
            payout_jobs_retrying: gauge(
                "coordinator_payout_jobs_retrying",
                "Open automatic payout jobs that failed at least once and will retry",
            )?,
            payout_job_oldest_open_age: gauge(
                "coordinator_payout_job_oldest_open_age_seconds",
                "Age of the oldest open automatic payout job, 0 when none is open",
            )?,
            funding_checks_failing: gauge(
                "coordinator_funding_checks_failing",
                "Competitions waiting for their funding to confirm whose last check could not read the chain",
            )?,
            winners_owed: gauge(
                "coordinator_winners_owed",
                "Winners whose Lightning payout window closed unpaid and whom no operator has recorded paying",
            )?,
            winners_owed_sat: gauge(
                "coordinator_winners_owed_sat",
                "Sats owed to winners whose Lightning payout window closed unpaid",
            )?,
            winner_sweeps_held: gauge(
                "coordinator_winner_sweeps_held",
                "Owed winners whose split output waits for an operator to approve its sweep",
            )?,
            background_thread_up: gauge_vec(
                "coordinator_background_thread_up",
                "Whether a background worker is running (1) or has stopped (0)",
                "thread",
            )?,
            registry,
            store,
            background_threads,
            arkade: None,
            coordinator: None,
            last_refresh: Mutex::new(None),
            allocator: memory::AllocatorSample::default(),
        };

        let build_info = IntGaugeVec::new(
            Opts::new("coordinator_build_info", "Coordinator build information"),
            &["version"],
        )?;
        build_info
            .with_label_values(&[env!("CARGO_PKG_VERSION")])
            .set(1);
        metrics.registry.register(Box::new(build_info))?;
        Ok(metrics)
    }

    pub fn with_arkade_health(mut self, arkade: Arc<ArkadeHealth>) -> Self {
        self.arkade = Some(arkade);
        self
    }

    /// Have each scrape renew the read of the outputs at `coordinator`'s key's address once it
    /// is old. The scrape does not wait for it: the gauges carry the last read and its time.
    pub fn with_settled_outputs(mut self, coordinator: Arc<Coordinator>) -> Self {
        self.coordinator = Some(coordinator);
        self
    }

    /// Render every metric in the Prometheus text format.
    pub async fn render(&self) -> String {
        memory::refresh(&self.allocator).await;
        self.refresh_threads();
        if let Some(arkade) = &self.arkade {
            arkade.unavailable(time::OffsetDateTime::now_utc());
        }
        if let Some(coordinator) = &self.coordinator {
            coordinator.settled_outputs(Duration::ZERO).await;
        }
        self.refresh_database().await;
        let mut buffer = Vec::new();
        if let Err(error) = TextEncoder::new().encode(&self.registry.gather(), &mut buffer) {
            warn!("Cannot encode metrics: {error}");
        }
        String::from_utf8(buffer).unwrap_or_default()
    }

    fn refresh_threads(&self) {
        for (name, handle) in self.background_threads.iter() {
            self.background_thread_up
                .with_label_values(&[name])
                .set(i64::from(!handle.is_finished()));
        }
    }

    /// Recompute the database gauges unless they are fresher than the refresh interval.
    /// Concurrent scrapes wait for one refresh instead of each querying the database.
    async fn refresh_database(&self) {
        let mut last_refresh = self.last_refresh.lock().await;
        if last_refresh.is_some_and(|at| at.elapsed() < DB_REFRESH_INTERVAL) {
            return;
        }
        // On an error the previous values stay, and the next scrape tries again.
        match self.store.competition_state_counts().await {
            Ok(counts) => {
                for state in COMPETITION_STATES {
                    self.competitions.with_label_values(&[state]).set(0);
                }
                for (state, count) in counts.states {
                    self.competitions.with_label_values(&[state]).set(count);
                }
                self.funding_checks_failing
                    .set(counts.funding_checks_failing);
            }
            Err(error) => {
                warn!("Cannot count competitions for metrics: {error}");
                return;
            }
        }
        let counts = match self.store.store_counts().await {
            Ok(counts) => counts,
            Err(error) => {
                warn!("Cannot count entries and payouts for metrics: {error}");
                return;
            }
        };
        self.entries
            .with_label_values(&["paid"])
            .set(counts.entries_paid);
        self.entries
            .with_label_values(&["signed"])
            .set(counts.entries_signed);
        for status in &TICKET_STATUSES {
            self.tickets
                .with_label_values(&[ticket_status_label(status)])
                .set(0);
        }
        for (status, count) in &counts.tickets {
            self.tickets
                .with_label_values(&[ticket_status_label(status)])
                .set(*count);
        }
        self.payouts
            .with_label_values(&["pending"])
            .set(counts.payouts_pending);
        self.payouts
            .with_label_values(&["succeeded"])
            .set(counts.payouts_succeeded);
        self.payouts
            .with_label_values(&["failed"])
            .set(counts.payouts_failed);
        self.payout_jobs_open.set(counts.payout_jobs_open);
        self.payout_jobs_failed.set(counts.payout_jobs_failed);
        self.payout_jobs_retrying.set(counts.payout_jobs_retrying);
        self.payout_job_oldest_open_age
            .set(counts.oldest_open_payout_job_age_secs);
        match self.store.owed_winner_counts().await {
            Ok(owed) => {
                self.winners_owed.set(owed.owed);
                self.winners_owed_sat.set(owed.owed_sats);
                self.winner_sweeps_held.set(owed.sweeps_held);
            }
            Err(error) => {
                warn!("Cannot count owed winners for metrics: {error}");
                return;
            }
        }
        *last_refresh = Some(Instant::now());
    }
}

/// The metrics listener's router: `GET /metrics`, and 404 for every other path.
pub fn metrics_app(metrics: Arc<Metrics>) -> Router {
    Router::new()
        .route("/metrics", get(serve_metrics))
        .with_state(metrics)
}

async fn serve_metrics(State(metrics): State<Arc<Metrics>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        metrics.render().await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn metrics(directory: &tempfile::TempDir) -> (Arc<Metrics>, DBConnection) {
        let database = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let store = Arc::new(CompetitionStore::new(database.clone()));
        let running = tokio::spawn(std::future::pending::<()>());
        let finished = tokio::spawn(async {});
        while !finished.is_finished() {
            tokio::task::yield_now().await;
        }
        let threads = HashMap::from([
            ("running_worker".to_string(), running),
            ("stopped_worker".to_string(), finished),
        ]);
        let metrics = Metrics::new(store, Arc::new(threads)).unwrap();
        (Arc::new(metrics), database)
    }

    async fn get(app: Router, path: &str) -> (StatusCode, String) {
        let response = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn renders_every_metric_family() {
        let directory = tempfile::tempdir().unwrap();
        let (metrics, database) = metrics(&directory).await;
        COMPETITION_STEP_FAILURES.inc();
        record_payout_result(true);

        let (status, body) = get(metrics_app(metrics), "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        for family in [
            "coordinator_competitions",
            "coordinator_entries",
            "coordinator_tickets",
            "coordinator_payouts",
            "coordinator_payout_jobs_open",
            "coordinator_payout_jobs_failed",
            "coordinator_payout_jobs_retrying",
            "coordinator_payout_job_oldest_open_age_seconds",
            "coordinator_funding_checks_failing",
            "coordinator_winners_owed",
            "coordinator_winners_owed_sat",
            "coordinator_winner_sweeps_held",
            "coordinator_background_thread_up",
            "coordinator_payout_attempts_total",
            "coordinator_payout_send_failures_total",
            "coordinator_payment_persist_failures_total",
            "coordinator_competition_step_failures_total",
            "coordinator_telemetry_events_dropped_total",
            "coordinator_arkade_unavailable",
            "coordinator_settle_only",
            "coordinator_signup_pow_checks_total",
            "coordinator_signup_pow_difficulty_bits",
            "coordinator_payout_holds",
            "coordinator_recovery_relay_publishes_total",
            "coordinator_recovery_outbox_depth",
            "coordinator_recovery_deletions_total",
            "coordinator_recovery_republish_queued_total",
            "coordinator_escrow_subscription_up",
            "coordinator_escrow_subscription_escrows",
            "coordinator_entry_form_unavailable",
            "coordinator_settled_contract_outputs_sat",
            "coordinator_settled_contract_outputs",
            "coordinator_settled_contract_outputs_read_timestamp_seconds",
            "coordinator_ark_wallet_sat",
            "coordinator_ark_wallet_earliest_expiry_timestamp_seconds",
            "coordinator_ark_wallet_last_board_success_timestamp_seconds",
            "coordinator_ark_wallet_last_board_failure_timestamp_seconds",
            "coordinator_ark_wallet_read_timestamp_seconds",
            "coordinator_build_info",
        ] {
            assert!(
                body.contains(&format!("# TYPE {family} ")),
                "missing {family} in:\n{body}"
            );
        }
        for sample in [
            "coordinator_competitions{state=\"collecting_entries\"} 0",
            "coordinator_tickets{status=\"expired\"} 0",
            "coordinator_payouts{status=\"failed\"} 0",
            "coordinator_payout_job_oldest_open_age_seconds 0",
            "coordinator_winners_owed 0",
            "coordinator_funding_checks_failing 0",
            "coordinator_background_thread_up{thread=\"running_worker\"} 1",
            "coordinator_background_thread_up{thread=\"stopped_worker\"} 0",
            "coordinator_payout_attempts_total{result=\"failed\"}",
            "coordinator_recovery_relay_publishes_total{result=\"failed\"}",
            "coordinator_recovery_deletions_total{kind=\"entry\"}",
            "coordinator_signup_pow_checks_total{result=\"too_easy\"}",
            "coordinator_payout_send_failures_total{reason=\"FAILURE_REASON_NO_ROUTE\"}",
            "coordinator_payout_send_failures_total{reason=\"other\"}",
            "coordinator_payment_persist_failures_total{reason=\"busy\"}",
            "coordinator_payment_persist_failures_total{reason=\"queue_full\"}",
            "coordinator_payment_persist_failures_total{reason=\"error\"}",
        ] {
            assert!(body.contains(sample), "missing {sample} in:\n{body}");
        }
        assert!(body.contains(&format!(
            "coordinator_build_info{{version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        )));
        database.close().await.unwrap();
    }

    /// Each balance ark-swapd reports is exported as it is; one an older ark-swapd leaves out is
    /// NaN, never zero.
    #[tokio::test]
    async fn ark_wallet_balances_keep_missing_ones_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let (metrics, database) = metrics(&directory).await;
        let wallet: SwapWallet = serde_json::from_str(
            r#"{"boarding_address":"tb1p","payable_sat":142572,"expiring_sat":0,"boarding_sat":0,
                "earliest_expiry":1791344880,"last_board_success_at":1791022847}"#,
        )
        .unwrap();
        assert_eq!(wallet.recoverable_sat, None);
        assert!(wallet.last_board_failure.is_none());

        let read_at = time::OffsetDateTime::from_unix_timestamp(1_791_022_900).unwrap();
        record_ark_wallet(&wallet, read_at);

        let body = metrics.render().await;
        for expected in [
            "coordinator_ark_wallet_sat{balance=\"payable\"} 142572",
            "coordinator_ark_wallet_sat{balance=\"boarding\"} 0",
            "coordinator_ark_wallet_sat{balance=\"expiring\"} 0",
            "coordinator_ark_wallet_sat{balance=\"recoverable\"} NaN",
            "coordinator_ark_wallet_earliest_expiry_timestamp_seconds 1791344880",
            "coordinator_ark_wallet_last_board_success_timestamp_seconds 1791022847",
            "coordinator_ark_wallet_last_board_failure_timestamp_seconds NaN",
            "coordinator_ark_wallet_read_timestamp_seconds 1791022900",
        ] {
            assert!(body.contains(expected), "missing {expected} in:\n{body}");
        }
        database.close().await.unwrap();
    }

    #[tokio::test]
    async fn serves_nothing_but_metrics() {
        let directory = tempfile::tempdir().unwrap();
        let (metrics, database) = metrics(&directory).await;
        for path in [
            "/",
            "/health_check",
            "/api/v1/competitions",
            "/metrics/extra",
        ] {
            let (status, _) = get(metrics_app(metrics.clone()), path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        }
        database.close().await.unwrap();
    }
}
