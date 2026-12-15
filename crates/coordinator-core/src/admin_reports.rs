//! Pure admin report view models (funds, payments, scorecard, stats, ux, wallet) shared
//! between server reporting queries and `coordinator-templates`.

pub mod funds {
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::competition::ArkCommitment;

    /// Pre-decoded public Bitcoin transaction view for template rendering without `bitcoin`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TxDiagramView {
        pub txid: String,
        pub decoded_json: String,
        pub raw_hex: String,
    }

    /// One child pool link for admin funds navigation.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct FundsPoolLink {
        pub competition_id: Uuid,
        pub pool_index: u32,
        pub players: usize,
    }

    /// Queue metadata for admin funds navigation.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct FundsQueueView {
        pub entries: u64,
        pub stake_sats: u64,
        pub pools: Vec<FundsPoolLink>,
    }

    /// Pure competition summary for admin funds rendering (decoupled from `Competition`/`bitcoin`/`dlctix`).
    #[derive(Debug, Clone, Default)]
    pub struct FundsCompetitionView {
        pub id: Uuid,
        pub is_queued: bool,
        pub cancelled_at: Option<OffsetDateTime>,
        pub failed_at: Option<OffsetDateTime>,
        pub pools_formed_at: Option<OffsetDateTime>,
        pub entry_fee_sats: u64,
        pub service_fee_sats: u64,
        pub pool_index: Option<u32>,
        pub funding_outpoint: Option<(String, u32)>,
        pub funding_amount_sats: Option<u64>,
        pub funding_confirmed: bool,
        pub funding_broadcasted: bool,
        pub expiry_broadcasted: bool,
        pub funding_transaction: Option<TxDiagramView>,
        pub outcome_transaction: Option<TxDiagramView>,
        pub queue: Option<FundsQueueView>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct FundsTicket {
        pub ticket_id: String,
        pub competition_id: String,
        pub entry_id: Option<String>,
        pub entry_pubkey: Option<String>,
        pub payment_hash: String,
        pub invoice: Option<String>,
        pub paid_at: Option<String>,
        pub settled_at: Option<String>,
        pub released_at: Option<String>,
        pub network_fee_sats: i64,
        pub escrow_address: Option<String>,
        pub swap_id: Option<String>,
        pub vtxo: Option<String>,
        pub escrow_sats: Option<i64>,
        pub funded_at: Option<i64>,
        /// Derived from the escrow script; the script itself never leaves the store projection.
        pub refund_opens_at: Option<i64>,
        pub escrow_pooled: bool,
        pub sellback_at: Option<String>,
        pub reclaimed_at: Option<String>,
        pub legacy_escrow_tx: Option<String>,
        pub legacy_reclaimed_at: Option<String>,
        pub refund_id: Option<String>,
        pub refund_hash: Option<String>,
        pub refund_invoice: Option<String>,
        pub refund_state: Option<String>,
        pub refund_ark_txid: Option<String>,
        pub refund_fee_sats: Option<i64>,
        pub refund_created_at: Option<i64>,
        pub refund_updated_at: Option<i64>,
        pub refund_error: Option<String>,
        pub write_off: Option<String>,
        pub write_off_at: Option<i64>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct FundsPayout {
        pub id: String,
        pub entry_id: String,
        pub invoice: String,
        pub payment_hash: Option<String>,
        pub amount_sats: i64,
        pub initiated_at: String,
        pub succeeded_at: Option<String>,
        pub failed_at: Option<String>,
        pub send_attempts: i64,
        pub next_send_at: Option<i64>,
        pub lightning_address: Option<String>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct FundsJob {
        pub id: String,
        pub payout_id: Option<String>,
        pub attempts: i64,
        pub retry_at: i64,
        pub completed_at: Option<i64>,
        pub failed_at: Option<i64>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct TicketFlow {
        pub ticket: FundsTicket,
        pub payouts: Vec<FundsPayout>,
        pub jobs: Vec<FundsJob>,
    }

    /// Template-ready ticket flow with BOLT11 invoice amounts, contract entitlement, and
    /// decoded legacy escrow transaction computed ahead of rendering.
    #[derive(Debug, Clone, Default)]
    pub struct FundsTicketFlowView {
        pub flow: TicketFlow,
        pub invoice_sats: Option<u64>,
        pub refund_invoice_sats: Option<u64>,
        pub payout_owed_sats: Option<u64>,
        pub legacy_escrow_diagram: Option<TxDiagramView>,
    }

    #[derive(Debug)]
    pub struct FundsPage {
        pub total: i64,
        pub tickets: Vec<TicketFlow>,
        pub commitment: Option<ArkCommitment>,
    }

    #[derive(Debug, Default)]
    pub struct FundsPageView {
        pub total: i64,
        pub tickets: Vec<FundsTicketFlowView>,
        pub commitment: Option<ArkCommitment>,
    }

    #[derive(Debug)]
    pub struct FundsMatch {
        pub competition_id: String,
        pub ticket_id: Option<String>,
        pub entry_id: Option<String>,
    }
}

pub mod payments {
    use time::{Duration, OffsetDateTime};

    /// How far back throughput and completed-refund metrics look.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum PaymentsWindow {
        Day,
        #[default]
        Week,
        Month,
        All,
    }

    impl PaymentsWindow {
        pub const ALL: [Self; 4] = [Self::Day, Self::Week, Self::Month, Self::All];

        pub fn parse(text: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|window| window.as_str() == text)
        }

        pub fn as_str(self) -> &'static str {
            match self {
                Self::Day => "24h",
                Self::Week => "7d",
                Self::Month => "30d",
                Self::All => "all",
            }
        }

        pub fn label(self) -> &'static str {
            match self {
                Self::Day => "Last 24h",
                Self::Week => "Last 7d",
                Self::Month => "Last 30d",
                Self::All => "All time",
            }
        }

        pub fn cutoff(self, now: OffsetDateTime) -> Option<OffsetDateTime> {
            match self {
                Self::Day => Some(now - Duration::hours(24)),
                Self::Week => Some(now - Duration::days(7)),
                Self::Month => Some(now - Duration::days(30)),
                Self::All => None,
            }
        }
    }

    /// Distribution of durations in whole seconds.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct LatencySummary {
        pub count: usize,
        pub p50_secs: Option<i64>,
        pub p95_secs: Option<i64>,
        pub max_secs: Option<i64>,
    }

    impl LatencySummary {
        pub fn from_samples(mut samples: Vec<i64>) -> Self {
            samples.retain(|secs| *secs >= 0);
            if samples.is_empty() {
                return Self::default();
            }
            samples.sort_unstable();
            let len = samples.len();
            let pct = |p: usize| -> i64 {
                let idx = ((len - 1) * p) / 100;
                samples[idx]
            };
            Self {
                count: len,
                p50_secs: Some(pct(50)),
                p95_secs: Some(pct(95)),
                max_secs: samples.last().copied(),
            }
        }
    }

    /// Windowed money-in funnel from invoice reservation through entry submission.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct PaymentFunnel {
        pub reserved: u64,
        pub active_reserved: u64,
        pub expired_unpaid: u64,
        pub paid: u64,
        pub escrow_funded: u64,
        pub entry_used: u64,
        pub settled: u64,
        pub hold_released: u64,
        pub total_paid_sats: u64,
        pub reserved_to_paid: LatencySummary,
        pub paid_to_funded: LatencySummary,
    }

    impl PaymentFunnel {
        pub fn resolved_checkouts(&self) -> u64 {
            self.paid + self.expired_unpaid
        }

        pub fn expiry_rate_pct(&self) -> Option<f64> {
            let total = self.resolved_checkouts();
            (total > 0).then(|| (self.expired_unpaid as f64 / total as f64) * 100.0)
        }
    }

    /// Refund Kanban state: active WIP is always global; completed metrics follow the window.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct RefundPipeline {
        pub timelocked: u64,
        pub timelocked_sats: u64,
        pub earliest_opens_at: Option<OffsetDateTime>,
        pub ready_unstarted: u64,
        pub ready_unstarted_sats: u64,
        pub minted: u64,
        pub submitting: u64,
        pub submitted: u64,
        pub in_progress_sats: u64,
        pub ln_hold_waiting: u64,
        pub active_errors: u64,
        pub missing_registration: u64,
        pub reminted_active: u64,
        pub paid_in_window: u64,
        pub settled_in_window: u64,
        pub ln_released_in_window: u64,
        pub written_off_in_window: u64,
        pub written_off_total: u64,
        pub written_off_sats: u64,
        pub refunded_sats_in_window: u64,
        pub refund_fees_sats_in_window: u64,
        pub time_to_refund: LatencySummary,
    }

    impl RefundPipeline {
        pub fn completed_in_window(&self) -> u64 {
            self.paid_in_window + self.settled_in_window + self.ln_released_in_window
        }

        pub fn active_in_flight(&self) -> u64 {
            self.minted + self.submitting + self.submitted
        }

        pub fn fee_drag_pct(&self) -> Option<f64> {
            let gross = self.refunded_sats_in_window + self.refund_fees_sats_in_window;
            (gross > 0).then(|| (self.refund_fees_sats_in_window as f64 / gross as f64) * 100.0)
        }
    }

    /// Specific stop-the-line or watch-level payment/refund abnormality.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PaymentExceptionKind {
        PaidWithoutEntry,
        PaidWithoutEscrow,
        RefundError,
        RefundMissingRegistration,
        RefundOverdue,
        HeldInvoiceUnreleased,
        RefundWriteOff,
    }

    impl PaymentExceptionKind {
        pub fn label(self) -> &'static str {
            match self {
                Self::PaidWithoutEntry => "Paid without entry",
                Self::PaidWithoutEscrow => "Paid, escrow unfunded",
                Self::RefundError => "Refund error",
                Self::RefundMissingRegistration => "Refund missing registration",
                Self::RefundOverdue => "Refund overdue / stalled",
                Self::HeldInvoiceUnreleased => "Held LN invoice unreleased",
                Self::RefundWriteOff => "Refund written off",
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PaymentException {
        pub kind: PaymentExceptionKind,
        pub is_action: bool,
        pub ticket_id: String,
        pub competition_id: String,
        pub locations: String,
        pub sats: Option<u64>,
        pub age_secs: i64,
        pub stage: String,
        pub detail: String,
    }

    /// One bucket in the Pareto breakdown of refund errors.
    #[derive(Clone, Debug, PartialEq)]
    pub struct ErrorBucket {
        pub reason: String,
        pub count: u64,
        pub share_pct: f64,
    }

    /// One recent refund record for operator inspection.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RefundActivityRow {
        pub ticket_id: String,
        pub competition_id: String,
        pub locations: String,
        pub state: String,
        pub escrow_sats: Option<u64>,
        pub fee_sats: u64,
        pub recovery_remints: u64,
        pub error: Option<String>,
        pub duration_secs: i64,
        pub updated_at: OffsetDateTime,
    }

    /// Complete operator report for `/admin/payments`.
    #[derive(Clone, Debug)]
    pub struct PaymentsReport {
        pub window: PaymentsWindow,
        pub generated_at: OffsetDateTime,
        pub arkade_unavailable: bool,
        pub funnel: PaymentFunnel,
        pub refunds: RefundPipeline,
        pub exceptions: Vec<PaymentException>,
        pub error_pareto: Vec<ErrorBucket>,
        pub recent_refunds: Vec<RefundActivityRow>,
    }

    impl PaymentsReport {
        pub fn action_count(&self) -> usize {
            self.exceptions.iter().filter(|e| e.is_action).count()
        }

        pub fn watch_count(&self) -> usize {
            self.exceptions.iter().filter(|e| !e.is_action).count()
        }
    }

    /// Compact summary for the Factory Floor Andon banner on `/admin/operations`.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct PaymentsAndonSummary {
        pub action_exceptions: usize,
        pub watch_exceptions: usize,
        pub paid_24h: u64,
        pub expired_24h: u64,
        pub active_refunds: u64,
        pub refund_errors: u64,
        pub arkade_unavailable: bool,
    }
}

pub mod scorecard {
    use std::collections::BTreeMap;

    use time::{Duration, OffsetDateTime};
    use uuid::Uuid;

    use crate::competition::{
        IncompletePair, OperatorPayoutProgress, ReadingRevision, RefundProgress,
    };

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum ScorecardWindow {
        Week,
        #[default]
        Month,
        Quarter,
        All,
    }

    impl ScorecardWindow {
        pub const ALL: [Self; 4] = [Self::Week, Self::Month, Self::Quarter, Self::All];

        pub fn parse(text: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|w| w.as_str() == text)
        }

        pub fn as_str(self) -> &'static str {
            match self {
                Self::Week => "7d",
                Self::Month => "30d",
                Self::Quarter => "90d",
                Self::All => "all",
            }
        }

        pub fn label(self) -> &'static str {
            match self {
                Self::Week => "Last 7d",
                Self::Month => "Last 30d",
                Self::Quarter => "Last 90d",
                Self::All => "All time",
            }
        }

        pub fn cutoff(self, now: OffsetDateTime) -> Option<OffsetDateTime> {
            match self {
                Self::Week => Some(now - Duration::days(7)),
                Self::Month => Some(now - Duration::days(30)),
                Self::Quarter => Some(now - Duration::days(90)),
                Self::All => None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PayoutIssueKind {
        PayoutHold,
        OwedWinner,
        JobFailed,
        JobRetrying,
        SendRetrying,
        SendFailed,
    }

    impl PayoutIssueKind {
        pub fn label(self) -> &'static str {
            match self {
                Self::PayoutHold => "Payout hold (reconcile)",
                Self::OwedWinner => "Owed winner (window closed)",
                Self::JobFailed => "Payout job failed",
                Self::JobRetrying => "Payout job retrying",
                Self::SendRetrying => "LN send retrying",
                Self::SendFailed => "LN payout failed",
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PayoutIssue {
        pub kind: PayoutIssueKind,
        pub is_action: bool,
        pub competition_id: String,
        pub locations: String,
        pub entry_id: String,
        pub amount_sats: Option<u64>,
        pub attempts: u64,
        pub age_secs: i64,
        pub detail: String,
        pub target_href: String,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum OracleIssueKind {
        LateBlocked,
        LateUnsigned,
        ExpiredUnsigned,
        RevisedBeforeSigning,
    }

    impl OracleIssueKind {
        pub fn label(self) -> &'static str {
            match self {
                Self::LateBlocked => "Oracle blocked past signing",
                Self::LateUnsigned => "Unsigned past signing",
                Self::ExpiredUnsigned => "Expired unsigned",
                Self::RevisedBeforeSigning => "Readings revised before signing",
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct OracleIssue {
        pub kind: OracleIssueKind,
        pub is_action: bool,
        pub competition_id: String,
        pub locations: String,
        pub signing_date: OffsetDateTime,
        pub block_code: Option<String>,
        pub detail: String,
        pub incomplete_labels: Vec<String>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum OracleVerdict {
        Clean,
        Delayed,
        Revised,
        Blocked,
        ExpiredUnsigned,
        Pending,
        NotSynced,
    }

    impl OracleVerdict {
        pub fn label(self) -> &'static str {
            match self {
                Self::Clean => "Clean",
                Self::Delayed => "Delayed / retried",
                Self::Revised => "Revised pre-sign",
                Self::Blocked => "Blocked / late",
                Self::ExpiredUnsigned => "Expired unsigned",
                Self::Pending => "Pending",
                Self::NotSynced => "Snapshot pending",
            }
        }
    }

    #[derive(Clone, Debug)]
    pub struct CompetitionScoreRow {
        pub competition_id: Uuid,
        pub locations: String,
        pub created_at: OffsetDateTime,
        pub kind: &'static str,
        pub contract_label: &'static str,
        pub contract_is_ok: bool,
        pub contract_is_action: bool,
        pub paid_entries: usize,
        pub allowed_entries: usize,
        pub retained_errors: usize,
        pub oracle_verdict: OracleVerdict,
        pub oracle_note: String,
        pub signing_delay_secs: Option<i64>,
        pub block_count: u64,
        pub revisions: Vec<ReadingRevision>,
        pub incomplete_pairs: Vec<IncompletePair>,
        pub payout_progress: Option<OperatorPayoutProgress>,
        pub payout_issues_count: usize,
        pub refund_progress: Option<RefundProgress>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct StationReliabilityRow {
        pub station_id: String,
        pub city_name: Option<String>,
        pub competitions_run: u64,
        pub clean_attested: u64,
        pub delayed_or_blocked: u64,
        pub revised_readings: u64,
        pub expired_unsigned: u64,
        pub incomplete_by_metric: BTreeMap<String, u64>,
        pub issue_rate_pct: f64,
    }

    impl StationReliabilityRow {
        pub fn troubled_runs(&self) -> u64 {
            self.delayed_or_blocked + self.revised_readings + self.expired_unsigned
        }

        pub fn incomplete_total(&self) -> u64 {
            self.incomplete_by_metric.values().sum()
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct FailureBucket {
        pub reason: String,
        pub count: u64,
        pub share_pct: f64,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ScorecardTotals {
        pub finished_competitions: usize,
        pub clean_success_competitions: usize,
        pub failed_or_expired_competitions: usize,
        pub active_payout_holds: usize,
        pub unpaid_owed_winners: usize,
        pub unpaid_owed_sats: u64,
        pub failing_or_retrying_payouts: usize,
        pub late_oracle_competitions: usize,
        pub expired_unsigned_in_window: usize,
        pub revised_oracle_in_window: usize,
        pub previously_blocked_in_window: usize,
        pub snapshots_synced: usize,
        pub settled_total: usize,
    }

    #[derive(Clone, Debug)]
    pub struct ScorecardReport {
        pub window: ScorecardWindow,
        pub generated_at: OffsetDateTime,
        pub totals: ScorecardTotals,
        pub payout_issues: Vec<PayoutIssue>,
        pub payout_error_pareto: Vec<FailureBucket>,
        pub oracle_issues: Vec<OracleIssue>,
        pub competitions: Vec<CompetitionScoreRow>,
        pub stations: Vec<StationReliabilityRow>,
    }

    impl ScorecardReport {
        pub fn payout_action_count(&self) -> usize {
            self.payout_issues.iter().filter(|i| i.is_action).count()
        }

        pub fn oracle_action_count(&self) -> usize {
            self.oracle_issues.iter().filter(|i| i.is_action).count()
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ScorecardAndonSummary {
        pub payout_holds: usize,
        pub unpaid_owed_winners: usize,
        pub unpaid_owed_sats: u64,
        pub failing_payout_jobs: usize,
        pub late_oracle: usize,
        pub expired_unsigned_30d: usize,
        pub revised_oracle_30d: usize,
        pub troubled_stations: usize,
    }
}

pub mod stats {
    use time::{Duration, OffsetDateTime};
    use uuid::Uuid;

    use crate::{leaderboard::Metric, oracle::ScoringRules};

    /// Minimum scored competitions before a player enters the repeat-player skill ranking.
    pub const MIN_REPEAT_GAMES: usize = 3;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum StatsWindow {
        Week,
        #[default]
        Month,
        Quarter,
        All,
    }

    impl StatsWindow {
        pub const ALL: [Self; 4] = [Self::Week, Self::Month, Self::Quarter, Self::All];

        pub fn parse(text: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|w| w.as_str() == text)
        }

        pub fn as_str(self) -> &'static str {
            match self {
                Self::Week => "7d",
                Self::Month => "30d",
                Self::Quarter => "90d",
                Self::All => "all",
            }
        }

        pub fn label(self) -> &'static str {
            match self {
                Self::Week => "Last 7d",
                Self::Month => "Last 30d",
                Self::Quarter => "Last 90d",
                Self::All => "All time",
            }
        }

        pub fn cutoff(self, now: OffsetDateTime) -> Option<OffsetDateTime> {
            match self {
                Self::Week => Some(now - Duration::days(7)),
                Self::Month => Some(now - Duration::days(30)),
                Self::Quarter => Some(now - Duration::days(90)),
                Self::All => None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum RulesFilter {
        #[default]
        All,
        Showdown,
        Lines,
        Fixed,
    }

    impl RulesFilter {
        pub const ALL: [Self; 4] = [Self::All, Self::Showdown, Self::Lines, Self::Fixed];

        pub fn parse(text: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|r| r.as_str() == text)
        }

        pub fn as_str(self) -> &'static str {
            match self {
                Self::All => "all",
                Self::Showdown => "showdown",
                Self::Lines => "lines",
                Self::Fixed => "fixed",
            }
        }

        pub fn label(self) -> &'static str {
            match self {
                Self::All => "All rules",
                Self::Showdown => "Showdown",
                Self::Lines => "Lines",
                Self::Fixed => "Fixed",
            }
        }

        pub fn matches(self, rules: ScoringRules) -> bool {
            match self {
                Self::All => true,
                Self::Showdown => matches!(rules, ScoringRules::Showdown),
                Self::Lines => matches!(rules, ScoringRules::Lines),
                Self::Fixed => matches!(rules, ScoringRules::Fixed),
            }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct SideCounts {
        pub over: u64,
        pub par: u64,
        pub under: u64,
        pub over_evaluated: u64,
        pub par_evaluated: u64,
        pub under_evaluated: u64,
        pub over_hits: u64,
        pub par_hits: u64,
        pub under_hits: u64,
        pub actual_over: u64,
        pub actual_par: u64,
        pub actual_under: u64,
    }

    impl SideCounts {
        pub fn total(&self) -> u64 {
            self.over + self.par + self.under
        }

        pub fn evaluated_total(&self) -> u64 {
            self.over_evaluated + self.par_evaluated + self.under_evaluated
        }

        pub fn hits_total(&self) -> u64 {
            self.over_hits + self.par_hits + self.under_hits
        }

        pub fn actual_total(&self) -> u64 {
            self.actual_over + self.actual_par + self.actual_under
        }

        pub fn pct(part: u64, whole: u64) -> f64 {
            if whole == 0 {
                0.0
            } else {
                (part as f64 / whole as f64) * 100.0
            }
        }

        pub fn over_pct(&self) -> f64 {
            Self::pct(self.over, self.total())
        }

        pub fn par_pct(&self) -> f64 {
            Self::pct(self.par, self.total())
        }

        pub fn under_pct(&self) -> f64 {
            Self::pct(self.under, self.total())
        }

        pub fn max_side_pct(&self) -> f64 {
            self.over_pct().max(self.par_pct()).max(self.under_pct())
        }

        pub fn dominant_side(&self) -> Option<(&'static str, f64)> {
            if self.total() == 0 {
                return None;
            }
            let sides = [
                ("Over", self.over_pct()),
                ("Par (in range)", self.par_pct()),
                ("Under", self.under_pct()),
            ];
            sides
                .into_iter()
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        }

        pub fn hit_rate_pct(&self) -> Option<f64> {
            let eval = self.evaluated_total();
            (eval > 0).then(|| Self::pct(self.hits_total(), eval))
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct MetricBreakdown {
        pub metric: Metric,
        pub label: &'static str,
        pub counts: SideCounts,
        pub share_of_all_picks_pct: f64,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct TieFormatBucket {
        pub rules_label: &'static str,
        pub picks_per_entry: usize,
        pub pool_bucket: &'static str,
        pub competitions: u64,
        pub any_tie: u64,
        pub payout_deciding_ties: u64,
        pub first_place_ties: u64,
        pub all_zero_refunds: u64,
    }

    impl TieFormatBucket {
        pub fn payout_tie_rate_pct(&self) -> f64 {
            SideCounts::pct(self.payout_deciding_ties, self.competitions)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct TieExample {
        pub competition_id: Uuid,
        pub locations: String,
        pub created_at: OffsetDateTime,
        pub rules_label: &'static str,
        pub pool_size: usize,
        pub places_win: usize,
        pub cutoff_score: u64,
        pub tied_at_cutoff: usize,
        pub tied_out_count: usize,
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct TieAnalysis {
        pub scored_competitions: u64,
        pub unsynced_settled_competitions: u64,
        pub any_tie_competitions: u64,
        pub payout_deciding_tie_competitions: u64,
        pub first_place_tie_competitions: u64,
        pub all_zero_refund_competitions: u64,
        pub tied_out_entries: u64,
        pub by_format: Vec<TieFormatBucket>,
        pub recent_payout_ties: Vec<TieExample>,
    }

    impl TieAnalysis {
        pub fn payout_tie_rate_pct(&self) -> Option<f64> {
            (self.scored_competitions > 0).then(|| {
                SideCounts::pct(
                    self.payout_deciding_tie_competitions,
                    self.scored_competitions,
                )
            })
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct PlayerSkillRow {
        pub pubkey: String,
        pub display_name: String,
        pub entries_total: usize,
        pub scored_entries: usize,
        pub wins: usize,
        pub expected_wins: f64,
        pub avg_pool_percentile: f64,
        pub evaluated_picks: u64,
        pub correct_picks: u64,
        pub pick_accuracy_pct: Option<f64>,
        pub over_pct: f64,
        pub par_pct: f64,
        pub under_pct: f64,
        pub paid_sats: u64,
        pub won_sats: u64,
    }

    impl PlayerSkillRow {
        pub fn wins_above_expected(&self) -> f64 {
            self.wins as f64 - self.expected_wins
        }

        pub fn net_sats(&self) -> i64 {
            self.won_sats as i64 - self.paid_sats as i64
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum SkillVerdict {
        #[default]
        SmallSample,
        SkillEmerging,
        BalancedOrFlat,
    }

    impl SkillVerdict {
        pub fn label(self) -> &'static str {
            match self {
                Self::SmallSample => "Small sample",
                Self::SkillEmerging => "Skill separating",
                Self::BalancedOrFlat => "Flat / noisy",
            }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct SkillAnalysis {
        pub unique_players: usize,
        pub repeat_players: usize,
        pub field_accuracy_pct: Option<f64>,
        pub top_quartile_accuracy_pct: Option<f64>,
        pub bottom_quartile_accuracy_pct: Option<f64>,
        pub top_quartile_percentile: Option<f64>,
        pub bottom_quartile_percentile: Option<f64>,
        pub verdict: SkillVerdict,
        pub leaderboard: Vec<PlayerSkillRow>,
    }

    #[derive(Clone, Debug)]
    pub struct StatsReport {
        pub window: StatsWindow,
        pub rules: RulesFilter,
        pub generated_at: OffsetDateTime,
        pub total_entries: u64,
        pub total_picks: u64,
        pub overall_picks: SideCounts,
        pub showdown_picks: SideCounts,
        pub lines_picks: SideCounts,
        pub fixed_picks: SideCounts,
        pub by_metric: Vec<MetricBreakdown>,
        pub ties: TieAnalysis,
        pub skill: SkillAnalysis,
    }
}

pub mod ux {
    use std::collections::BTreeMap;

    use time::{Duration, OffsetDateTime};

    /// Fixed set of client-side `window.fdcMark(...)` milestones stored in `telemetry_rollups`.
    pub const KNOWN_MARKS: &[&str] = &[
        // Onboarding & session
        "login_start",
        "login_ok",
        "login_fail",
        "session_restored",
        "signup_start",
        "signup_validation_fail",
        "signup_step1_ok",
        "signup_ok",
        "signup_fail",
        // Competition entry & payment
        "picks_incomplete",
        "entry_auth_gate",
        "entry_start",
        "pay_shown",
        "pay_copy",
        "pay_closed_unpaid",
        "pay_reopen",
        "pay_expired",
        "pay_fail",
        "pay_ok",
        "entry_done",
        "entry_fail",
        // Payouts & account
        "payout_modal_open",
        "payout_submit",
        "payout_ok",
        "payout_fail",
        "ln_address_ok",
        "ln_address_fail",
        "recovery_kit_ok",
        "recovery_kit_fail",
        // Satchel
        "satchel_popup_blocked",
        "satchel_handoff",
        "satchel_fail",
    ];

    pub fn is_known_mark(name: &str) -> bool {
        KNOWN_MARKS.contains(&name)
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum UxWindow {
        Hour,
        SixHours,
        #[default]
        Day,
        Week,
        Month,
    }

    impl UxWindow {
        pub const ALL: [Self; 5] = [
            Self::Hour,
            Self::SixHours,
            Self::Day,
            Self::Week,
            Self::Month,
        ];

        pub fn parse(text: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|w| w.as_str() == text)
        }

        pub fn as_str(self) -> &'static str {
            match self {
                Self::Hour => "1h",
                Self::SixHours => "6h",
                Self::Day => "24h",
                Self::Week => "7d",
                Self::Month => "30d",
            }
        }

        pub fn label(self) -> &'static str {
            match self {
                Self::Hour => "Last 1h",
                Self::SixHours => "Last 6h",
                Self::Day => "Last 24h",
                Self::Week => "Last 7d",
                Self::Month => "Last 30d",
            }
        }

        pub fn cutoff_hour_ts(self, now: OffsetDateTime) -> i64 {
            let dur = match self {
                Self::Hour => Duration::hours(1),
                Self::SixHours => Duration::hours(6),
                Self::Day => Duration::hours(24),
                Self::Week => Duration::days(7),
                Self::Month => Duration::days(30),
            };
            floor_hour((now - dur).unix_timestamp())
        }
    }

    pub fn floor_hour(ts: i64) -> i64 {
        ts.div_euclid(3600) * 3600
    }

    pub fn normalize_path(raw: &str) -> String {
        let before_query = raw.split(['?', '#']).next().unwrap_or("/");
        let base = if let Some((_, rest)) = before_query.split_once("://") {
            rest.find('/').map_or("/", |idx| &rest[idx..])
        } else {
            before_query
        };
        if base.is_empty() || base == "/" {
            return "/".to_owned();
        }
        let mut parts = Vec::new();
        for seg in base.split('/').filter(|s| !s.is_empty()).take(6) {
            let is_uuid = uuid::Uuid::parse_str(seg).is_ok();
            let is_long_hex = seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit());
            let is_digits = !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit());
            if is_uuid || is_long_hex || is_digits {
                parts.push(":id");
            } else {
                parts.push(seg);
            }
        }
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct UxBucket {
        pub key: String,
        pub count: u64,
        pub share_pct: f64,
    }

    #[derive(Clone, Debug)]
    pub struct UxReport {
        pub window: UxWindow,
        pub generated_at: OffsetDateTime,
        pub telemetry_enabled: bool,
        pub page_views_total: u64,
        pub game_page_views: u64,
        pub top_pages: Vec<UxBucket>,
        pub marks: BTreeMap<String, u64>,
        pub js_errors_total: u64,
        pub js_error_pareto: Vec<UxBucket>,
        pub htmx_errors_total: u64,
        pub htmx_5xx_total: u64,
        pub htmx_error_pareto: Vec<UxBucket>,
        pub slow_htmx_total: u64,
        pub slow_htmx_pareto: Vec<UxBucket>,
        pub slow_pages_total: u64,
        pub slow_pages_pareto: Vec<UxBucket>,
    }

    impl UxReport {
        pub fn mark(&self, name: &str) -> u64 {
            self.marks.get(name).copied().unwrap_or(0)
        }

        pub fn auth_starts(&self) -> u64 {
            self.mark("login_start") + self.mark("signup_start")
        }

        pub fn auth_oks(&self) -> u64 {
            self.mark("login_ok") + self.mark("signup_ok")
        }

        pub fn auth_fails(&self) -> u64 {
            self.mark("login_fail") + self.mark("signup_fail") + self.mark("signup_validation_fail")
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct UxAndonSummary {
        pub telemetry_enabled: bool,
        pub page_views_24h: u64,
        pub js_errors_24h: u64,
        pub htmx_5xx_24h: u64,
        pub htmx_errors_24h: u64,
        pub pay_shown_24h: u64,
        pub entry_done_24h: u64,
    }
}

pub mod wallet {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, Deserialize)]
    pub struct NodeInfo {
        pub alias: Option<String>,
        pub identity_pubkey: Option<String>,
        pub version: Option<String>,
        pub synced_to_chain: Option<bool>,
        pub synced_to_graph: Option<bool>,
        pub block_height: Option<u32>,
        pub num_active_channels: Option<u32>,
        pub num_inactive_channels: Option<u32>,
        pub num_pending_channels: Option<u32>,
    }

    /// Parsed LND channel balances in satoshis (decoupled from LND's string-encoded `ChannelAmount`).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct ChannelBalances {
        pub local_sat: Option<u64>,
        pub remote_sat: Option<u64>,
        pub unsettled_local_sat: Option<u64>,
        pub pending_open_local_sat: Option<u64>,
    }

    /// On-chain wallet balance in satoshis (decoupled from `bitcoin::Amount`).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct OnchainBalance {
        pub confirmed_sat: u64,
        pub unconfirmed_sat: u64,
        pub locked_sat: u64,
    }

    /// How ark-swapd's boards last went, as `GET /v1/wallet` reports it.
    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct SwapWallet {
        #[serde(default)]
        pub ark_address: Option<String>,
        #[serde(default)]
        pub boarding_address: Option<String>,
        #[serde(default)]
        pub confirmed_sat: Option<u64>,
        #[serde(default)]
        pub pre_confirmed_sat: Option<u64>,
        #[serde(default)]
        pub payable_sat: Option<u64>,
        #[serde(default)]
        pub expiring_sat: Option<u64>,
        #[serde(default)]
        pub recoverable_sat: Option<u64>,
        #[serde(default)]
        pub boarding_sat: Option<u64>,
        #[serde(default)]
        pub earliest_expiry: Option<i64>,
        #[serde(default)]
        pub last_board_failure: Option<BoardFailure>,
        /// UNIX seconds.
        #[serde(default)]
        pub last_board_success_at: Option<i64>,
    }

    /// A board or renewal the Arkade server failed for ark-swapd.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct BoardFailure {
        /// UNIX seconds.
        pub at: i64,
        pub message: String,
    }

    /// The unspent outputs the chain holds at one script, mempool included.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct ScriptFunds {
        pub outputs: u64,
        pub sats: u64,
        /// How many of the outputs, and of the sats, are not in a block yet.
        pub unconfirmed_outputs: u64,
        pub unconfirmed_sats: u64,
    }

    impl ScriptFunds {
        /// The total of unspent outputs given as (value in sats, whether it is in a block).
        pub fn of(unspent: impl IntoIterator<Item = (u64, bool)>) -> Self {
            let mut funds = Self::default();
            for (sats, confirmed) in unspent {
                funds.outputs += 1;
                funds.sats = funds.sats.saturating_add(sats);
                if !confirmed {
                    funds.unconfirmed_outputs += 1;
                    funds.unconfirmed_sats = funds.unconfirmed_sats.saturating_add(sats);
                }
            }
            funds
        }
    }

    /// Bounded, read-only wallet observations for `/admin/wallet`.
    #[derive(Debug, Clone, Default)]
    pub struct WalletOverview {
        pub node: Option<NodeInfo>,
        pub channels: Option<ChannelBalances>,
        pub onchain: Option<OnchainBalance>,
        pub ark_configured: bool,
        pub ark: Option<SwapWallet>,
        /// The address of the coordinator's own key, where settled contracts' closing
        /// transactions pay.
        pub settled_address: Option<String>,
        /// The unspent outputs there at the last read, and when that was.
        pub settled: Option<(ScriptFunds, time::OffsetDateTime)>,
    }
}
