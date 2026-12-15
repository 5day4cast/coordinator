//! Process-wide Prometheus metric statics and helpers shared across coordinator crates.
//!
//! Database-derived gauges and the Axum `/metrics` listener stay in `coordinator::metrics`.

use prometheus::{
    Gauge, GaugeVec, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec,
    Opts, Registry,
};
use std::sync::LazyLock;

pub mod memory;
pub use memory::{
    allocator_trimmed, anonymous_footprint_bytes, checkpoint_bytes, checkpoint_deleted,
    checkpoint_encode_buffer_bytes, checkpoint_retention, checkpoint_written_bytes,
    competitions_db_free_bytes,
};

/// Lightning payout attempts by the result recorded for them. Each payout row counts
/// once, when it first becomes succeeded or failed.
static PAYOUT_ATTEMPTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_payout_attempts_total",
            "Lightning payout attempts by recorded result",
        ),
        &["result"],
    )
    .expect("valid metric")
});

/// Sends of a payout invoice that LND failed, by its failure reason. One payout counts once
/// for every send that failed, so a payout waiting for a route counts again at each retry.
pub static PAYOUT_SEND_FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_payout_send_failures_total",
            "Failed sends of a Lightning payout invoice by LND failure reason",
        ),
        &["reason"],
    )
    .expect("valid metric")
});

/// Writes of a payout's payment outcome that the database refused, by reason: `busy` (another
/// connection held SQLite's write lock past the busy timeout), `queue_full` (the write queue was
/// full) or `error`. Every refused write counts, also one that a retry or the payout watcher's
/// next sweep recorded later.
pub static PAYMENT_PERSIST_FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_payment_persist_failures_total",
            "Refused writes of a payout's payment outcome by reason",
        ),
        &["reason"],
    )
    .expect("valid metric")
});

const PAYMENT_PERSIST_FAILURE_REASONS: [&str; 3] = ["busy", "queue_full", "error"];

/// Fee-bumps of the coordinator's own stuck settlement transactions through their anchors, by
/// the transaction (`outcome`, `expiry`, `split`) and the result.
pub static CPFP_BUMPS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_cpfp_bumps_total",
            "Fee-bumps of stuck settlement transactions through their anchors, by transaction and result",
        ),
        &["tx", "result"],
    )
    .expect("valid metric")
});

const CPFP_TXS: [&str; 3] = ["outcome", "expiry", "split"];
const CPFP_RESULTS: [&str; 6] = [
    "broadcast",
    "capped",
    "over_budget",
    "no_coin",
    "parent_rejected",
    "failed",
];

/// Sats the coordinator's CPFP children paid in fees, child by child as each was broadcast.
pub static CPFP_FEES_SAT: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::new(
        "coordinator_cpfp_fees_sat_total",
        "Sats paid in fees by the coordinator's CPFP children of settlement transactions",
    )
    .expect("valid metric")
});

/// Competition steps that returned an error; the runner retries them with backoff.
pub static COMPETITION_STEP_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::new(
        "coordinator_competition_step_failures_total",
        "Competition lifecycle steps that failed and will be retried",
    )
    .expect("valid metric")
});

/// Browser telemetry events dropped by the per-session or global caps, or because the
/// endpoint does not know their type.
pub static TELEMETRY_EVENTS_DROPPED: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::new(
        "coordinator_telemetry_events_dropped_total",
        "Browser telemetry events dropped by caps or as unknown",
    )
    .expect("valid metric")
});

/// Recovery events offered to a relay, by whether the relay took them (`accepted`) or not
/// (`failed`: refused, no answer, or unreachable).
pub static RECOVERY_RELAY_PUBLISHES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_recovery_relay_publishes_total",
            "Recovery events offered to a relay, by result",
        ),
        &["result"],
    )
    .expect("valid metric")
});

/// Recovery events offered to relays by relay class (`operator` or `player`) and result
/// (`accepted` or `failed`). Never labeled by player relay URL.
pub static RECOVERY_DELIVERY_PUBLISHES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_recovery_delivery_publishes_total",
            "Recovery events offered to relays by class (operator or player) and result",
        ),
        &["class", "result"],
    )
    .expect("valid metric")
});

/// Recovery events not yet taken by every relay. Set by the recovery publisher.
pub static RECOVERY_OUTBOX_DEPTH: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_recovery_outbox_depth",
        "Recovery events waiting to be published",
    )
    .expect("valid metric")
});

/// The kinds of recovery record, as the record gauges label them.
pub const RECOVERY_RECORD_KINDS: [&str; 4] = ["wallet", "key", "entry", "competition"];

/// Recovery records kept on the relays, by kind: every record not retired.
pub static RECOVERY_RECORDS_LIVE: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        Opts::new(
            "coordinator_recovery_records_live",
            "Recovery records kept on the relays, by kind",
        ),
        &["kind"],
    )
    .expect("valid metric")
});

/// Live recovery records whose money is settled, waiting out the grace period before their
/// deletion, by kind.
pub static RECOVERY_RECORDS_SETTLED: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        Opts::new(
            "coordinator_recovery_records_settled",
            "Live recovery records whose money is settled, waiting to be deleted, by kind",
        ),
        &["kind"],
    )
    .expect("valid metric")
});

/// NIP-09 deletions of settled recovery records that every relay took, by the kind of record.
pub static RECOVERY_DELETIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_recovery_deletions_total",
            "Deletions of settled recovery records published to every relay, by kind",
        ),
        &["kind"],
    )
    .expect("valid metric")
});

/// Live recovery records a configured relay has not taken: what a republish to it has left.
pub static RECOVERY_RELAY_MISSING: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        Opts::new(
            "coordinator_recovery_relay_missing",
            "Live recovery records a relay has not taken",
        ),
        &["relay"],
    )
    .expect("valid metric")
});

/// Recovery records an operator queued again with a republish.
pub static RECOVERY_REPUBLISHED: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::new(
        "coordinator_recovery_republish_queued_total",
        "Recovery records queued again by an operator's republish",
    )
    .expect("valid metric")
});

/// Proofs of work account creations carried, by result.
pub static SIGNUP_POW_CHECKS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_signup_pow_checks_total",
            "Proofs of work checked on account creation, by result",
        ),
        &["result"],
    )
    .expect("valid metric")
});

const SIGNUP_POW_RESULTS: [&str; 8] = [
    "verified",
    "missing",
    "malformed",
    "forged",
    "expired",
    "too_easy",
    "wrong_nonce",
    "reused",
];

/// Leading zero bits a new account's proof of work needs now; 0 while proofs are off.
pub static SIGNUP_POW_DIFFICULTY: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_signup_pow_difficulty_bits",
        "Leading zero bits a new account's proof of work needs, 0 while proofs are off",
    )
    .expect("valid metric")
});

/// Whether entries to Arkade competitions are paused because the Arkade server is failing
/// batch steps (1) or not (0).
pub static ARKADE_UNAVAILABLE: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_arkade_unavailable",
        "Whether entries are paused because the Arkade server is failing batch steps",
    )
    .expect("valid metric")
});

/// Whether the coordinator runs in settle-only mode (1) or takes new money (0).
pub static SETTLE_ONLY: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_settle_only",
        "Whether the coordinator settles what it owes and takes no new competitions, tickets or entries",
    )
    .expect("valid metric")
});

/// Lightning payouts held for an operator because LND reported a payment the database has no
/// record of, for an amount the entry could be owed.
pub static PAYOUT_HOLDS: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_payout_holds",
        "Lightning payouts held until an operator checks a payment LND made that the database does not know",
    )
    .expect("valid metric")
});

/// Whether the LND invoice subscription is connected (1) or not (0).
pub static LN_INVOICE_SUBSCRIPTION_UP: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_ln_invoice_subscription_up",
        "Whether the LND invoice subscription is connected",
    )
    .expect("valid metric")
});

/// Whether the LND payment subscription is connected (1) or not (0).
pub static LN_PAYMENT_SUBSCRIPTION_UP: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_ln_payment_subscription_up",
        "Whether the LND payment subscription is connected",
    )
    .expect("valid metric")
});

/// Whether the Arkade subscription watching pending escrows is as it should be (1) or down (0).
pub static ESCROW_SUBSCRIPTION_UP: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_escrow_subscription_up",
        "Whether the Arkade escrow subscription is open, or idle with no escrow pending (1), or down (0)",
    )
    .expect("valid metric")
});

/// How many pending escrows the open Arkade subscription watches; 0 while it is idle or down.
pub static ESCROW_SUBSCRIPTION_ESCROWS: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_escrow_subscription_escrows",
        "Pending escrows the open Arkade subscription watches, 0 while it is idle or down",
    )
    .expect("valid metric")
});

/// Competitions taking entries whose entry form cannot be completed because forecasts are
/// missing.
pub static ENTRY_FORM_UNAVAILABLE: LazyLock<IntGauge> = LazyLock::new(|| {
    IntGauge::new(
        "coordinator_entry_form_unavailable",
        "Competitions taking entries whose entry form cannot be completed because forecasts are missing",
    )
    .expect("valid metric")
});

static SETTLED_OUTPUTS_SAT: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_settled_contract_outputs_sat",
        "Sats in unspent outputs at the coordinator key's address, where settled contracts pay",
    ))
});

static SETTLED_OUTPUTS: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_settled_contract_outputs",
        "Unspent outputs at the coordinator key's address, where settled contracts pay",
    ))
});

static SETTLED_OUTPUTS_READ: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_settled_contract_outputs_read_timestamp_seconds",
        "When the outputs at the coordinator key's address were last read",
    ))
});

/// How long loading the operator's competition inventory took, by stage.
pub static OPERATOR_INVENTORY_LOAD_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "coordinator_operator_inventory_load_seconds",
            "Time to load the operator's competition inventory, by stage",
        )
        .buckets(vec![0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0]),
        &["stage"],
    )
    .expect("valid metric")
});

const OPERATOR_INVENTORY_STAGES: [&str; 6] = [
    "competitions",
    "queues",
    "refunds",
    "write_offs",
    "encode",
    "total",
];

/// Loads of the operator's competition inventory, by result: `ok` or `failed`.
pub static OPERATOR_INVENTORY_LOADS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_operator_inventory_loads_total",
            "Loads of the operator's competition inventory, by result",
        ),
        &["result"],
    )
    .expect("valid metric")
});

/// When the operator's competition inventory last loaded, in UNIX seconds.
pub static OPERATOR_INVENTORY_LOADED: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_operator_inventory_loaded_timestamp_seconds",
        "When the operator's competition inventory last loaded",
    ))
});

/// Requests for the operator's competition inventory answered 503, by why.
pub static OPERATOR_INVENTORY_UNAVAILABLE: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "coordinator_operator_inventory_unavailable_total",
            "Requests for the operator's competition inventory answered 503, by why",
        ),
        &["reason"],
    )
    .expect("valid metric")
});

/// Transactions the Arkade escrow subscription reported.
pub static ESCROW_EVENTS: LazyLock<IntCounter> = LazyLock::new(|| {
    IntCounter::new(
        "coordinator_escrow_events_total",
        "Transactions the Arkade escrow subscription reported",
    )
    .expect("valid metric")
});

static ARK_WALLET_SAT: LazyLock<GaugeVec> = LazyLock::new(|| {
    let gauge = GaugeVec::new(
        Opts::new(
            "coordinator_ark_wallet_sat",
            "ark-swapd's Ark wallet by balance, in sats, at the last read",
        ),
        &["balance"],
    )
    .expect("valid metric");
    for (balance, _) in ark_wallet_balances(&ArkWalletSnapshot::default()) {
        gauge.with_label_values(&[balance]).set(f64::NAN);
    }
    gauge
});

static ARK_WALLET_EARLIEST_EXPIRY: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_ark_wallet_earliest_expiry_timestamp_seconds",
        "When the Ark wallet's first spendable VTXO expires",
    ))
});

static ARK_WALLET_LAST_BOARD_SUCCESS: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_ark_wallet_last_board_success_timestamp_seconds",
        "When a batch last took one of ark-swapd's boards or renewals",
    ))
});

static ARK_WALLET_LAST_BOARD_FAILURE: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_ark_wallet_last_board_failure_timestamp_seconds",
        "When the Arkade server last failed one of ark-swapd's boards or renewals",
    ))
});

static ARK_WALLET_READ: LazyLock<Gauge> = LazyLock::new(|| {
    unknown(Gauge::new(
        "coordinator_ark_wallet_read_timestamp_seconds",
        "When the coordinator last read ark-swapd's wallet",
    ))
});

/// Pure balance/timestamp snapshot of ark-swapd's Ark wallet for metrics export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArkWalletSnapshot {
    pub payable_sat: Option<u64>,
    pub boarding_sat: Option<u64>,
    pub expiring_sat: Option<u64>,
    pub recoverable_sat: Option<u64>,
    pub earliest_expiry: Option<i64>,
    pub last_board_success_at: Option<i64>,
    pub last_board_failure_at: Option<i64>,
}

/// The balances `coordinator_ark_wallet_sat` reports, each with its value from `wallet`.
fn ark_wallet_balances(wallet: &ArkWalletSnapshot) -> [(&'static str, f64); 4] {
    let sat = |value: Option<u64>| value.map_or(f64::NAN, |sat| sat as f64);
    [
        ("payable", sat(wallet.payable_sat)),
        ("boarding", sat(wallet.boarding_sat)),
        ("expiring", sat(wallet.expiring_sat)),
        ("recoverable", sat(wallet.recoverable_sat)),
    ]
}

/// A gauge that reads NaN until it is first set.
pub(crate) fn unknown(gauge: prometheus::Result<Gauge>) -> Gauge {
    let gauge = gauge.expect("valid metric");
    gauge.set(f64::NAN);
    gauge
}

fn timestamp(seconds: Option<i64>) -> f64 {
    seconds.map_or(f64::NAN, |at| at as f64)
}

/// Record what a read of ark-swapd's wallet reported. A field an older ark-swapd leaves out
/// reads NaN.
pub fn record_ark_wallet_snapshot(wallet: &ArkWalletSnapshot, read_at: time::OffsetDateTime) {
    for (balance, value) in ark_wallet_balances(wallet) {
        ARK_WALLET_SAT.with_label_values(&[balance]).set(value);
    }
    ARK_WALLET_EARLIEST_EXPIRY.set(timestamp(wallet.earliest_expiry));
    ARK_WALLET_LAST_BOARD_SUCCESS.set(timestamp(wallet.last_board_success_at));
    ARK_WALLET_LAST_BOARD_FAILURE.set(timestamp(wallet.last_board_failure_at));
    ARK_WALLET_READ.set(read_at.unix_timestamp() as f64);
}

/// Record a read of the outputs at the coordinator key's address.
pub fn record_settled_outputs(outputs: u64, sats: u64, read_at: time::OffsetDateTime) {
    SETTLED_OUTPUTS.set(outputs as f64);
    SETTLED_OUTPUTS_SAT.set(sats as f64);
    SETTLED_OUTPUTS_READ.set(read_at.unix_timestamp() as f64);
}

/// Record a payout reaching its final result for the first time.
pub fn record_payout_result(succeeded: bool) {
    PAYOUT_ATTEMPTS
        .with_label_values(&[if succeeded { "succeeded" } else { "failed" }])
        .inc();
}

/// Record a failed send of a payout invoice.
pub fn record_payout_send_failure(reason: &'static str) {
    PAYOUT_SEND_FAILURES.with_label_values(&[reason]).inc();
}

/// Record a refused write of a payment outcome (`busy`, `queue_full`, or `error`).
pub fn record_payment_persist_failure(reason: &'static str) {
    PAYMENT_PERSIST_FAILURES.with_label_values(&[reason]).inc();
}

/// Register all process-wide metric statics (except `PAYOUT_SEND_FAILURES`, which the caller
/// registers with its Lightning failure labels) and memory accounting collectors onto `registry`.
pub fn register_process_metrics(registry: &Registry) -> prometheus::Result<()> {
    memory::register(registry)?;
    registry.register(Box::new(PAYOUT_ATTEMPTS.clone()))?;
    registry.register(Box::new(PAYMENT_PERSIST_FAILURES.clone()))?;
    registry.register(Box::new(COMPETITION_STEP_FAILURES.clone()))?;
    registry.register(Box::new(ARKADE_UNAVAILABLE.clone()))?;
    registry.register(Box::new(SETTLE_ONLY.clone()))?;
    registry.register(Box::new(SIGNUP_POW_CHECKS.clone()))?;
    registry.register(Box::new(SIGNUP_POW_DIFFICULTY.clone()))?;
    for result in SIGNUP_POW_RESULTS {
        SIGNUP_POW_CHECKS.with_label_values(&[result]);
    }
    registry.register(Box::new(PAYOUT_HOLDS.clone()))?;
    registry.register(Box::new(RECOVERY_RELAY_PUBLISHES.clone()))?;
    registry.register(Box::new(RECOVERY_DELIVERY_PUBLISHES.clone()))?;
    registry.register(Box::new(RECOVERY_OUTBOX_DEPTH.clone()))?;
    registry.register(Box::new(RECOVERY_RECORDS_LIVE.clone()))?;
    registry.register(Box::new(RECOVERY_RECORDS_SETTLED.clone()))?;
    registry.register(Box::new(RECOVERY_DELETIONS.clone()))?;
    registry.register(Box::new(RECOVERY_RELAY_MISSING.clone()))?;
    registry.register(Box::new(RECOVERY_REPUBLISHED.clone()))?;
    registry.register(Box::new(LN_INVOICE_SUBSCRIPTION_UP.clone()))?;
    registry.register(Box::new(LN_PAYMENT_SUBSCRIPTION_UP.clone()))?;
    registry.register(Box::new(ESCROW_SUBSCRIPTION_UP.clone()))?;
    registry.register(Box::new(ESCROW_SUBSCRIPTION_ESCROWS.clone()))?;
    registry.register(Box::new(ESCROW_EVENTS.clone()))?;
    registry.register(Box::new(CPFP_BUMPS.clone()))?;
    registry.register(Box::new(CPFP_FEES_SAT.clone()))?;
    registry.register(Box::new(TELEMETRY_EVENTS_DROPPED.clone()))?;
    for tx in CPFP_TXS {
        for result in CPFP_RESULTS {
            CPFP_BUMPS.with_label_values(&[tx, result]);
        }
    }
    registry.register(Box::new(ENTRY_FORM_UNAVAILABLE.clone()))?;
    registry.register(Box::new(ARK_WALLET_SAT.clone()))?;
    registry.register(Box::new(OPERATOR_INVENTORY_LOAD_SECONDS.clone()))?;
    registry.register(Box::new(OPERATOR_INVENTORY_LOADS.clone()))?;
    registry.register(Box::new(OPERATOR_INVENTORY_UNAVAILABLE.clone()))?;
    for gauge in [
        &*OPERATOR_INVENTORY_LOADED,
        &*ARK_WALLET_EARLIEST_EXPIRY,
        &*ARK_WALLET_LAST_BOARD_SUCCESS,
        &*ARK_WALLET_LAST_BOARD_FAILURE,
        &*ARK_WALLET_READ,
        &*SETTLED_OUTPUTS_SAT,
        &*SETTLED_OUTPUTS,
        &*SETTLED_OUTPUTS_READ,
    ] {
        registry.register(Box::new(gauge.clone()))?;
    }
    for result in ["succeeded", "failed"] {
        PAYOUT_ATTEMPTS.with_label_values(&[result]);
    }
    for stage in OPERATOR_INVENTORY_STAGES {
        OPERATOR_INVENTORY_LOAD_SECONDS.with_label_values(&[stage]);
    }
    for result in ["ok", "failed"] {
        OPERATOR_INVENTORY_LOADS.with_label_values(&[result]);
    }
    for reason in ["refreshing", "failed"] {
        OPERATOR_INVENTORY_UNAVAILABLE.with_label_values(&[reason]);
    }
    for reason in PAYMENT_PERSIST_FAILURE_REASONS {
        PAYMENT_PERSIST_FAILURES.with_label_values(&[reason]);
    }
    for result in ["accepted", "failed"] {
        RECOVERY_RELAY_PUBLISHES.with_label_values(&[result]);
        for class in ["operator", "player"] {
            RECOVERY_DELIVERY_PUBLISHES.with_label_values(&[class, result]);
        }
    }
    for kind in RECOVERY_RECORD_KINDS {
        RECOVERY_DELETIONS.with_label_values(&[kind]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ark_wallet_balances_keep_missing_ones_unknown() {
        let wallet = ArkWalletSnapshot {
            payable_sat: Some(142_572),
            boarding_sat: Some(0),
            expiring_sat: Some(0),
            recoverable_sat: None,
            earliest_expiry: Some(1_791_344_880),
            last_board_success_at: Some(1_791_022_847),
            last_board_failure_at: None,
        };
        let balances = ark_wallet_balances(&wallet);
        assert_eq!(balances[0], ("payable", 142_572.0));
        assert_eq!(balances[1], ("boarding", 0.0));
        assert_eq!(balances[2], ("expiring", 0.0));
        assert_eq!(balances[3].0, "recoverable");
        assert!(balances[3].1.is_nan(), "not reported");
        assert_eq!(timestamp(wallet.earliest_expiry), 1_791_344_880.0);
        assert!(timestamp(None).is_nan());
    }
}
