//! Operator Competition Scorecard, Payout Exceptions, Oracle Audit & City Reliability board
//! (`/admin/scorecard`).

use maud::{html, Markup};
use time::macros::format_description;

use crate::{
    domain::admin_scorecard::{
        OracleVerdict, ScorecardReport, ScorecardWindow, StationReliabilityRow,
    },
    templates::{
        admin::andon::{
            andon_strip, duration_secs, pareto_bar, pct_text, segmented_bar, status_chip,
            AndonLamp, AndonLevel, BarSegment,
        },
        format::{sats, short_id, thousands},
    },
};

fn utc_compact(at: time::OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default()
}

fn opt_num(v: Option<f64>) -> String {
    v.map_or_else(|| "–".into(), |n| format!("{n:.1}"))
}

fn verdict_level(v: OracleVerdict) -> AndonLevel {
    match v {
        OracleVerdict::Clean | OracleVerdict::Pending => AndonLevel::Ok,
        OracleVerdict::Delayed | OracleVerdict::Revised => AndonLevel::Watch,
        OracleVerdict::Blocked | OracleVerdict::ExpiredUnsigned => AndonLevel::Action,
        OracleVerdict::NotSynced => AndonLevel::Unknown,
    }
}

fn station_level(row: &StationReliabilityRow) -> AndonLevel {
    if row.expired_unsigned > 0 || (row.competitions_run >= 2 && row.issue_rate_pct >= 25.0) {
        AndonLevel::Action
    } else if row.troubled_runs() > 0 || row.incomplete_total() > 0 {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    }
}

/// Render `/admin/scorecard`.
pub fn scorecard_page(report: &ScorecardReport) -> Markup {
    let t = &report.totals;
    let payout_actions = report.payout_action_count();
    let oracle_actions = report.oracle_action_count();
    let troubled_cities = report
        .stations
        .iter()
        .filter(|s| s.troubled_runs() > 0 || s.incomplete_total() > 0)
        .count();

    // 1. 3-second Andon strip
    let yield_level = if t.failed_or_expired_competitions > 0 {
        AndonLevel::Action
    } else if t.finished_competitions > t.clean_success_competitions {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    };
    let yield_lamp = AndonLamp {
        title: "Competition Yield".into(),
        level: yield_level,
        status_text: None,
        value: pct_text(
            t.clean_success_competitions as u64,
            t.finished_competitions as u64,
        ),
        detail: format!(
            "{} clean / {} finished · {} failed or expired",
            t.clean_success_competitions, t.finished_competitions, t.failed_or_expired_competitions
        ),
        target: Some("100% clean settlement & payout".into()),
        link: Some(("Outcome matrix".into(), "#competition-matrix".into())),
    };

    let payout_level =
        if payout_actions > 0 || t.active_payout_holds > 0 || t.unpaid_owed_winners > 0 {
            AndonLevel::Action
        } else if !report.payout_issues.is_empty() {
            AndonLevel::Watch
        } else {
            AndonLevel::Ok
        };
    let payout_lamp = AndonLamp {
        title: "Payout Health".into(),
        level: payout_level,
        status_text: None,
        value: if payout_actions > 0 {
            format!("{payout_actions} need action")
        } else if !report.payout_issues.is_empty() {
            format!("{} retrying", report.payout_issues.len())
        } else {
            "All clear".into()
        },
        detail: format!(
            "{} holds · {} owed ({}) · {} retrying/failed",
            t.active_payout_holds,
            t.unpaid_owed_winners,
            sats(t.unpaid_owed_sats),
            t.failing_or_retrying_payouts
        ),
        target: Some("0 holds, 0 owed, 0 failed".into()),
        link: Some(("Payout exceptions".into(), "#payout-exceptions".into())),
    };

    let oracle_level =
        if oracle_actions > 0 || t.late_oracle_competitions > 0 || t.expired_unsigned_in_window > 0
        {
            AndonLevel::Action
        } else if t.previously_blocked_in_window > 0 || t.revised_oracle_in_window > 0 {
            AndonLevel::Watch
        } else if t.settled_total > 0 && t.snapshots_synced == 0 {
            AndonLevel::Unknown
        } else {
            AndonLevel::Ok
        };
    let oracle_lamp = AndonLamp {
        title: "Oracle Data".into(),
        level: oracle_level,
        status_text: None,
        value: if t.late_oracle_competitions > 0 {
            format!("{} late now", t.late_oracle_competitions)
        } else if t.expired_unsigned_in_window > 0 {
            format!("{} expired unsigned", t.expired_unsigned_in_window)
        } else if t.revised_oracle_in_window > 0 || t.previously_blocked_in_window > 0 {
            format!(
                "{} revised · {} retried",
                t.revised_oracle_in_window, t.previously_blocked_in_window
            )
        } else {
            "Clean".into()
        },
        detail: format!(
            "{}/{} settled snapshots synced locally",
            t.snapshots_synced, t.settled_total
        ),
        target: Some("0 late, 0 expired unsigned".into()),
        link: Some(("Oracle audit".into(), "#oracle-issues".into())),
    };

    let city_level = if report.stations.iter().any(|s| s.expired_unsigned > 0) {
        AndonLevel::Action
    } else if troubled_cities > 0 {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    };
    let city_lamp = AndonLamp {
        title: "Cities & Stations".into(),
        level: city_level,
        status_text: None,
        value: if troubled_cities > 0 {
            format!("{troubled_cities} troubled")
        } else {
            format!("{} clean", report.stations.len())
        },
        detail: match report.stations.first().filter(|s| s.troubled_runs() > 0) {
            Some(worst) => format!(
                "Top offender: {} ({:.0}% troubled over {} runs)",
                worst.station_id, worst.issue_rate_pct, worst.competitions_run
            ),
            None => "No recurring station issues recorded in window.".into(),
        },
        target: Some("0 unsigned expiries per city".into()),
        link: Some(("City Pareto".into(), "#city-reliability".into())),
    };

    let payout_board_level = payout_level;
    let oracle_board_level = oracle_level;

    html! {
        main.admin-workspace {
            p.eyebrow { "Competition health · Andon" }
            h1 { "Competition scorecard" }
            p { "Did competitions settle cleanly, pay every winner, and get reliable oracle data? Payout and oracle problems always float to the top." }

            nav.window-bar aria-label="Time window" {
                @for window in ScorecardWindow::ALL {
                    a.window-pill href=(format!("/admin/scorecard?window={}", window.as_str()))
                        aria-current=[(window == report.window).then_some("page")] {
                        (window.label())
                    }
                }
                span.note { "Updated " (utc_compact(report.generated_at)) }
            }

            (andon_strip("Competition health", &[yield_lamp, payout_lamp, oracle_lamp, city_lamp]))

            // 2. Stop-the-line Payout Exceptions FIRST
            section id="payout-exceptions" class=(format!("andon-board {}", payout_board_level.class())) {
                div.andon-board-head {
                    h2 { "Payout issues (stop-the-line)" }
                    (status_chip(
                        payout_board_level,
                        Some(&if report.payout_issues.is_empty() {
                            "All clear".into()
                        } else {
                            format!("{} active", report.payout_issues.len())
                        })
                    ))
                }
                @if report.payout_issues.is_empty() {
                    p.note { "No active payout holds, unpaid owed winners, or failing/retrying payout jobs." }
                } @else {
                    p.note { "Global across all competitions (never hidden by time window). Action items first, oldest first." }
                    div.scroll { table.ops-table {
                        thead { tr {
                            th { "Severity" }
                            th { "Issue" }
                            th { "Competition / Entry" }
                            th { "Amount" }
                            th { "Attempts / Age" }
                            th { "Reason" }
                            th { "Gemba" }
                        } }
                        tbody {
                            @for issue in &report.payout_issues {
                                @let level = if issue.is_action { AndonLevel::Action } else { AndonLevel::Watch };
                                tr {
                                    td { (status_chip(level, None)) }
                                    td { strong { (issue.kind.label()) } }
                                    td {
                                        a href=(format!("/admin/operations/{}", issue.competition_id)) { (issue.locations) }
                                        br;
                                        code title=(issue.entry_id) { "entry …" (short_id(&issue.entry_id)) }
                                    }
                                    td.num { @if let Some(amount) = issue.amount_sats { (sats(amount)) } @else { "–" } }
                                    td.num {
                                        @if issue.attempts > 0 { (issue.attempts) " tries · " }
                                        (duration_secs(issue.age_secs))
                                    }
                                    td { (issue.detail) }
                                    td { a href=(issue.target_href) { "Inspect →" } }
                                }
                            }
                        }
                    } }
                    @if !report.payout_error_pareto.is_empty() {
                        h3 { "Payout failure Pareto" }
                        div.scroll { table.ops-table {
                            thead { tr { th { "Failure reason" } th { "Share" } } }
                            tbody {
                                @for bucket in &report.payout_error_pareto {
                                    tr {
                                        td { code { (bucket.reason) } }
                                        td { (pareto_bar(bucket.count, bucket.share_pct, AndonLevel::Action)) }
                                    }
                                }
                            }
                        } }
                    }
                }
            }

            // 3. Oracle Issues & Pre-Signing Revisions SECOND
            section id="oracle-issues" class=(format!("andon-board {}", oracle_board_level.class())) {
                div.andon-board-head {
                    h2 { "Oracle issues & pre-signing revisions" }
                    (status_chip(
                        oracle_board_level,
                        Some(&if report.oracle_issues.is_empty() {
                            "Clean".into()
                        } else {
                            format!("{} flagged", report.oracle_issues.len())
                        })
                    ))
                }
                p.note {
                    "Attested oracle outcomes are immutable once signed. Any adjustment appears here as a pre-signing settlement block, a post-window reading revision (backfill or reviewed correction) before attestation, or an unsigned expiry."
                }
                @if t.settled_total > t.snapshots_synced {
                    p.notice {
                        (t.settled_total - t.snapshots_synced) " of " (t.settled_total) " settled competitions do not have a local oracle snapshot yet; the background refresher syncs older events automatically."
                    }
                }
                @if report.oracle_issues.is_empty() {
                    p.note { "No late/blocked events, unsigned expiries, or post-window reading revisions detected." }
                } @else {
                    div.scroll { table.ops-table {
                        thead { tr {
                            th { "Severity" }
                            th { "Signal" }
                            th { "Competition" }
                            th { "Signing due" }
                            th { "Oracle reason & missing readings" }
                            th { "Gemba" }
                        } }
                        tbody {
                            @for issue in &report.oracle_issues {
                                @let level = if issue.is_action { AndonLevel::Action } else { AndonLevel::Watch };
                                tr {
                                    td { (status_chip(level, None)) }
                                    td { strong { (issue.kind.label()) } }
                                    td {
                                        a href=(format!("/admin/operations/{}", issue.competition_id)) { (issue.locations) }
                                        br; code { "…" (short_id(&issue.competition_id)) }
                                    }
                                    td.num { (utc_compact(issue.signing_date)) }
                                    td {
                                        @if let Some(code) = &issue.block_code { code { (code) } " · " }
                                        (issue.detail)
                                        @if !issue.incomplete_labels.is_empty() {
                                            br; span.note { (issue.incomplete_labels.join(", ")) }
                                        }
                                    }
                                    td { a href=(format!("/admin/operations/{}", issue.competition_id)) { "Milestones →" } }
                                }
                            }
                        }
                    } }
                }
            }

            // 4. City / Station Reliability Pareto THIRD
            section id="city-reliability" class="panel-card" {
                h2 { "City & station reliability Pareto (" (report.window.label()) ")" }
                p.note { "Cities used in competitions, ordered worst trouble first so unreliable stations can be avoided in discovery." }
                @if report.stations.is_empty() {
                    p.note { "No funded or settled competitions in this window yet." }
                } @else {
                    div.scroll { table.ops-table {
                        thead { tr {
                            th { "Status" }
                            th { "Station / City" }
                            th { "Runs" }
                            th { "Clean" }
                            th { "Delayed / Blocked" }
                            th { "Revised" }
                            th { "Expired unsigned" }
                            th { "Missing metrics" }
                            th { "Trouble rate" }
                        } }
                        tbody {
                            @for row in &report.stations {
                                @let level = station_level(row);
                                tr {
                                    td { (status_chip(level, None)) }
                                    td {
                                        strong { (row.station_id) }
                                        @if let Some(city) = &row.city_name {
                                            br; span.note { (city) }
                                        }
                                    }
                                    td.num { (thousands(row.competitions_run)) }
                                    td.num { (thousands(row.clean_attested)) }
                                    td.num { (thousands(row.delayed_or_blocked)) }
                                    td.num { (thousands(row.revised_readings)) }
                                    td.num {
                                        @if row.expired_unsigned > 0 { strong.attention { (row.expired_unsigned) } }
                                        @else { "0" }
                                    }
                                    td {
                                        @if row.incomplete_by_metric.is_empty() {
                                            span.note { "None" }
                                        } @else {
                                            @for (idx, (metric, count)) in row.incomplete_by_metric.iter().enumerate() {
                                                @if idx > 0 { ", " }
                                                code { (metric) } "×" (count)
                                            }
                                        }
                                    }
                                    td { (pareto_bar(row.troubled_runs(), row.issue_rate_pct, level)) }
                                }
                            }
                        }
                    } }
                }
            }

            // 5. Competition-by-Competition Outcome Matrix FOURTH
            section id="competition-matrix" {
                h2 { "Competition outcome matrix (" (report.competitions.len()) " shown)" }
                p.note { "Newest first. Each row checks four gates: Contract, Oracle, Payouts, and Refunds." }
                @if report.competitions.is_empty() {
                    p.notice { "No competitions created in this window." }
                } @else {
                    div.scroll { table.ops-table {
                        thead { tr {
                            th { "Competition" }
                            th { "Contract" }
                            th { "Oracle" }
                            th { "Payouts" }
                            th { "Refunds" }
                        } }
                        tbody {
                            @for row in &report.competitions {
                                @let contract_lvl = if row.contract_is_action { AndonLevel::Action } else if row.contract_is_ok { AndonLevel::Ok } else { AndonLevel::Watch };
                                @let oracle_lvl = verdict_level(row.oracle_verdict);
                                @let payout_lvl = if row.payout_issues_count > 0 {
                                    AndonLevel::Action
                                } else if let Some(p) = row.payout_progress {
                                    if p.all_paid() { AndonLevel::Ok } else { AndonLevel::Watch }
                                } else {
                                    AndonLevel::Unknown
                                };
                                tr {
                                    td {
                                        a href=(format!("/admin/operations/{}", row.competition_id)) { (row.locations) }
                                        br;
                                        span.note {
                                            (utc_compact(row.created_at)) " · " (row.paid_entries) "/" (row.allowed_entries) " paid · " (row.kind)
                                        }
                                        br;
                                        a href=(format!("/admin/funds?competition={}", row.competition_id)) { "Trace funds" }
                                    }
                                    td {
                                        (status_chip(contract_lvl, Some(row.contract_label)))
                                        @if row.retained_errors > 0 {
                                            br; span.note { (row.retained_errors) " retained error(s)" }
                                        }
                                    }
                                    td {
                                        (status_chip(oracle_lvl, Some(row.oracle_verdict.label())))
                                        p.note {
                                            (row.oracle_note)
                                            @if let Some(delay) = row.signing_delay_secs.filter(|d| *d > 0) {
                                                " · signed +" (duration_secs(delay))
                                            }
                                        }
                                        @if !row.revisions.is_empty() {
                                            details {
                                                summary { (row.revisions.len()) " pre-sign revision(s)" }
                                                ul {
                                                    @for rev in &row.revisions {
                                                        li {
                                                            code { (rev.station) " " (rev.metric) }
                                                            ": base " (opt_num(rev.prev_baseline)) "→" (opt_num(rev.new_baseline))
                                                            ", obs " (opt_num(rev.prev_observed)) "→" (opt_num(rev.new_observed))
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    td {
                                        @if let Some(p) = row.payout_progress {
                                            @let pct = if p.expected == 0 { 0.0 } else { (p.paid as f64 / p.expected as f64) * 100.0 };
                                            (status_chip(payout_lvl, Some(&format!("{}/{} LN", p.paid, p.expected))))
                                            (segmented_bar(
                                                &format!("{} of {} payouts paid", p.paid, p.expected),
                                                &[
                                                    BarSegment { class: "seg-ok", pct, title: format!("Paid: {}", p.paid) },
                                                    BarSegment { class: if row.payout_issues_count > 0 { "seg-alert" } else { "seg-warn" }, pct: (100.0 - pct).max(0.0), title: format!("Remaining: {}", p.expected.saturating_sub(p.paid)) },
                                                ]
                                            ))
                                            @if row.payout_issues_count > 0 {
                                                span.attention { (row.payout_issues_count) " issue(s)" }
                                            }
                                        } @else if row.payout_issues_count > 0 {
                                            (status_chip(AndonLevel::Action, Some(&format!("{} issue(s)", row.payout_issues_count))))
                                        } @else {
                                            span.note { "–" }
                                        }
                                    }
                                    td {
                                        @if let Some(r) = row.refund_progress {
                                            @if r.escrowed > 0 || r.held > 0 || r.written_off > 0 {
                                                @let done = r.refunded >= r.escrowed && r.released + r.settled >= r.held;
                                                (status_chip(if done { AndonLevel::Ok } else { AndonLevel::Watch }, Some(&format!("{}/{} ref", r.refunded + r.released, r.escrowed + r.held))))
                                                @if r.written_off > 0 {
                                                    br; span.note { (r.written_off) " written off" }
                                                }
                                            } @else {
                                                span.note { "–" }
                                            }
                                        } @else {
                                            span.note { "–" }
                                        }
                                    }
                                }
                            }
                        }
                    } }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        admin_scorecard::{
            CompetitionScoreRow, FailureBucket, OracleIssue, OracleIssueKind, PayoutIssue,
            PayoutIssueKind, ScorecardTotals,
        },
        oracle_snapshots::ReadingRevision,
        OperatorPayoutProgress,
    };
    use std::collections::BTreeMap;
    use time::OffsetDateTime;
    use uuid::Uuid;

    #[test]
    fn scorecard_page_surfaces_payout_oracle_revisions_and_escapes_errors() {
        let now = OffsetDateTime::now_utc();
        let cid = Uuid::now_v7();
        let report = ScorecardReport {
            window: ScorecardWindow::Month,
            generated_at: now,
            totals: ScorecardTotals {
                finished_competitions: 2,
                clean_success_competitions: 1,
                failed_or_expired_competitions: 1,
                active_payout_holds: 1,
                unpaid_owed_winners: 0,
                unpaid_owed_sats: 0,
                failing_or_retrying_payouts: 0,
                late_oracle_competitions: 0,
                expired_unsigned_in_window: 1,
                revised_oracle_in_window: 1,
                previously_blocked_in_window: 1,
                snapshots_synced: 2,
                settled_total: 2,
            },
            payout_issues: vec![PayoutIssue {
                kind: PayoutIssueKind::PayoutHold,
                is_action: true,
                competition_id: cid.to_string(),
                locations: "KDEN · KSEA".into(),
                entry_id: Uuid::now_v7().to_string(),
                amount_sats: Some(12_000),
                attempts: 0,
                age_secs: 600,
                detail: "<script>bad</script> hold".into(),
                target_href: "/admin/funds?q=abc".into(),
            }],
            payout_error_pareto: vec![FailureBucket {
                reason: "hold".into(),
                count: 1,
                share_pct: 100.0,
            }],
            oracle_issues: vec![OracleIssue {
                kind: OracleIssueKind::ExpiredUnsigned,
                is_action: true,
                competition_id: cid.to_string(),
                locations: "PAGK · KSEA".into(),
                signing_date: now,
                block_code: Some("incomplete_readings".into()),
                detail: "PAGK wind_speed missing".into(),
                incomplete_labels: vec!["PAGK wind_speed (no observation)".into()],
            }],
            competitions: vec![CompetitionScoreRow {
                competition_id: cid,
                locations: "KDEN · KSEA".into(),
                created_at: now,
                kind: "single",
                contract_label: "Completed",
                contract_is_ok: true,
                contract_is_action: false,
                paid_entries: 4,
                allowed_entries: 4,
                retained_errors: 0,
                oracle_verdict: OracleVerdict::Revised,
                oracle_note: "1 post-window reading revisions".into(),
                signing_delay_secs: Some(120),
                block_count: 1,
                revisions: vec![ReadingRevision {
                    station: "KDEN".into(),
                    metric: "temp_high".into(),
                    prev_baseline: Some(70.0),
                    new_baseline: Some(70.0),
                    prev_observed: Some(72.0),
                    new_observed: Some(74.0),
                    recorded_at: now.unix_timestamp(),
                }],
                incomplete_pairs: vec![],
                payout_progress: Some(OperatorPayoutProgress {
                    paid: 1,
                    expected: 1,
                }),
                payout_issues_count: 1,
                refund_progress: None,
            }],
            stations: vec![StationReliabilityRow {
                station_id: "PAGK".into(),
                city_name: Some("Gulkana, AK".into()),
                competitions_run: 2,
                clean_attested: 1,
                delayed_or_blocked: 0,
                revised_readings: 0,
                expired_unsigned: 1,
                incomplete_by_metric: BTreeMap::from([("wind_speed".into(), 1)]),
                issue_rate_pct: 50.0,
            }],
        };

        let html = scorecard_page(&report).into_string();
        assert!(html.contains("Competition scorecard"));
        assert!(html.contains("Payout hold (reconcile)"));
        assert!(html.contains("PAGK"));
        assert!(html.contains("Gulkana, AK"));
        assert!(html.contains("1 pre-sign revision(s)"));
        assert!(html.contains("72.0→74.0"));
        assert!(!html.contains("<script>bad</script>"));
        assert!(html.contains("&lt;script&gt;bad&lt;/script&gt;"));
        assert!(!html.contains("onclick"));
    }
}
