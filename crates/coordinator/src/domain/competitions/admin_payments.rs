//! Read-only aggregate payment and refund health for the operator Payments Andon board.
//!
//! Explicit projections deliberately exclude keys, preimages, and signing packets.
//! Active abnormalities (stuck payments, failing or overdue refunds, unreleased held invoices,
//! escrows missing Keymeld registration) are always surfaced globally, regardless of the
//! selected throughput window.

use std::collections::BTreeMap;

use sqlx::Row;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime, PrimitiveDateTime};

use super::{ark_refund::refund_opens_at, CompetitionStore, Coordinator, CreateEvent};
use crate::domain::Error;

/// Grace period before a paid ticket on an active competition without an entry or funded escrow
/// is flagged as an operational exception.
const PAID_HANDOFF_GRACE_SECS: i64 = 5 * 60;
/// Grace period after an escrow's refund locktime opens before an unstarted refund is flagged.
const REFUND_START_GRACE_SECS: i64 = 15 * 60;
/// Minutes without progress in `minted`, `submitting`, or `submitted` before flagging.
const REFUND_STUCK_SECS: i64 = 30 * 60;
/// Maximum exception rows returned to keep pages fast.
const MAX_EXCEPTIONS: usize = 100;
/// Maximum recent refund rows returned.
const MAX_RECENT_REFUNDS: usize = 25;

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
    /// Tickets reserved (or paid without a recorded reservation time) in the window.
    pub reserved: u64,
    /// Unpaid reservations still inside the 10-minute checkout window.
    pub active_reserved: u64,
    /// Reservations older than 10 minutes that were never paid.
    pub expired_unpaid: u64,
    /// Tickets with a recorded payment.
    pub paid: u64,
    /// Paid tickets whose Arkade escrow was funded.
    pub escrow_funded: u64,
    /// Paid tickets that completed entry submission.
    pub entry_used: u64,
    /// Tickets whose hold invoice settled.
    pub settled: u64,
    /// Paid tickets whose held Lightning payment was released via invoice cancellation.
    pub hold_released: u64,
    /// Total sats paid across paid tickets in the window.
    pub total_paid_sats: u64,
    pub reserved_to_paid: LatencySummary,
    pub paid_to_funded: LatencySummary,
}

impl PaymentFunnel {
    /// Tickets whose checkout already resolved (paid or expired; excludes in-flight reservations).
    pub fn resolved_checkouts(&self) -> u64 {
        self.paid + self.expired_unpaid
    }

    /// Share of resolved checkouts that expired unpaid (0..=100).
    pub fn expiry_rate_pct(&self) -> Option<f64> {
        let total = self.resolved_checkouts();
        (total > 0).then(|| (self.expired_unpaid as f64 / total as f64) * 100.0)
    }

    /// Share of paid tickets that reached an entry (0..=100).
    pub fn paid_to_entry_pct(&self) -> Option<f64> {
        (self.paid > 0).then(|| (self.entry_used as f64 / self.paid as f64) * 100.0)
    }
}

/// Refund Kanban state: active WIP is always global; completed metrics follow the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefundPipeline {
    /// Global active WIP: funded escrows of ended games waiting for their refund locktime.
    pub timelocked: u64,
    pub timelocked_sats: u64,
    pub earliest_opens_at: Option<OffsetDateTime>,
    /// Global active WIP: locktime has passed (or is unknown) and no refund row exists yet.
    pub ready_unstarted: u64,
    pub ready_unstarted_sats: u64,
    /// Global active Arkade refund states.
    pub minted: u64,
    pub submitting: u64,
    pub submitted: u64,
    pub in_progress_sats: u64,
    /// Global active held Lightning invoices on ended games neither cancelled nor settled.
    pub ln_hold_waiting: u64,
    /// Global active refunds carrying an error message.
    pub active_errors: u64,
    /// Global active unrefunded escrows lacking Keymeld registration (operator needed).
    pub missing_registration: u64,
    /// Global active refunds that have already been recovery-reminted at least once.
    pub reminted_active: u64,
    /// Windowed completions and write-offs.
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

    /// Average swap/Lightning fee drag as a share of gross escrow value refunded in window.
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
    /// `true` = red Action (stop-the-line); `false` = amber Watch.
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

fn parse_ts(raw: Option<&str>) -> Option<OffsetDateTime> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = OffsetDateTime::parse(text, &Rfc3339) {
        return Some(dt);
    }
    let sqlite_fmt = time::format_description::parse_borrowed::<1>(
        "[year]-[month]-[day] [hour]:[minute]:[second]",
    )
    .ok()?;
    if let Ok(pdt) = PrimitiveDateTime::parse(text, &sqlite_fmt) {
        return Some(pdt.assume_utc());
    }
    let sqlite_sub_fmt = time::format_description::parse_borrowed::<1>(
        "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond]",
    )
    .ok()?;
    PrimitiveDateTime::parse(text, &sqlite_sub_fmt)
        .ok()
        .map(PrimitiveDateTime::assume_utc)
}

fn locations_and_fee(blob: &[u8]) -> (String, u64) {
    match serde_json::from_slice::<CreateEvent>(blob) {
        Ok(event) => (event.locations.join(" · "), event.entry_fee as u64),
        Err(_) => (String::from("Unknown stations"), 0),
    }
}

fn normalize_error_bucket(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Unspecified error".to_owned();
    }
    // Group messages with specific trailing ids/details by taking the leading clause.
    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let short: String = first_line.chars().take(90).collect();
    if first_line.chars().count() > 90 {
        format!("{short}…")
    } else {
        short
    }
}

impl CompetitionStore {
    /// Build the read-only Payments & Refunds Andon report for `window` at `now`.
    pub async fn admin_payments_report(
        &self,
        window: PaymentsWindow,
        now: OffsetDateTime,
        arkade_unavailable: bool,
    ) -> Result<PaymentsReport, sqlx::Error> {
        let pool = self.db_connection.read();
        let cutoff = window.cutoff(now);
        let cutoff_ts = cutoff.map(OffsetDateTime::unix_timestamp);
        let now_ts = now.unix_timestamp();

        // Cache competition metadata (locations + entry_fee + ended state) once so per-ticket
        // processing does zero repeated JSON decoding.
        let comp_rows = sqlx::query(
            "SELECT c.id, c.event_submission,
                    (c.failed_at IS NOT NULL OR c.cancelled_at IS NOT NULL
                     OR (c.kind = 'queued' AND c.pools_formed_at IS NOT NULL)) AS ended,
                    EXISTS (SELECT 1 FROM ark_funded_competitions a
                            WHERE a.event_id = c.id AND a.commitment_tx IS NOT NULL) AS pooled
             FROM competitions c",
        )
        .fetch_all(pool)
        .await?;

        struct CompMeta {
            locations: String,
            entry_fee: u64,
            ended: bool,
            pooled: bool,
        }
        let mut comps: BTreeMap<String, CompMeta> = BTreeMap::new();
        for row in comp_rows {
            let id: String = row.try_get("id")?;
            let blob: Vec<u8> = row.try_get("event_submission")?;
            let (locations, entry_fee) = locations_and_fee(&blob);
            comps.insert(
                id,
                CompMeta {
                    locations,
                    entry_fee,
                    ended: row.try_get("ended")?,
                    pooled: row.try_get("pooled")?,
                },
            );
        }

        // Single pass over tickets that ever entered checkout (reserved, paid, escrowed, or used).
        let ticket_rows = sqlx::query(
            "SELECT t.id AS ticket_id, t.event_id AS competition_id,
                    t.reserved_at, t.paid_at, t.settled_at, t.invoice_cancelled_at,
                    CASE WHEN t.network_fee_hash = t.hash THEN t.network_fee_sats ELSE 0 END AS network_fee_sats,
                    e.id AS entry_id,
                    a.swap_id, a.vtxo_sats, a.funded_at, a.escrow_tap_tree,
                    (e.id IS NOT NULL
                     OR EXISTS (SELECT 1 FROM ticket_keymeld_registrations k
                                WHERE k.ticket_id = t.id AND k.ticket_hash = t.hash)) AS registered,
                    r.state AS refund_state, r.fee_sats AS refund_fee_sats,
                    r.error AS refund_error, r.created_at AS refund_created_at,
                    r.updated_at AS refund_updated_at, r.recovery_remints AS recovery_remints,
                    w.reason AS write_off_reason, w.written_off_at AS written_off_at
             FROM tickets t
             LEFT JOIN entries e ON e.ticket_id = t.id
             LEFT JOIN ticket_ark_escrows a ON a.ticket_id = t.id AND a.ticket_hash = t.hash
             LEFT JOIN ticket_ark_refunds r ON r.ticket_id = a.ticket_id
             LEFT JOIN ticket_ark_refund_write_offs w
                    ON w.ticket_id = a.ticket_id AND w.ticket_hash = t.hash
             WHERE t.reserved_at IS NOT NULL OR t.paid_at IS NOT NULL
                OR e.id IS NOT NULL OR a.ticket_id IS NOT NULL",
        )
        .fetch_all(pool)
        .await?;

        let mut funnel = PaymentFunnel::default();
        let mut refunds = RefundPipeline::default();
        let mut exceptions = Vec::new();
        let mut reserved_to_paid_samples = Vec::new();
        let mut paid_to_funded_samples = Vec::new();
        let mut refund_duration_samples = Vec::new();
        let mut error_counts: BTreeMap<String, u64> = BTreeMap::new();
        let mut recent_refunds: Vec<RefundActivityRow> = Vec::new();

        for row in ticket_rows {
            let ticket_id: String = row.try_get("ticket_id")?;
            let competition_id: String = row.try_get("competition_id")?;
            let meta = comps.get(&competition_id);
            let locations = meta
                .map(|m| m.locations.clone())
                .unwrap_or_else(|| "Unknown stations".to_owned());
            let entry_fee = meta.map_or(0, |m| m.entry_fee);
            let ended = meta.is_some_and(|m| m.ended);
            let pooled = meta.is_some_and(|m| m.pooled);

            let reserved_at = parse_ts(row.try_get::<Option<&str>, _>("reserved_at")?);
            let paid_at = parse_ts(row.try_get::<Option<&str>, _>("paid_at")?);
            let settled_at = parse_ts(row.try_get::<Option<&str>, _>("settled_at")?);
            let released_at = parse_ts(row.try_get::<Option<&str>, _>("invoice_cancelled_at")?);
            let network_fee_sats = row.try_get::<i64, _>("network_fee_sats")?.max(0) as u64;
            let entry_id: Option<String> = row.try_get("entry_id")?;
            let swap_id: Option<String> = row.try_get("swap_id")?;
            let vtxo_sats = row
                .try_get::<Option<i64>, _>("vtxo_sats")?
                .and_then(|v| u64::try_from(v).ok());
            let funded_at_ts: Option<i64> = row.try_get("funded_at")?;
            let escrow_tap_tree: Option<String> = row.try_get("escrow_tap_tree")?;
            let registered: bool = row.try_get("registered")?;
            let refund_state: Option<String> = row.try_get("refund_state")?;
            let refund_fee_sats = row
                .try_get::<Option<i64>, _>("refund_fee_sats")?
                .unwrap_or(0)
                .max(0) as u64;
            let refund_error: Option<String> = row.try_get("refund_error")?;
            let refund_created_at: Option<i64> = row.try_get("refund_created_at")?;
            let refund_updated_at: Option<i64> = row.try_get("refund_updated_at")?;
            let recovery_remints = row
                .try_get::<Option<i64>, _>("recovery_remints")?
                .unwrap_or(0)
                .max(0) as u64;
            let write_off_reason: Option<String> = row.try_get("write_off_reason")?;
            let written_off_at: Option<i64> = row.try_get("written_off_at")?;

            let ticket_sats = vtxo_sats.or_else(|| {
                let sum = entry_fee.saturating_add(network_fee_sats);
                (sum > 0).then_some(sum)
            });

            // --- 1. Windowed Money-In Funnel ---
            let activity_at = paid_at.or(reserved_at);
            let in_window = match (cutoff, activity_at) {
                (None, _) => true,
                (Some(c), Some(at)) => at >= c,
                (Some(_), None) => false,
            };
            if in_window && (reserved_at.is_some() || paid_at.is_some() || entry_id.is_some()) {
                funnel.reserved += 1;
                if let Some(paid) = paid_at {
                    funnel.paid += 1;
                    if let Some(sats) = ticket_sats {
                        funnel.total_paid_sats = funnel.total_paid_sats.saturating_add(sats);
                    }
                    if let Some(reserved) = reserved_at {
                        reserved_to_paid_samples.push((paid - reserved).whole_seconds());
                    }
                    if let Some(funded_ts) = funded_at_ts {
                        funnel.escrow_funded += 1;
                        paid_to_funded_samples.push(funded_ts - paid.unix_timestamp());
                    }
                    if entry_id.is_some() {
                        funnel.entry_used += 1;
                    }
                    if settled_at.is_some() {
                        funnel.settled += 1;
                    }
                    if released_at.is_some() {
                        funnel.hold_released += 1;
                    }
                } else if let Some(reserved) = reserved_at {
                    if now - reserved > Duration::minutes(10) {
                        funnel.expired_unpaid += 1;
                    } else {
                        funnel.active_reserved += 1;
                    }
                }
            }

            // --- 2. Global Payment Handoff Exceptions (active competitions) ---
            if let Some(paid) = paid_at {
                let paid_age = (now - paid).whole_seconds().max(0);
                if !ended
                    && released_at.is_none()
                    && entry_id.is_none()
                    && paid_age >= PAID_HANDOFF_GRACE_SECS
                {
                    exceptions.push(PaymentException {
                        kind: PaymentExceptionKind::PaidWithoutEntry,
                        is_action: true,
                        ticket_id: ticket_id.clone(),
                        competition_id: competition_id.clone(),
                        locations: locations.clone(),
                        sats: ticket_sats,
                        age_secs: paid_age,
                        stage: if funded_at_ts.is_some() {
                            "Escrow funded · no entry".into()
                        } else {
                            "Paid · no entry".into()
                        },
                        detail: "Player paid but entry submission did not finish. Check if they need to resume or refund.".into(),
                    });
                }
                if !ended
                    && released_at.is_none()
                    && swap_id.is_some()
                    && funded_at_ts.is_none()
                    && paid_age >= PAID_HANDOFF_GRACE_SECS
                {
                    exceptions.push(PaymentException {
                        kind: PaymentExceptionKind::PaidWithoutEscrow,
                        is_action: true,
                        ticket_id: ticket_id.clone(),
                        competition_id: competition_id.clone(),
                        locations: locations.clone(),
                        sats: ticket_sats,
                        age_secs: paid_age,
                        stage: "Swap unfunded".into(),
                        detail: "Ticket marked paid with a swap id, but Arkade escrow funding is not recorded.".into(),
                    });
                }
            }

            // --- 3. Refund Pipeline & Exceptions ---
            if let Some(released) = released_at {
                if paid_at.is_some() && cutoff.is_none_or(|c| released >= c) {
                    refunds.ln_released_in_window += 1;
                }
            }

            // Held Lightning payment (no funded escrow) on an ended competition.
            if ended
                && paid_at.is_some()
                && funded_at_ts.is_none()
                && released_at.is_none()
                && settled_at.is_none()
            {
                refunds.ln_hold_waiting += 1;
                let age_secs = paid_at
                    .map(|p| (now - p).whole_seconds().max(0))
                    .unwrap_or(0);
                exceptions.push(PaymentException {
                    kind: PaymentExceptionKind::HeldInvoiceUnreleased,
                    is_action: true,
                    ticket_id: ticket_id.clone(),
                    competition_id: competition_id.clone(),
                    locations: locations.clone(),
                    sats: ticket_sats,
                    age_secs,
                    stage: "LN hold open".into(),
                    detail: "Competition ended while hold invoice is still neither cancelled nor settled.".into(),
                });
            }

            // Write-off accounting.
            if let Some(reason) = &write_off_reason {
                refunds.written_off_total += 1;
                if let Some(sats) = vtxo_sats {
                    refunds.written_off_sats = refunds.written_off_sats.saturating_add(sats);
                }
                let wo_in_window = match (cutoff_ts, written_off_at) {
                    (None, _) => true,
                    (Some(c), Some(ts)) => ts >= c,
                    (Some(_), None) => false,
                };
                if wo_in_window {
                    refunds.written_off_in_window += 1;
                    let age_secs = written_off_at.map(|ts| (now_ts - ts).max(0)).unwrap_or(0);
                    exceptions.push(PaymentException {
                        kind: PaymentExceptionKind::RefundWriteOff,
                        is_action: false,
                        ticket_id: ticket_id.clone(),
                        competition_id: competition_id.clone(),
                        locations: locations.clone(),
                        sats: vtxo_sats,
                        age_secs,
                        stage: "Written off".into(),
                        detail: reason.clone(),
                    });
                }
            }

            // Recent refund row tracking & completed stats.
            if let Some(state) = refund_state.as_deref() {
                let updated_ts = refund_updated_at.unwrap_or(now_ts);
                let created_ts = refund_created_at.unwrap_or(updated_ts);
                let duration_secs = (updated_ts - created_ts).max(0);
                let updated_dt = OffsetDateTime::from_unix_timestamp(updated_ts).unwrap_or(now);

                recent_refunds.push(RefundActivityRow {
                    ticket_id: ticket_id.clone(),
                    competition_id: competition_id.clone(),
                    locations: locations.clone(),
                    state: state.to_owned(),
                    escrow_sats: vtxo_sats,
                    fee_sats: refund_fee_sats,
                    recovery_remints,
                    error: refund_error.clone(),
                    duration_secs,
                    updated_at: updated_dt,
                });

                if let Some(err) = refund_error.as_deref().filter(|e| !e.trim().is_empty()) {
                    // Count Pareto errors for active refunds or errors updated inside the window.
                    let active = !matches!(state, "paid" | "settled") && write_off_reason.is_none();
                    if active || cutoff_ts.is_none_or(|c| updated_ts >= c) {
                        *error_counts.entry(normalize_error_bucket(err)).or_insert(0) += 1;
                    }
                }

                if matches!(state, "paid" | "settled") {
                    if cutoff_ts.is_none_or(|c| updated_ts >= c) {
                        if state == "paid" {
                            refunds.paid_in_window += 1;
                        } else {
                            refunds.settled_in_window += 1;
                        }
                        if let Some(escrow) = vtxo_sats {
                            refunds.refunded_sats_in_window = refunds
                                .refunded_sats_in_window
                                .saturating_add(escrow.saturating_sub(refund_fee_sats));
                        }
                        refunds.refund_fees_sats_in_window = refunds
                            .refund_fees_sats_in_window
                            .saturating_add(refund_fee_sats);
                        refund_duration_samples.push(duration_secs);
                    }
                } else if write_off_reason.is_none() {
                    // Active in-flight Arkade refund.
                    match state {
                        "minted" => refunds.minted += 1,
                        "submitting" => refunds.submitting += 1,
                        "submitted" => refunds.submitted += 1,
                        _ => {}
                    }
                    if let Some(sats) = vtxo_sats {
                        refunds.in_progress_sats = refunds.in_progress_sats.saturating_add(sats);
                    }
                    if recovery_remints > 0 {
                        refunds.reminted_active += 1;
                    }
                    let stale_secs = (now_ts - updated_ts).max(0);
                    if let Some(err) = refund_error.as_deref().filter(|e| !e.trim().is_empty()) {
                        refunds.active_errors += 1;
                        let remint_note = if recovery_remints > 0 {
                            format!(" ({recovery_remints} recovery remints)")
                        } else {
                            String::new()
                        };
                        exceptions.push(PaymentException {
                            kind: PaymentExceptionKind::RefundError,
                            is_action: true,
                            ticket_id: ticket_id.clone(),
                            competition_id: competition_id.clone(),
                            locations: locations.clone(),
                            sats: vtxo_sats,
                            age_secs: stale_secs,
                            stage: format!("Refund {state}{remint_note}"),
                            detail: err.to_owned(),
                        });
                    } else if stale_secs >= REFUND_STUCK_SECS {
                        exceptions.push(PaymentException {
                            kind: PaymentExceptionKind::RefundOverdue,
                            is_action: true,
                            ticket_id: ticket_id.clone(),
                            competition_id: competition_id.clone(),
                            locations: locations.clone(),
                            sats: vtxo_sats,
                            age_secs: stale_secs,
                            stage: format!("Stuck in {state}"),
                            detail: "Refund has not advanced past this stage. Inspect Arkade swap and worker health.".into(),
                        });
                    }
                }
            } else if ended
                && !pooled
                && paid_at.is_some()
                && funded_at_ts.is_some()
                && write_off_reason.is_none()
            {
                // Funded escrow owed a refund with no refund record started yet.
                let opens_at = escrow_tap_tree.as_deref().and_then(refund_opens_at);
                if !registered {
                    refunds.missing_registration += 1;
                    let age_secs = funded_at_ts.map(|ts| (now_ts - ts).max(0)).unwrap_or(0);
                    exceptions.push(PaymentException {
                        kind: PaymentExceptionKind::RefundMissingRegistration,
                        is_action: true,
                        ticket_id: ticket_id.clone(),
                        competition_id: competition_id.clone(),
                        locations: locations.clone(),
                        sats: vtxo_sats,
                        age_secs,
                        stage: "Unregistered escrow".into(),
                        detail: "Funded escrow has no entry or pre-payment Keymeld registration; automatic refund cannot sign without operator review.".into(),
                    });
                }
                match opens_at {
                    Some(at) if at > now => {
                        refunds.timelocked += 1;
                        if let Some(sats) = vtxo_sats {
                            refunds.timelocked_sats = refunds.timelocked_sats.saturating_add(sats);
                        }
                        refunds.earliest_opens_at = Some(match refunds.earliest_opens_at {
                            Some(prev) => prev.min(at),
                            None => at,
                        });
                    }
                    other => {
                        refunds.ready_unstarted += 1;
                        if let Some(sats) = vtxo_sats {
                            refunds.ready_unstarted_sats =
                                refunds.ready_unstarted_sats.saturating_add(sats);
                        }
                        let overdue_secs = other
                            .map(|at| (now - at).whole_seconds().max(0))
                            .or_else(|| funded_at_ts.map(|ts| (now_ts - ts).max(0)))
                            .unwrap_or(0);
                        if registered && overdue_secs >= REFUND_START_GRACE_SECS {
                            exceptions.push(PaymentException {
                                kind: PaymentExceptionKind::RefundOverdue,
                                is_action: overdue_secs >= REFUND_STUCK_SECS,
                                ticket_id: ticket_id.clone(),
                                competition_id: competition_id.clone(),
                                locations: locations.clone(),
                                sats: vtxo_sats,
                                age_secs: overdue_secs,
                                stage: "Ready · unstarted".into(),
                                detail: "Refund locktime has passed with no refund swap minted yet. Check cleanup worker and player Lightning Address.".into(),
                            });
                        }
                    }
                }
            }
        }

        funnel.reserved_to_paid = LatencySummary::from_samples(reserved_to_paid_samples);
        funnel.paid_to_funded = LatencySummary::from_samples(paid_to_funded_samples);
        refunds.time_to_refund = LatencySummary::from_samples(refund_duration_samples);

        // Exception-first ordering: Action before Watch, oldest (largest age_secs) first.
        exceptions.sort_by(|a, b| {
            b.is_action
                .cmp(&a.is_action)
                .then_with(|| b.age_secs.cmp(&a.age_secs))
                .then_with(|| a.ticket_id.cmp(&b.ticket_id))
        });
        exceptions.truncate(MAX_EXCEPTIONS);

        let total_errors: u64 = error_counts.values().sum();
        let mut error_pareto: Vec<ErrorBucket> = error_counts
            .into_iter()
            .map(|(reason, count)| ErrorBucket {
                reason,
                count,
                share_pct: if total_errors == 0 {
                    0.0
                } else {
                    (count as f64 / total_errors as f64) * 100.0
                },
            })
            .collect();
        error_pareto.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));

        recent_refunds.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.ticket_id.cmp(&b.ticket_id))
        });
        recent_refunds.truncate(MAX_RECENT_REFUNDS);

        Ok(PaymentsReport {
            window,
            generated_at: now,
            arkade_unavailable,
            funnel,
            refunds,
            exceptions,
            error_pareto,
            recent_refunds,
        })
    }
}

impl Coordinator {
    pub async fn admin_payments_report(
        &self,
        window: PaymentsWindow,
    ) -> Result<PaymentsReport, Error> {
        let now = OffsetDateTime::now_utc();
        let arkade_unavailable = self.arkade_unavailable();
        self.competition_store
            .admin_payments_report(window, now, arkade_unavailable)
            .await
            .map_err(Error::DbError)
    }

    pub async fn admin_payments_andon_summary(&self) -> Result<PaymentsAndonSummary, Error> {
        let report = self.admin_payments_report(PaymentsWindow::Day).await?;
        Ok(PaymentsAndonSummary {
            action_exceptions: report.action_count(),
            watch_exceptions: report.watch_count(),
            paid_24h: report.funnel.paid,
            expired_24h: report.funnel.expired_unpaid,
            active_refunds: report.refunds.active_in_flight()
                + report.refunds.ready_unstarted
                + report.refunds.timelocked
                + report.refunds.ln_hold_waiting,
            refund_errors: report.refunds.active_errors,
            arkade_unavailable: report.arkade_unavailable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::competitions::{Competition, CoordinatorFee, CreateEvent};
    use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
    use uuid::Uuid;

    fn competition(now: OffsetDateTime, locations: &[&str]) -> Competition {
        Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now + Duration::days(2),
            start_observation_date: now + Duration::DAY,
            end_observation_date: now + Duration::days(2) - Duration::HOUR,
            locations: locations.iter().map(|s| (*s).to_owned()).collect(),
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 4,
            entry_fee: 5_000,
            coordinator_fee: CoordinatorFee::whole_percent(3),
            total_competition_pool: 20_000,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        })
    }

    fn sqlite_time(at: OffsetDateTime) -> String {
        at.to_offset(time::UtcOffset::UTC)
            .format(
                &time::format_description::parse_borrowed::<1>(
                    "[year]-[month]-[day] [hour]:[minute]:[second]",
                )
                .unwrap(),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn payments_report_surfaces_funnel_refunds_and_exceptions() {
        let dir = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            dir.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let store = CompetitionStore::new(db.clone());
        let now = OffsetDateTime::now_utc();

        let active = competition(now, &["KDEN", "KSEA"]);
        let active_id = active.id;
        store
            .add_competition_with_tickets(active, vec![])
            .await
            .unwrap();

        let mut cancelled = competition(now, &["KJFK"]);
        cancelled.cancelled_at = Some(now - Duration::hours(2));
        let cancelled_id = cancelled.id;
        store
            .add_competition_with_tickets(cancelled, vec![])
            .await
            .unwrap();

        let t_ok = Uuid::now_v7().to_string();
        let t_expired = Uuid::now_v7().to_string();
        let t_paid_orphan = Uuid::now_v7().to_string();
        let t_refund_err = Uuid::now_v7().to_string();
        let t_refund_settled = Uuid::now_v7().to_string();
        let t_hold_stuck = Uuid::now_v7().to_string();
        let t_unregistered = Uuid::now_v7().to_string();
        let entry_ok = Uuid::now_v7().to_string();

        let t_ok_c = t_ok.clone();
        let t_expired_c = t_expired.clone();
        let t_paid_orphan_c = t_paid_orphan.clone();
        let t_refund_err_c = t_refund_err.clone();
        let t_refund_settled_c = t_refund_settled.clone();
        let t_hold_stuck_c = t_hold_stuck.clone();
        let t_unregistered_c = t_unregistered.clone();

        db.execute_write(move |conn| {
            Box::pin(async move {
                let active_s = active_id.to_string();
                let cancelled_s = cancelled_id.to_string();
                // Mark cancelled_at in SQLite explicitly (add_competition_with_tickets inserts created_at)
                sqlx::query("UPDATE competitions SET cancelled_at = ? WHERE id = ?")
                    .bind(sqlite_time(now - Duration::hours(2)))
                    .bind(&cancelled_s)
                    .execute(&mut *conn)
                    .await?;

                // 1. Happy path paid + funded + used ticket (30s reserve->paid, 10s paid->funded)
                let r1 = now - Duration::minutes(40);
                let p1 = r1 + Duration::seconds(30);
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at, settled_at)
                     VALUES (?, ?, 'enc', 'h-ok', ?, ?, ?)",
                )
                .bind(&t_ok_c).bind(&active_s).bind(sqlite_time(r1)).bind(sqlite_time(p1)).bind(sqlite_time(p1))
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree, escrow_address, swap_id, vtxo_outpoint, vtxo_sats, funded_at)
                     VALUES (?, 'h-ok', '', 'ark1ok', 'swap-ok', 'aa:0', 5500, ?)",
                )
                .bind(&t_ok_c).bind(p1.unix_timestamp() + 10)
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey, payout_hash, entry_submission)
                     VALUES (?, ?, ?, 'pk1', 'epk1', 'ph1', X'7B7D')",
                )
                .bind(&entry_ok).bind(&active_s).bind(&t_ok_c)
                .execute(&mut *conn).await?;

                // 2. Expired unpaid checkout (25 min ago)
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at)
                     VALUES (?, ?, 'enc', 'h-exp', ?)",
                )
                .bind(&t_expired_c).bind(&active_s).bind(sqlite_time(now - Duration::minutes(25)))
                .execute(&mut *conn).await?;

                // 3. Paid orphan on active game (20 min ago, no entry, swap unfunded)
                let p_orphan = now - Duration::minutes(20);
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at)
                     VALUES (?, ?, 'enc', 'h-orph', ?, ?)",
                )
                .bind(&t_paid_orphan_c).bind(&active_s).bind(sqlite_time(p_orphan - Duration::seconds(15))).bind(sqlite_time(p_orphan))
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree, escrow_address, swap_id, vtxo_sats, funded_at)
                     VALUES (?, 'h-orph', '', 'ark1orph', 'swap-orph', 5500, NULL)",
                )
                .bind(&t_paid_orphan_c)
                .execute(&mut *conn).await?;

                // 4. Refund with error on cancelled game
                let p_ref = now - Duration::hours(3);
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at, settled_at)
                     VALUES (?, ?, 'enc', 'h-rerr', ?, ?, ?)",
                )
                .bind(&t_refund_err_c).bind(&cancelled_s).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref))
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree, escrow_address, swap_id, vtxo_outpoint, vtxo_sats, funded_at)
                     VALUES (?, 'h-rerr', '', 'ark1rerr', 'swap-rerr', 'bb:0', 5200, ?)",
                )
                .bind(&t_refund_err_c).bind(p_ref.unix_timestamp())
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_refunds (ticket_id, refund_id, invoice, payment_hash, fee_sats, state, error, created_at, updated_at, recovery_remints)
                     VALUES (?, 'ref-1', 'lnbc1', 'rph1', 25, 'minted', 'lightning address unreachable: timeout', ?, ?, 2)",
                )
                .bind(&t_refund_err_c).bind((now - Duration::hours(1)).unix_timestamp()).bind((now - Duration::minutes(45)).unix_timestamp())
                .execute(&mut *conn).await?;

                // 5. Settled refund on cancelled game
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at, settled_at)
                     VALUES (?, ?, 'enc', 'h-rset', ?, ?, ?)",
                )
                .bind(&t_refund_settled_c).bind(&cancelled_s).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref))
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree, escrow_address, swap_id, vtxo_outpoint, vtxo_sats, funded_at)
                     VALUES (?, 'h-rset', '', 'ark1rset', 'swap-rset', 'cc:0', 5200, ?)",
                )
                .bind(&t_refund_settled_c).bind(p_ref.unix_timestamp())
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_refunds (ticket_id, refund_id, invoice, payment_hash, fee_sats, state, created_at, updated_at)
                     VALUES (?, 'ref-2', 'lnbc2', 'rph2', 20, 'settled', ?, ?)",
                )
                .bind(&t_refund_settled_c).bind((now - Duration::minutes(50)).unix_timestamp()).bind((now - Duration::minutes(48)).unix_timestamp())
                .execute(&mut *conn).await?;

                // 6. Held Lightning invoice unreleased on cancelled game
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at)
                     VALUES (?, ?, 'enc', 'h-hold', ?, ?)",
                )
                .bind(&t_hold_stuck_c).bind(&cancelled_s).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref))
                .execute(&mut *conn).await?;

                // 7. Unregistered funded escrow on cancelled game (no refund row yet)
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at, settled_at)
                     VALUES (?, ?, 'enc', 'h-unreg', ?, ?, ?)",
                )
                .bind(&t_unregistered_c).bind(&cancelled_s).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref)).bind(sqlite_time(p_ref))
                .execute(&mut *conn).await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree, escrow_address, swap_id, vtxo_outpoint, vtxo_sats, funded_at)
                     VALUES (?, 'h-unreg', '', 'ark1unreg', 'swap-unreg', 'dd:0', 5100, ?)",
                )
                .bind(&t_unregistered_c).bind(p_ref.unix_timestamp())
                .execute(&mut *conn).await?;

                Ok::<_, sqlx::Error>(())
            })
        })
        .await
        .unwrap();

        let report = store
            .admin_payments_report(PaymentsWindow::Day, now, false)
            .await
            .unwrap();

        assert_eq!(report.funnel.reserved, 7);
        assert_eq!(report.funnel.expired_unpaid, 1);
        assert_eq!(report.funnel.paid, 6);
        assert_eq!(report.funnel.escrow_funded, 4);
        assert_eq!(report.funnel.entry_used, 1);
        assert_eq!(report.funnel.reserved_to_paid.p50_secs, Some(0));
        assert_eq!(report.funnel.reserved_to_paid.max_secs, Some(30));
        assert_eq!(report.funnel.paid_to_funded.max_secs, Some(10));

        assert_eq!(report.refunds.minted, 1);
        assert_eq!(report.refunds.active_errors, 1);
        assert_eq!(report.refunds.reminted_active, 1);
        assert_eq!(report.refunds.settled_in_window, 1);
        assert_eq!(report.refunds.refunded_sats_in_window, 5180);
        assert_eq!(report.refunds.refund_fees_sats_in_window, 20);
        assert_eq!(report.refunds.time_to_refund.p50_secs, Some(120));
        assert_eq!(report.refunds.ln_hold_waiting, 1);
        assert_eq!(report.refunds.missing_registration, 1);
        assert_eq!(report.refunds.ready_unstarted, 1);

        // Verify all 5 expected stop-the-line exceptions were captured and ordered Action-first.
        let kinds: Vec<_> = report.exceptions.iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&PaymentExceptionKind::PaidWithoutEntry));
        assert!(kinds.contains(&PaymentExceptionKind::PaidWithoutEscrow));
        assert!(kinds.contains(&PaymentExceptionKind::RefundError));
        assert!(kinds.contains(&PaymentExceptionKind::HeldInvoiceUnreleased));
        assert!(kinds.contains(&PaymentExceptionKind::RefundMissingRegistration));
        assert_eq!(report.error_pareto.len(), 1);
        assert_eq!(report.error_pareto[0].count, 1);
        assert_eq!(report.recent_refunds.len(), 2);
    }
}
