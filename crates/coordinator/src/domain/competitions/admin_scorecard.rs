//! Read-only Competition Scorecard, Payout Exceptions, Oracle Audit & City Reliability report
//! for `/admin/scorecard`.
//!
//! Answers:
//! - Did every competition settle and pay out cleanly? (with active issues floated to the top)
//! - Did the oracle data work cleanly, or were pre-signing blocks / post-window reading revisions
//!   or unsigned expiries required?
//! - Which cities / stations used in competitions are causing recurring trouble?

use std::collections::{BTreeMap, HashMap};

use sqlx::Row;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    oracle_snapshots::{IncompletePair, OracleSnapshot, ReadingRevision},
    Competition, CompetitionKind, CompetitionStore, Coordinator, OperatorPayoutProgress,
    OwedWinner, RefundProgress,
};
use crate::{
    domain::{leaderboard::Phase, Error},
    infra::oracle_weather::Station,
};

/// Signing delay beyond this threshold after `signing_date` marks an attested event as `Delayed`.
const DELAYED_SIGNING_SECS: i64 = 30 * 60;
const MAX_EXCEPTIONS: usize = 100;
const MAX_COMPETITION_ROWS: usize = 100;

/// Window for the scorecard matrix and station reliability rollups.
/// Active payout & oracle exceptions are always global regardless of window.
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

/// One stop-the-line payout issue floated ahead of the scorecard.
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

/// One oracle abnormality floated ahead of the scorecard.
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

/// Oracle outcome status for one competition row in the outcome matrix.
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

/// One competition row in the outcome matrix.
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

/// City / station reliability row, sorted worst trouble score first.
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

/// Grouped failure cause for Pareto inspection.
#[derive(Clone, Debug, PartialEq)]
pub struct FailureBucket {
    pub reason: String,
    pub count: u64,
    pub share_pct: f64,
}

/// Top-level counters for the 3-second Andon strip.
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

/// Complete operator report for `/admin/scorecard`.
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

/// Compact summary for the Factory Floor Andon banner on `/admin/operations`.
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

fn normalize_reason(raw: &str) -> String {
    let first = raw.trim().lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return "Unspecified error".to_owned();
    }
    let short: String = first.chars().take(90).collect();
    if first.chars().count() > 90 {
        format!("{short}…")
    } else {
        short
    }
}

fn incomplete_label(pair: &IncompletePair) -> String {
    let why = match (pair.no_forecast, pair.no_observation) {
        (true, true) => "no forecast, no observation",
        (true, false) => "no forecast",
        _ => "no observation",
    };
    format!("{} {} ({why})", pair.station, pair.metric)
}

fn is_late_competition(c: &Competition, now: OffsetDateTime) -> bool {
    c.awaiting_attestation_at.is_some()
        && c.attestation.is_none()
        && c.outcome_broadcasted_at.is_none()
        && c.expiry_broadcasted_at.is_none()
        && c.cancelled_at.is_none()
        && c.failed_at.is_none()
        && now >= c.event_submission.signing_date
}

fn contract_status(c: &Competition, now: OffsetDateTime) -> (&'static str, bool, bool) {
    if c.failed_at.is_some() {
        return ("Failed", false, true);
    }
    if c.expiry_broadcasted_at.is_some() {
        return ("Expired unsigned", false, true);
    }
    if c.cancelled_at.is_some() {
        return ("Cancelled", false, false);
    }
    if c.completed_at.is_some() {
        return ("Completed", true, false);
    }
    match Phase::of(c, now) {
        Phase::Scored => ("Result signed", true, false),
        Phase::AwaitingResult => ("Awaiting result", false, is_late_competition(c, now)),
        Phase::Live => ("Live weather", true, false),
        Phase::Upcoming => ("Pending / open", true, false),
        Phase::Expired => ("Expired", false, true),
        Phase::Unfilled => ("Unfilled", false, false),
        Phase::Cancelled => ("Cancelled", false, false),
        Phase::Failed => ("Failed", false, true),
    }
}

fn parse_rfc3339_or_sqlite(raw: &str) -> Option<OffsetDateTime> {
    let trimmed = raw.trim();
    if let Ok(dt) = OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339) {
        return Some(dt);
    }
    let fmt = time::format_description::parse_borrowed::<1>(
        "[year]-[month]-[day] [hour]:[minute]:[second]",
    )
    .ok()?;
    time::PrimitiveDateTime::parse(trimmed, &fmt)
        .ok()
        .map(time::PrimitiveDateTime::assume_utc)
}

impl CompetitionStore {
    /// Query global payout issues (holds, failed/retrying payout_jobs, failed/retrying payouts)
    /// and a Pareto breakdown of payout failure reasons.
    async fn global_payout_issues(
        &self,
        comp_locations: &HashMap<String, String>,
        owed: &[OwedWinner],
        now: OffsetDateTime,
    ) -> Result<(Vec<PayoutIssue>, Vec<FailureBucket>, HashMap<String, usize>), sqlx::Error> {
        let pool = self.db_connection.read();
        let now_ts = now.unix_timestamp();
        let mut issues = Vec::new();
        let mut by_comp: HashMap<String, usize> = HashMap::new();
        let mut error_counts: BTreeMap<String, u64> = BTreeMap::new();

        let loc = |cid: &str| {
            comp_locations
                .get(cid)
                .cloned()
                .unwrap_or_else(|| "Unknown stations".to_owned())
        };

        // 1. Active payout holds (stop-the-line)
        let hold_rows = sqlx::query(
            "SELECT h.entry_id, e.event_id, h.amount_sats, h.reason, h.held_at
             FROM payout_holds h
             LEFT JOIN entries e ON e.id = h.entry_id
             WHERE h.released_at IS NULL
             ORDER BY h.held_at ASC",
        )
        .fetch_all(pool)
        .await?;
        for row in hold_rows {
            let entry_id: String = row.try_get("entry_id")?;
            let cid = row
                .try_get::<Option<String>, _>("event_id")?
                .unwrap_or_default();
            let amount_sats = row.try_get::<i64, _>("amount_sats")?.try_into().ok();
            let reason: String = row.try_get("reason")?;
            let held_at: String = row.try_get("held_at")?;
            let age_secs = parse_rfc3339_or_sqlite(&held_at)
                .map(|dt| (now - dt).whole_seconds().max(0))
                .unwrap_or(0);
            *by_comp.entry(cid.clone()).or_insert(0) += 1;
            *error_counts.entry(normalize_reason(&reason)).or_insert(0) += 1;
            issues.push(PayoutIssue {
                kind: PayoutIssueKind::PayoutHold,
                is_action: true,
                competition_id: cid.clone(),
                locations: loc(&cid),
                entry_id: entry_id.clone(),
                amount_sats,
                attempts: 0,
                age_secs,
                detail: reason,
                target_href: format!("/admin/funds?q={entry_id}"),
            });
        }

        // 2. Unpaid owed winners (stop-the-line)
        for winner in owed.iter().filter(|w| w.is_owed()) {
            let cid = winner.competition_id.to_string();
            let entry_id = winner.entry_id.to_string();
            let age_secs = parse_rfc3339_or_sqlite(&winner.owed_since)
                .map(|dt| (now - dt).whole_seconds().max(0))
                .unwrap_or(0);
            *by_comp.entry(cid.clone()).or_insert(0) += 1;
            issues.push(PayoutIssue {
                kind: PayoutIssueKind::OwedWinner,
                is_action: true,
                competition_id: cid.clone(),
                locations: loc(&cid),
                entry_id,
                amount_sats: Some(winner.amount_sats),
                attempts: 0,
                age_secs,
                detail: winner.output_status(),
                target_href: format!("/admin/operations/{cid}#owed-winners"),
            });
        }

        // 3. Open retrying or unrecovered failed automatic payout jobs
        let job_rows = sqlx::query(
            "SELECT j.entry_id, e.event_id, j.attempts, j.last_error, j.created_at, j.failed_at,
                    p.payout_amount_sats
             FROM payout_jobs j
             JOIN entries e ON e.id = j.entry_id
             LEFT JOIN payouts p ON p.id = j.payout_id
             WHERE (
                 (j.completed_at IS NULL AND j.failed_at IS NULL AND j.attempts > 0)
                 OR (j.failed_at IS NOT NULL
                     AND NOT EXISTS (SELECT 1 FROM payout_jobs later
                                     WHERE later.entry_id = j.entry_id AND later.failed_at IS NULL)
                     AND NOT EXISTS (SELECT 1 FROM payouts ok
                                     WHERE ok.entry_id = j.entry_id AND ok.succeed_at IS NOT NULL))
             )
             ORDER BY j.created_at ASC",
        )
        .fetch_all(pool)
        .await?;
        for row in job_rows {
            let entry_id: String = row.try_get("entry_id")?;
            let cid: String = row.try_get("event_id")?;
            let attempts = row.try_get::<i64, _>("attempts")?.max(0) as u64;
            let last_error: Option<String> = row.try_get("last_error")?;
            let created_at: i64 = row.try_get("created_at")?;
            let failed_at: Option<i64> = row.try_get("failed_at")?;
            let amount_sats = row
                .try_get::<Option<i64>, _>("payout_amount_sats")?
                .and_then(|v| u64::try_from(v).ok());
            let is_failed = failed_at.is_some();
            let detail = last_error
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if is_failed {
                        "Automatic payout job failed".into()
                    } else {
                        "Waiting for next retry".into()
                    }
                });
            *by_comp.entry(cid.clone()).or_insert(0) += 1;
            if let Some(err) = last_error.as_deref().filter(|s| !s.trim().is_empty()) {
                *error_counts.entry(normalize_reason(err)).or_insert(0) += 1;
            }
            issues.push(PayoutIssue {
                kind: if is_failed {
                    PayoutIssueKind::JobFailed
                } else {
                    PayoutIssueKind::JobRetrying
                },
                is_action: is_failed || attempts >= 3,
                competition_id: cid.clone(),
                locations: loc(&cid),
                entry_id: entry_id.clone(),
                amount_sats,
                attempts,
                age_secs: (now_ts - created_at).max(0),
                detail,
                target_href: format!("/admin/funds?q={entry_id}"),
            });
        }

        // 4. Retrying or unrecovered failed Lightning payouts (entries with no succeeded payout)
        let payout_rows = sqlx::query(
            "SELECT p.entry_id, e.event_id, p.payout_amount_sats, p.initiated_at,
                    p.failed_at, p.send_attempts, p.lightning_address, p.error
             FROM payouts p
             JOIN entries e ON e.id = p.entry_id
             WHERE p.succeed_at IS NULL
               AND (p.send_attempts > 0 OR p.failed_at IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM payouts ok
                               WHERE ok.entry_id = p.entry_id AND ok.succeed_at IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM owed_winners ow
                               WHERE ow.entry_id = p.entry_id AND (ow.settled_at IS NOT NULL OR ow.claimed_on_chain_at IS NOT NULL))
             ORDER BY p.initiated_at ASC",
        )
        .fetch_all(pool)
        .await?;
        for row in payout_rows {
            let entry_id: String = row.try_get("entry_id")?;
            // Skip duplicating an entry already surfaced via payout_jobs above.
            if issues.iter().any(|i| {
                i.entry_id == entry_id
                    && matches!(
                        i.kind,
                        PayoutIssueKind::JobFailed | PayoutIssueKind::JobRetrying
                    )
            }) {
                continue;
            }
            let cid: String = row.try_get("event_id")?;
            let amount_sats = row.try_get::<i64, _>("payout_amount_sats")?.try_into().ok();
            let initiated_at: String = row.try_get("initiated_at")?;
            let failed_at: Option<String> = row.try_get("failed_at")?;
            let send_attempts = row.try_get::<i64, _>("send_attempts")?.max(0) as u64;
            let ln_addr: Option<String> = row.try_get("lightning_address")?;
            let err_blob: Option<Vec<u8>> = row.try_get("error")?;
            let err_text = err_blob
                .and_then(|b| String::from_utf8(b).ok())
                .map(|s| s.trim().trim_matches('"').to_owned())
                .filter(|s| !s.is_empty());
            let is_failed = failed_at.is_some();
            let detail = match (&err_text, &ln_addr) {
                (Some(err), _) => err.clone(),
                (None, Some(addr)) => {
                    format!("Lightning send to {addr} ({send_attempts} failed sends)")
                }
                (None, None) => format!("{send_attempts} failed Lightning sends"),
            };
            if let Some(err) = &err_text {
                *error_counts.entry(normalize_reason(err)).or_insert(0) += 1;
            } else if is_failed {
                *error_counts
                    .entry("Lightning payment failed (no route / timeout)".into())
                    .or_insert(0) += 1;
            }
            let age_secs = parse_rfc3339_or_sqlite(&initiated_at)
                .map(|dt| (now - dt).whole_seconds().max(0))
                .unwrap_or(0);
            *by_comp.entry(cid.clone()).or_insert(0) += 1;
            issues.push(PayoutIssue {
                kind: if is_failed {
                    PayoutIssueKind::SendFailed
                } else {
                    PayoutIssueKind::SendRetrying
                },
                is_action: is_failed || send_attempts >= 3,
                competition_id: cid.clone(),
                locations: loc(&cid),
                entry_id: entry_id.clone(),
                amount_sats,
                attempts: send_attempts,
                age_secs,
                detail,
                target_href: format!("/admin/funds?q={entry_id}"),
            });
        }

        issues.sort_by(|a, b| {
            b.is_action
                .cmp(&a.is_action)
                .then_with(|| b.age_secs.cmp(&a.age_secs))
                .then_with(|| a.entry_id.cmp(&b.entry_id))
        });
        issues.truncate(MAX_EXCEPTIONS);

        let total_err: u64 = error_counts.values().sum();
        let mut pareto: Vec<FailureBucket> = error_counts
            .into_iter()
            .map(|(reason, count)| FailureBucket {
                reason,
                count,
                share_pct: if total_err == 0 {
                    0.0
                } else {
                    (count as f64 / total_err as f64) * 100.0
                },
            })
            .collect();
        pareto.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));

        Ok((issues, pareto, by_comp))
    }
}

/// Pure scorecard assembly from loaded coordinator records + persisted oracle snapshots + optional
/// cached station names.
#[allow(clippy::too_many_arguments)]
pub fn build_scorecard_report(
    window: ScorecardWindow,
    now: OffsetDateTime,
    competitions: &[Competition],
    snapshots: &HashMap<Uuid, OracleSnapshot>,
    payout_progress: &HashMap<Uuid, OperatorPayoutProgress>,
    refunds: &HashMap<Uuid, RefundProgress>,
    owed: &[OwedWinner],
    payout_issues: Vec<PayoutIssue>,
    payout_error_pareto: Vec<FailureBucket>,
    payout_issues_by_comp: &HashMap<String, usize>,
    station_names: &HashMap<String, String>,
) -> ScorecardReport {
    let cutoff = window.cutoff(now);
    let mut totals = ScorecardTotals {
        active_payout_holds: payout_issues
            .iter()
            .filter(|i| i.kind == PayoutIssueKind::PayoutHold)
            .count(),
        unpaid_owed_winners: owed.iter().filter(|w| w.is_owed()).count(),
        unpaid_owed_sats: owed
            .iter()
            .filter(|w| w.is_owed())
            .map(|w| w.amount_sats)
            .sum(),
        failing_or_retrying_payouts: payout_issues
            .iter()
            .filter(|i| {
                matches!(
                    i.kind,
                    PayoutIssueKind::JobFailed
                        | PayoutIssueKind::JobRetrying
                        | PayoutIssueKind::SendFailed
                        | PayoutIssueKind::SendRetrying
                )
            })
            .count(),
        ..Default::default()
    };

    let mut oracle_issues = Vec::new();
    let mut rows = Vec::new();

    #[derive(Default)]
    struct StationAcc {
        runs: u64,
        clean: u64,
        delayed_or_blocked: u64,
        revised: u64,
        expired_unsigned: u64,
        incomplete_by_metric: BTreeMap<String, u64>,
    }
    let mut station_acc: BTreeMap<String, StationAcc> = BTreeMap::new();

    let mut ordered: Vec<&Competition> = competitions
        .iter()
        .filter(|c| !(c.kind == CompetitionKind::Queued && c.pools_formed_at.is_some()))
        .collect();
    ordered.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));

    for c in ordered {
        let snap = snapshots.get(&c.id);
        let locations = c.event_submission.locations.join(" · ");
        let late = is_late_competition(c, now);
        let in_window = cutoff.is_none_or(|cut| c.created_at >= cut);

        // Global late oracle exceptions (never hidden by window).
        if late {
            totals.late_oracle_competitions += 1;
            let (kind, block_code, detail, incomplete_labels) = match snap {
                Some(s) if s.last_block_code.is_some() => (
                    OracleIssueKind::LateBlocked,
                    s.last_block_code.clone(),
                    s.last_block_message
                        .clone()
                        .unwrap_or_else(|| "Oracle reported a settlement block.".into()),
                    s.incomplete_pairs.iter().map(incomplete_label).collect(),
                ),
                _ => (
                    OracleIssueKind::LateUnsigned,
                    None,
                    "Signing deadline passed without attestation. Check oracle event status."
                        .into(),
                    vec![],
                ),
            };
            oracle_issues.push(OracleIssue {
                kind,
                is_action: true,
                competition_id: c.id.to_string(),
                locations: locations.clone(),
                signing_date: c.event_submission.signing_date,
                block_code,
                detail,
                incomplete_labels,
            });
        }

        if !in_window {
            continue;
        }

        let (contract_label, contract_is_ok, contract_is_action) = contract_status(c, now);
        let settled_or_expired = c.attestation.is_some() || c.expiry_broadcasted_at.is_some();
        let finished = c.completed_at.is_some()
            || settled_or_expired
            || c.failed_at.is_some()
            || c.cancelled_at.is_some();

        if settled_or_expired {
            totals.settled_total += 1;
            if snap.is_some_and(|s| s.finalized_at.is_some() || c.expiry_broadcasted_at.is_some()) {
                totals.snapshots_synced += 1;
            }
        }

        let (oracle_verdict, oracle_note) = if c.expiry_broadcasted_at.is_some() {
            totals.expired_unsigned_in_window += 1;
            let code = snap.and_then(|s| s.last_block_code.clone());
            let note = match (
                code.as_deref(),
                snap.and_then(|s| s.last_block_message.as_deref()),
            ) {
                (Some(code), Some(msg)) => format!("{code}: {msg}"),
                (Some(code), None) => format!("Last oracle block: {code}"),
                _ => "Contract expired before oracle signed".into(),
            };
            oracle_issues.push(OracleIssue {
                kind: OracleIssueKind::ExpiredUnsigned,
                is_action: true,
                competition_id: c.id.to_string(),
                locations: locations.clone(),
                signing_date: c.event_submission.signing_date,
                block_code: code,
                detail: note.clone(),
                incomplete_labels: snap
                    .map(|s| s.incomplete_pairs.iter().map(incomplete_label).collect())
                    .unwrap_or_default(),
            });
            (OracleVerdict::ExpiredUnsigned, note)
        } else if late {
            let note = snap
                .and_then(|s| s.last_block_code.as_deref())
                .map(|code| format!("Blocked: {code}"))
                .unwrap_or_else(|| "Past signing date, unsigned".into());
            (OracleVerdict::Blocked, note)
        } else if c.attestation.is_some() {
            match snap {
                Some(s) if s.had_revision() => {
                    totals.revised_oracle_in_window += 1;
                    if s.had_block() {
                        totals.previously_blocked_in_window += 1;
                    }
                    let note = format!(
                        "{} post-window reading revisions{}",
                        s.readings_revised_count,
                        if s.had_block() {
                            format!(" · {} pre-sign blocks", s.block_count)
                        } else {
                            String::new()
                        }
                    );
                    oracle_issues.push(OracleIssue {
                        kind: OracleIssueKind::RevisedBeforeSigning,
                        is_action: false,
                        competition_id: c.id.to_string(),
                        locations: locations.clone(),
                        signing_date: c.event_submission.signing_date,
                        block_code: s.last_block_code.clone(),
                        detail: note.clone(),
                        incomplete_labels: s
                            .incomplete_pairs
                            .iter()
                            .map(incomplete_label)
                            .collect(),
                    });
                    (OracleVerdict::Revised, note)
                }
                Some(s)
                    if s.had_block()
                        || s.signing_delay_secs()
                            .is_some_and(|delay| delay > DELAYED_SIGNING_SECS) =>
                {
                    if s.had_block() {
                        totals.previously_blocked_in_window += 1;
                    }
                    let note = if s.had_block() {
                        format!(
                            "Cleared after {} block(s) ({})",
                            s.block_count,
                            s.last_block_code.as_deref().unwrap_or("blocked")
                        )
                    } else {
                        "Signed past 30m target".into()
                    };
                    (OracleVerdict::Delayed, note)
                }
                Some(s) if s.finalized_at.is_some() => {
                    (OracleVerdict::Clean, "Attested cleanly".into())
                }
                _ => (
                    OracleVerdict::NotSynced,
                    "Attested; oracle snapshot syncing in background".into(),
                ),
            }
        } else {
            (OracleVerdict::Pending, "Not yet due for signing".into())
        };

        let comp_payout_issues = payout_issues_by_comp
            .get(&c.id.to_string())
            .copied()
            .unwrap_or(0);
        let progress = payout_progress.get(&c.id).copied();

        if finished && c.cancelled_at.is_none() {
            totals.finished_competitions += 1;
            if c.failed_at.is_some() || c.expiry_broadcasted_at.is_some() {
                totals.failed_or_expired_competitions += 1;
            } else if c.attestation.is_some()
                && comp_payout_issues == 0
                && progress.is_some_and(OperatorPayoutProgress::all_paid)
            {
                totals.clean_success_competitions += 1;
            }
        }

        // Station / city reliability accounting (for every competition that reached weather/settlement).
        if c.awaiting_attestation_at.is_some() || settled_or_expired {
            for station in &c.event_submission.locations {
                let acc = station_acc.entry(station.clone()).or_default();
                acc.runs += 1;
                match oracle_verdict {
                    OracleVerdict::ExpiredUnsigned => acc.expired_unsigned += 1,
                    OracleVerdict::Blocked | OracleVerdict::Delayed => {
                        let named_in_incomplete = snap.is_some_and(|s| {
                            s.incomplete_pairs.is_empty()
                                || s.incomplete_pairs.iter().any(|p| p.station == *station)
                        });
                        if named_in_incomplete || snap.is_none() {
                            acc.delayed_or_blocked += 1;
                        } else {
                            acc.clean += 1;
                        }
                    }
                    OracleVerdict::Revised => {
                        if snap.is_some_and(|s| s.revisions.iter().any(|r| r.station == *station)) {
                            acc.revised += 1;
                        } else {
                            acc.clean += 1;
                        }
                    }
                    OracleVerdict::Clean => acc.clean += 1,
                    OracleVerdict::Pending | OracleVerdict::NotSynced => {}
                }
            }
            if let Some(s) = snap {
                for pair in &s.incomplete_pairs {
                    let acc = station_acc.entry(pair.station.clone()).or_default();
                    *acc.incomplete_by_metric
                        .entry(pair.metric.clone())
                        .or_insert(0) += 1;
                }
            }
        }

        if rows.len() < MAX_COMPETITION_ROWS {
            rows.push(CompetitionScoreRow {
                competition_id: c.id,
                locations,
                created_at: c.created_at,
                kind: c.kind.as_str(),
                contract_label,
                contract_is_ok,
                contract_is_action,
                paid_entries: c.total_paid_entries as usize,
                allowed_entries: c.event_submission.total_allowed_entries,
                retained_errors: c.errors.len(),
                oracle_verdict,
                oracle_note,
                signing_delay_secs: snap.and_then(OracleSnapshot::signing_delay_secs),
                block_count: snap.map_or(0, |s| s.block_count),
                revisions: snap.map(|s| s.revisions.clone()).unwrap_or_default(),
                incomplete_pairs: snap.map(|s| s.incomplete_pairs.clone()).unwrap_or_default(),
                payout_progress: progress,
                payout_issues_count: comp_payout_issues,
                refund_progress: refunds.get(&c.id).copied(),
            });
        }
    }

    // Order oracle issues: Action first, then oldest signing date first.
    oracle_issues.sort_by(|a, b| {
        b.is_action
            .cmp(&a.is_action)
            .then_with(|| a.signing_date.cmp(&b.signing_date))
            .then_with(|| a.competition_id.cmp(&b.competition_id))
    });
    oracle_issues.truncate(MAX_EXCEPTIONS);

    // Pareto sort stations: worst trouble count / unsigned expiries / issue rate first.
    let mut stations: Vec<StationReliabilityRow> = station_acc
        .into_iter()
        .map(|(station_id, acc)| {
            let troubled = acc.delayed_or_blocked + acc.revised + acc.expired_unsigned;
            let issue_rate_pct = if acc.runs == 0 {
                0.0
            } else {
                (troubled as f64 / acc.runs as f64) * 100.0
            };
            StationReliabilityRow {
                city_name: station_names.get(&station_id).cloned(),
                station_id,
                competitions_run: acc.runs,
                clean_attested: acc.clean,
                delayed_or_blocked: acc.delayed_or_blocked,
                revised_readings: acc.revised,
                expired_unsigned: acc.expired_unsigned,
                incomplete_by_metric: acc.incomplete_by_metric,
                issue_rate_pct,
            }
        })
        .collect();
    stations.sort_by(|a, b| {
        b.expired_unsigned
            .cmp(&a.expired_unsigned)
            .then_with(|| b.troubled_runs().cmp(&a.troubled_runs()))
            .then_with(|| b.incomplete_total().cmp(&a.incomplete_total()))
            .then_with(|| {
                b.issue_rate_pct
                    .partial_cmp(&a.issue_rate_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.station_id.cmp(&b.station_id))
    });

    ScorecardReport {
        window,
        generated_at: now,
        totals,
        payout_issues,
        payout_error_pareto,
        oracle_issues,
        competitions: rows,
        stations,
    }
}

impl Coordinator {
    pub async fn admin_scorecard_report(
        &self,
        window: ScorecardWindow,
        station_list: Option<&[Station]>,
    ) -> Result<ScorecardReport, Error> {
        let now = OffsetDateTime::now_utc();
        let (competitions, snapshots, refunds, owed) = tokio::try_join!(
            self.list_competitions(),
            self.list_oracle_snapshots(),
            self.refund_progress(None),
            self.owed_winners(false),
        )?;
        let payout_progress = self.operator_payout_progress(&competitions).await?;
        let comp_locations: HashMap<String, String> = competitions
            .iter()
            .map(|c| (c.id.to_string(), c.event_submission.locations.join(" · ")))
            .collect();
        let (payout_issues, payout_error_pareto, payout_issues_by_comp) = self
            .competition_store
            .global_payout_issues(&comp_locations, &owed, now)
            .await
            .map_err(Error::DbError)?;

        let station_names: HashMap<String, String> = station_list
            .unwrap_or(&[])
            .iter()
            .map(|s| {
                let label = if s.state.is_empty() {
                    s.station_name.clone()
                } else {
                    format!("{}, {}", s.station_name, s.state)
                };
                (s.station_id.clone(), label)
            })
            .collect();

        Ok(build_scorecard_report(
            window,
            now,
            &competitions,
            &snapshots,
            &payout_progress,
            &refunds,
            &owed,
            payout_issues,
            payout_error_pareto,
            &payout_issues_by_comp,
            &station_names,
        ))
    }

    pub async fn admin_scorecard_andon_summary(&self) -> Result<ScorecardAndonSummary, Error> {
        let report = self
            .admin_scorecard_report(ScorecardWindow::Month, None)
            .await?;
        Ok(ScorecardAndonSummary {
            payout_holds: report.totals.active_payout_holds,
            unpaid_owed_winners: report.totals.unpaid_owed_winners,
            unpaid_owed_sats: report.totals.unpaid_owed_sats,
            failing_payout_jobs: report.totals.failing_or_retrying_payouts,
            late_oracle: report.totals.late_oracle_competitions,
            expired_unsigned_30d: report.totals.expired_unsigned_in_window,
            revised_oracle_30d: report.totals.revised_oracle_in_window,
            troubled_stations: report
                .stations
                .iter()
                .filter(|s| s.troubled_runs() > 0)
                .count(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::competitions::{Competition, CoordinatorFee, CreateEvent};
    use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
    use crate::infra::oracle_weather::{EventReadings, Reading, SettlementBlock};

    fn make_comp(now: OffsetDateTime, stations: &[&str]) -> Competition {
        let mut c = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now - Duration::hours(1),
            start_observation_date: now - Duration::hours(26),
            end_observation_date: now - Duration::hours(2),
            locations: stations.iter().map(|s| (*s).to_owned()).collect(),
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
        });
        c.awaiting_attestation_at = Some(now - Duration::hours(25));
        c
    }

    #[tokio::test]
    async fn scorecard_surfaces_payout_holds_jobs_oracle_revisions_and_problem_cities() {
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

        // 1. Expired unsigned competition caused by PAGK wind_speed
        let mut expired = make_comp(now, &["PAGK", "KSEA"]);
        expired.expiry_broadcasted_at = Some(now - Duration::minutes(20));
        let exp_id = expired.id;
        store
            .add_competition_with_tickets(expired.clone(), vec![])
            .await
            .unwrap();
        store
            .record_oracle_snapshot(
                exp_id,
                expired.event_submission.signing_date,
                expired.event_submission.end_observation_date,
                expired.event_submission.locations.clone(),
                vec!["temp_high", "wind_speed"],
                EventReadings {
                    readings: vec![
                        Reading {
                            target: "KSEA".into(),
                            metric: "temp_high".into(),
                            baseline: Some(60.0),
                            observed: Some(62.0),
                        },
                        Reading {
                            target: "PAGK".into(),
                            metric: "wind_speed".into(),
                            baseline: None,
                            observed: None,
                        },
                    ],
                    settlement_block: Some(SettlementBlock {
                        code: "incomplete_readings".into(),
                        message: "PAGK wind_speed missing".into(),
                        checked_at: Some("2026-12-10T10:00:00Z".into()),
                    }),
                    ..Default::default()
                },
                now - Duration::minutes(30),
            )
            .await
            .unwrap();

        // 2. Attested competition with a payout hold + failed payout job
        let mut signed = make_comp(now, &["KDEN", "KSEA"]);
        signed.attestation = Some(dlctix::secp::Scalar::one().into());
        signed.completed_at = Some(now - Duration::minutes(10));
        let signed_id = signed.id;
        store
            .add_competition_with_tickets(signed.clone(), vec![])
            .await
            .unwrap();

        let ticket_id = Uuid::now_v7().to_string();
        let entry_id = Uuid::now_v7();
        let entry_s = entry_id.to_string();
        let signed_s = signed_id.to_string();
        db.execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, paid_at)
                     VALUES (?, ?, 'enc', 'h1', datetime('now'))",
                )
                .bind(&ticket_id)
                .bind(&signed_s)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey, payout_hash, entry_submission)
                     VALUES (?, ?, ?, 'pk1', 'epk1', 'ph1', X'7B7D')",
                )
                .bind(&entry_s)
                .bind(&signed_s)
                .bind(&ticket_id)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO payout_holds (entry_id, payment_hash, amount_sats, reason, held_at)
                     VALUES (?, 'payhash1', 15000, 'LND reported unrecorded payment after restore', datetime('now', '-20 minutes'))",
                )
                .bind(&entry_s)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO payout_jobs (id, entry_id, request_json, created_at, retry_at, attempts, last_error, failed_at)
                     VALUES ('job-1', ?, '{}', ?, ?, 4, 'no route to lightning address', ?)",
                )
                .bind(&entry_s)
                .bind((now - Duration::minutes(30)).unix_timestamp())
                .bind(now.unix_timestamp())
                .bind((now - Duration::minutes(5)).unix_timestamp())
                .execute(&mut *conn)
                .await?;
                Ok::<_, sqlx::Error>(())
            })
        })
        .await
        .unwrap();

        let snaps = store.list_oracle_snapshots().await.unwrap();
        let comp_locs = HashMap::from([
            (exp_id.to_string(), "PAGK · KSEA".into()),
            (signed_id.to_string(), "KDEN · KSEA".into()),
        ]);
        let (payout_issues, pareto, by_comp) = store
            .global_payout_issues(&comp_locs, &[], now)
            .await
            .unwrap();
        let report = build_scorecard_report(
            ScorecardWindow::Month,
            now,
            &[expired, signed],
            &snaps,
            &HashMap::new(),
            &HashMap::new(),
            &[],
            payout_issues,
            pareto,
            &by_comp,
            &HashMap::from([("PAGK".into(), "Gulkana, AK".into())]),
        );

        assert_eq!(report.totals.active_payout_holds, 1);
        assert_eq!(report.totals.failing_or_retrying_payouts, 1);
        assert_eq!(report.totals.expired_unsigned_in_window, 1);
        assert_eq!(report.payout_issues.len(), 2);
        assert_eq!(report.payout_error_pareto.len(), 2);
        assert_eq!(report.oracle_issues.len(), 1);
        assert_eq!(
            report.oracle_issues[0].kind,
            OracleIssueKind::ExpiredUnsigned
        );
        // PAGK should rank at the top of problem cities (1 unsigned expiry + incomplete wind_speed)
        assert_eq!(report.stations[0].station_id, "PAGK");
        assert_eq!(report.stations[0].city_name.as_deref(), Some("Gulkana, AK"));
        assert_eq!(report.stations[0].expired_unsigned, 1);
        assert_eq!(
            report.stations[0].incomplete_by_metric.get("wind_speed"),
            Some(&1)
        );
    }
}
