//! Operator Payments & Refunds Andon board (`/admin/payments`).
//!
//! Structured by Japanese visual-management principles:
//! 1. 3-second Andon strip (Standard vs Actual)
//! 2. Stop-the-line exceptions floated to the top with 1-click *Gemba* links
//! 3. Money-In assembly line & Refund Kanban pipeline
//! 4. Refund error Pareto & recent refund activity

use maud::{html, Markup};
use time::macros::format_description;

use crate::{
    domain::admin_payments::{
        LatencySummary, PaymentException, PaymentExceptionKind, PaymentsReport, PaymentsWindow,
    },
    templates::{
        admin::andon::{
            andon_strip, duration_secs, flow_line, pareto_bar, pct_text, segmented_bar,
            status_chip, AndonLamp, AndonLevel, BarSegment, FlowStage,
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

fn latency_text(summary: &LatencySummary) -> String {
    match (summary.p50_secs, summary.p95_secs) {
        (Some(p50), Some(p95)) => format!(
            "p50 {} · p95 {} (n={})",
            duration_secs(p50),
            duration_secs(p95),
            summary.count
        ),
        _ => "No samples yet".to_owned(),
    }
}

fn payment_handoff_issues(exceptions: &[PaymentException]) -> usize {
    exceptions
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                PaymentExceptionKind::PaidWithoutEntry | PaymentExceptionKind::PaidWithoutEscrow
            )
        })
        .count()
}

fn refund_action_issues(exceptions: &[PaymentException]) -> usize {
    exceptions
        .iter()
        .filter(|e| {
            e.is_action
                && matches!(
                    e.kind,
                    PaymentExceptionKind::RefundError
                        | PaymentExceptionKind::RefundMissingRegistration
                        | PaymentExceptionKind::RefundOverdue
                        | PaymentExceptionKind::HeldInvoiceUnreleased
                )
        })
        .count()
}

/// Render `/admin/payments`.
pub fn payments_page(report: &PaymentsReport) -> Markup {
    let funnel = &report.funnel;
    let refunds = &report.refunds;
    let action_count = report.action_count();
    let watch_count = report.watch_count();
    let handoff_issues = payment_handoff_issues(&report.exceptions);
    let refund_actions = refund_action_issues(&report.exceptions);

    // 1. Andon Lamps (3-second status scan)
    let rails_lamp = if report.arkade_unavailable {
        AndonLamp {
            title: "Payment Rails".into(),
            level: AndonLevel::Action,
            status_text: Some("Paused".into()),
            value: "Arkade paused".into(),
            detail: "New Arkade entries are paused after recent batch failures.".into(),
            target: Some("Entries open".into()),
            link: Some(("Check services & wallets".into(), "/admin/services".into())),
        }
    } else {
        AndonLamp {
            title: "Payment Rails".into(),
            level: AndonLevel::Ok,
            status_text: None,
            value: "Accepting entries".into(),
            detail: format!(
                "{} paid in {} ({})",
                thousands(funnel.paid),
                report.window.as_str(),
                sats(funnel.total_paid_sats)
            ),
            target: Some("Arkade & LN open".into()),
            link: Some(("Node & wallets".into(), "/admin/wallet".into())),
        }
    };

    let expiry_pct = funnel.expiry_rate_pct();
    let checkout_level = match (funnel.resolved_checkouts(), expiry_pct) {
        (n, Some(pct)) if n >= 5 && pct >= 50.0 => AndonLevel::Action,
        (n, Some(pct)) if n >= 5 && pct >= 25.0 => AndonLevel::Watch,
        _ => AndonLevel::Ok,
    };
    let checkout_lamp = AndonLamp {
        title: "Checkout Conversion".into(),
        level: checkout_level,
        status_text: None,
        value: pct_text(funnel.paid, funnel.resolved_checkouts()),
        detail: format!(
            "{} paid · {} expired unpaid · {} in checkout",
            thousands(funnel.paid),
            thousands(funnel.expired_unpaid),
            thousands(funnel.active_reserved)
        ),
        target: Some("<25% invoice expiry".into()),
        link: Some(("Check UX funnel".into(), "/admin/visitors".into())),
    };

    let handoff_level = if handoff_issues > 0 {
        AndonLevel::Action
    } else {
        AndonLevel::Ok
    };
    let handoff_lamp = AndonLamp {
        title: "Pay → Entry Handoff".into(),
        level: handoff_level,
        status_text: None,
        value: if handoff_issues > 0 {
            format!("{handoff_issues} stuck")
        } else {
            pct_text(funnel.entry_used, funnel.paid)
        },
        detail: format!(
            "{} entries used · {} escrows funded · reserve→pay {}",
            thousands(funnel.entry_used),
            thousands(funnel.escrow_funded),
            funnel
                .reserved_to_paid
                .p50_secs
                .map(duration_secs)
                .unwrap_or_else(|| "–".into())
        ),
        target: Some("0 paid without entry >5m".into()),
        link: Some(("Trace customer funds".into(), "/admin/funds".into())),
    };

    let refund_level = if refund_actions > 0 {
        AndonLevel::Action
    } else if refunds.reminted_active > 0 || refunds.written_off_in_window > 0 || watch_count > 0 {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    };
    let refund_lamp = AndonLamp {
        title: "Refund Line".into(),
        level: refund_level,
        status_text: None,
        value: if refund_actions > 0 {
            format!("{refund_actions} need action")
        } else {
            format!("{} completed", thousands(refunds.completed_in_window()))
        },
        detail: format!(
            "{} timelocked · {} in progress · {} errors · {} written off",
            thousands(refunds.timelocked),
            thousands(refunds.active_in_flight() + refunds.ready_unstarted),
            thousands(refunds.active_errors),
            thousands(refunds.written_off_total)
        ),
        target: Some("0 refund errors or overdue".into()),
        link: Some(("Exceptions below".into(), "#payment-exceptions".into())),
    };

    // 2. Money-In Assembly Line
    let money_in_stages = vec![
        FlowStage {
            label: "1. Reserved".into(),
            count: thousands(funnel.reserved),
            meta: format!("{} active now", thousands(funnel.active_reserved)),
            level: checkout_level,
            exit_note: (funnel.expired_unpaid > 0).then(|| {
                (
                    checkout_level,
                    format!(
                        "↳ {} expired unpaid ({})",
                        thousands(funnel.expired_unpaid),
                        pct_text(funnel.expired_unpaid, funnel.resolved_checkouts())
                    ),
                )
            }),
        },
        FlowStage {
            label: "2. Paid (LN)".into(),
            count: thousands(funnel.paid),
            meta: format!(
                "{} · {}",
                sats(funnel.total_paid_sats),
                latency_text(&funnel.reserved_to_paid)
            ),
            level: if funnel.paid > 0 {
                AndonLevel::Ok
            } else {
                AndonLevel::Unknown
            },
            exit_note: (funnel.hold_released > 0).then(|| {
                (
                    AndonLevel::Watch,
                    format!("↳ {} LN holds released", thousands(funnel.hold_released)),
                )
            }),
        },
        FlowStage {
            label: "3. Escrow Funded".into(),
            count: thousands(funnel.escrow_funded),
            meta: format!(
                "{} of paid · {}",
                pct_text(funnel.escrow_funded, funnel.paid),
                latency_text(&funnel.paid_to_funded)
            ),
            level: if report
                .exceptions
                .iter()
                .any(|e| e.kind == PaymentExceptionKind::PaidWithoutEscrow)
            {
                AndonLevel::Action
            } else {
                AndonLevel::Ok
            },
            exit_note: None,
        },
        FlowStage {
            label: "4. Entry Used".into(),
            count: thousands(funnel.entry_used),
            meta: format!("{} of paid", pct_text(funnel.entry_used, funnel.paid)),
            level: handoff_level,
            exit_note: (handoff_issues > 0).then(|| {
                (
                    AndonLevel::Action,
                    format!("↳ {handoff_issues} paid without finished handoff"),
                )
            }),
        },
    ];

    // 3. Refund Kanban Line (global active WIP + windowed completions)
    let refund_stages = vec![
        FlowStage {
            label: "1. Timelocked".into(),
            count: thousands(refunds.timelocked),
            meta: match refunds.earliest_opens_at {
                Some(at) => format!(
                    "{} · next opens {}",
                    sats(refunds.timelocked_sats),
                    utc_compact(at)
                ),
                None => "Waiting on refund locktime".into(),
            },
            level: AndonLevel::Ok,
            exit_note: (refunds.missing_registration > 0).then(|| {
                (
                    AndonLevel::Action,
                    format!(
                        "↳ {} missing Keymeld registration",
                        thousands(refunds.missing_registration)
                    ),
                )
            }),
        },
        FlowStage {
            label: "2. Ready / Queued".into(),
            count: thousands(refunds.ready_unstarted),
            meta: sats(refunds.ready_unstarted_sats),
            level: if refunds.ready_unstarted > 0 {
                AndonLevel::Watch
            } else {
                AndonLevel::Ok
            },
            exit_note: (refunds.ln_hold_waiting > 0).then(|| {
                (
                    AndonLevel::Action,
                    format!(
                        "↳ {} held LN invoices unreleased",
                        thousands(refunds.ln_hold_waiting)
                    ),
                )
            }),
        },
        FlowStage {
            label: "3. Minted".into(),
            count: thousands(refunds.minted),
            meta: "Swap prepared".into(),
            level: if refunds.active_errors > 0 {
                AndonLevel::Action
            } else if refunds.reminted_active > 0 {
                AndonLevel::Watch
            } else {
                AndonLevel::Ok
            },
            exit_note: (refunds.reminted_active > 0).then(|| {
                (
                    AndonLevel::Watch,
                    format!("↳ {} recovery-reminted", thousands(refunds.reminted_active)),
                )
            }),
        },
        FlowStage {
            label: "4. Submitting / Sent".into(),
            count: thousands(refunds.submitting + refunds.submitted),
            meta: format!(
                "{} submitting · {} awaiting LN",
                thousands(refunds.submitting),
                thousands(refunds.submitted)
            ),
            level: if refunds.submitting + refunds.submitted > 0 && refunds.active_errors > 0 {
                AndonLevel::Action
            } else {
                AndonLevel::Ok
            },
            exit_note: (refunds.active_errors > 0).then(|| {
                (
                    AndonLevel::Action,
                    format!(
                        "↳ {} active refund errors",
                        thousands(refunds.active_errors)
                    ),
                )
            }),
        },
        FlowStage {
            label: format!("5. Returned ({})", report.window.as_str()),
            count: thousands(refunds.completed_in_window()),
            meta: format!(
                "{} Ark ({} paid · {} settled) · {} LN released",
                thousands(refunds.paid_in_window + refunds.settled_in_window),
                thousands(refunds.paid_in_window),
                thousands(refunds.settled_in_window),
                thousands(refunds.ln_released_in_window)
            ),
            level: AndonLevel::Ok,
            exit_note: (refunds.written_off_total > 0).then(|| {
                (
                    AndonLevel::Watch,
                    format!(
                        "↳ {} written off all-time ({})",
                        thousands(refunds.written_off_total),
                        sats(refunds.written_off_sats)
                    ),
                )
            }),
        },
    ];

    let board_level = if action_count > 0 {
        AndonLevel::Action
    } else if watch_count > 0 {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    };

    // Segmented checkout outcome bar
    let checkout_total = funnel.reserved.max(1) as f64;
    let paid_used_pct = (funnel.entry_used as f64 / checkout_total) * 100.0;
    let paid_other_pct =
        (funnel.paid.saturating_sub(funnel.entry_used) as f64 / checkout_total) * 100.0;
    let active_pct = (funnel.active_reserved as f64 / checkout_total) * 100.0;
    let expired_pct = (funnel.expired_unpaid as f64 / checkout_total) * 100.0;

    html! {
        main.admin-workspace {
            p.eyebrow { "Money flow · Andon" }
            h1 { "Payments & refunds" }
            p { "Can players pay cleanly, and do refunds return without getting stuck? Active exceptions always float to the top regardless of the time window." }

            nav.window-bar aria-label="Time window" {
                @for window in PaymentsWindow::ALL {
                    a.window-pill href=(format!("/admin/payments?window={}", window.as_str()))
                        aria-current=[(window == report.window).then_some("page")] {
                        (window.label())
                    }
                }
                span.note { "Updated " (utc_compact(report.generated_at)) }
            }

            (andon_strip("Payment and refund health", &[rails_lamp, checkout_lamp, handoff_lamp, refund_lamp]))

            section id="payment-exceptions" class=(format!("andon-board {}", board_level.class())) {
                div.andon-board-head {
                    h2 { "Stop-the-line exceptions" }
                    (status_chip(
                        board_level,
                        Some(&if action_count > 0 {
                            format!("{action_count} action · {watch_count} watch")
                        } else if watch_count > 0 {
                            format!("{watch_count} watch")
                        } else {
                            "All clear".into()
                        })
                    ))
                }
                @if report.exceptions.is_empty() {
                    p.note { "No stuck paid tickets, failing or overdue refunds, unregistered escrows, or unreleased held invoices." }
                } @else {
                    p.note { "Sorted by severity (Action first), then longest waiting. Click any ticket to inspect its full fund trace." }
                    div.scroll { table.ops-table {
                        thead { tr {
                            th { "Severity" }
                            th { "Issue" }
                            th { "Competition / Ticket" }
                            th { "Amount" }
                            th { "Age" }
                            th { "Detail" }
                            th { "Gemba" }
                        } }
                        tbody {
                            @for ex in &report.exceptions {
                                @let level = if ex.is_action { AndonLevel::Action } else { AndonLevel::Watch };
                                tr {
                                    td { (status_chip(level, None)) }
                                    td { strong { (ex.kind.label()) } br; span.note { (ex.stage) } }
                                    td {
                                        a href=(format!("/admin/operations/{}", ex.competition_id)) { (ex.locations) }
                                        br;
                                        code title=(ex.ticket_id) { "ticket …" (short_id(&ex.ticket_id)) }
                                    }
                                    td.num { @if let Some(amount) = ex.sats { (sats(amount)) } @else { "–" } }
                                    td.num { (duration_secs(ex.age_secs)) }
                                    td { (ex.detail) }
                                    td { a href=(format!("/admin/funds?q={}", ex.ticket_id)) { "Trace funds →" } }
                                }
                            }
                        }
                    } }
                }
            }

            h2 { "Money-in line (" (report.window.label()) ")" }
            p.note { "Every ticket that entered checkout in this window: invoice reservation → Lightning payment → Arkade escrow → submitted entry." }
            (flow_line("Money-in assembly line", &money_in_stages))
            @if funnel.reserved > 0 {
                div.panel-card {
                    strong { "Checkout resolution mix" }
                    " · "
                    span.note {
                        (thousands(funnel.entry_used)) " used (" (pct_text(funnel.entry_used, funnel.reserved)) "), "
                        (thousands(funnel.paid.saturating_sub(funnel.entry_used))) " paid other, "
                        (thousands(funnel.active_reserved)) " in checkout, "
                        (thousands(funnel.expired_unpaid)) " expired unpaid (" (pct_text(funnel.expired_unpaid, funnel.reserved)) ")"
                    }
                    (segmented_bar(
                        "Checkout resolution mix",
                        &[
                            BarSegment { class: "seg-ok", pct: paid_used_pct, title: format!("Entry used: {}", funnel.entry_used) },
                            BarSegment { class: "seg-muted", pct: paid_other_pct, title: format!("Paid without entry / refunded: {}", funnel.paid.saturating_sub(funnel.entry_used)) },
                            BarSegment { class: "seg-over", pct: active_pct, title: format!("In checkout: {}", funnel.active_reserved) },
                            BarSegment { class: "seg-warn", pct: expired_pct, title: format!("Expired unpaid: {}", funnel.expired_unpaid) },
                        ]
                    ))
                }
            }

            h2 { "Refund Kanban (active WIP global · completions " (report.window.as_str()) ")" }
            p.note {
                "Active refunds are shown across all competitions so stuck money is never hidden by a narrow window. "
                "Returned in " (report.window.as_str()) ": " strong { (sats(refunds.refunded_sats_in_window)) }
                " · fees " (sats(refunds.refund_fees_sats_in_window))
                @if let Some(drag) = refunds.fee_drag_pct() { " (" (format!("{drag:.2}%")) " fee drag)" }
                " · time to refund " (latency_text(&refunds.time_to_refund)) "."
            }
            (flow_line("Refund Kanban pipeline", &refund_stages))

            div.split-grid {
                section.panel-card {
                    h2 { "Refund error Pareto" }
                    p.note { "Worst failure causes first (active errors plus errors updated in " (report.window.as_str()) ")." }
                    @if report.error_pareto.is_empty() {
                        p.note { "No refund errors recorded." }
                    } @else {
                        div.scroll { table.ops-table {
                            thead { tr { th { "Error reason" } th { "Share" } } }
                            tbody {
                                @for bucket in &report.error_pareto {
                                    tr {
                                        td { code { (bucket.reason) } }
                                        td { (pareto_bar(bucket.count, bucket.share_pct, AndonLevel::Action)) }
                                    }
                                }
                            }
                        } }
                    }
                }

                section.panel-card {
                    h2 { "Recent refund activity" }
                    p.note { "Newest 25 Arkade refund records across all competitions." }
                    @if report.recent_refunds.is_empty() {
                        p.note { "No Arkade refund records yet." }
                    } @else {
                        div.scroll { table.ops-table {
                            thead { tr {
                                th { "State" }
                                th { "Ticket" }
                                th { "Escrow / Fee" }
                                th { "Duration" }
                                th { "Updated" }
                            } }
                            tbody {
                                @for row in &report.recent_refunds {
                                    @let level = if row.error.is_some() && !matches!(row.state.as_str(), "paid" | "settled") {
                                        AndonLevel::Action
                                    } else if row.recovery_remints > 0 && !matches!(row.state.as_str(), "paid" | "settled") {
                                        AndonLevel::Watch
                                    } else if matches!(row.state.as_str(), "paid" | "settled") {
                                        AndonLevel::Ok
                                    } else {
                                        AndonLevel::Unknown
                                    };
                                    tr {
                                        td {
                                            (status_chip(level, Some(&row.state)))
                                            @if row.recovery_remints > 0 {
                                                br; span.note { (row.recovery_remints) " remints" }
                                            }
                                        }
                                        td {
                                            a href=(format!("/admin/funds?q={}", row.ticket_id)) { code { "…" (short_id(&row.ticket_id)) } }
                                            br; span.note { (row.locations) }
                                            @if let Some(err) = &row.error {
                                                br; span.attention { (err.chars().take(80).collect::<String>()) }
                                            }
                                        }
                                        td.num {
                                            @if let Some(escrow) = row.escrow_sats { (sats(escrow)) } @else { "–" }
                                            br; span.note { "fee " (sats(row.fee_sats)) }
                                        }
                                        td.num { (duration_secs(row.duration_secs)) }
                                        td.num { (utc_compact(row.updated_at)) }
                                    }
                                }
                            }
                        } }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::admin_payments::{
        ErrorBucket, PaymentFunnel, RefundActivityRow, RefundPipeline,
    };
    use time::OffsetDateTime;

    #[test]
    fn payments_page_renders_quiet_all_clear_and_loud_escaped_exceptions() {
        let now = OffsetDateTime::now_utc();
        let clean = PaymentsReport {
            window: PaymentsWindow::Week,
            generated_at: now,
            arkade_unavailable: false,
            funnel: PaymentFunnel {
                reserved: 10,
                paid: 9,
                expired_unpaid: 1,
                escrow_funded: 9,
                entry_used: 9,
                total_paid_sats: 45_000,
                ..Default::default()
            },
            refunds: RefundPipeline::default(),
            exceptions: vec![],
            error_pareto: vec![],
            recent_refunds: vec![],
        };
        let html = payments_page(&clean).into_string();
        assert!(html.contains("All clear"));
        assert!(html.contains("90.0%"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("<script"));

        let broken = PaymentsReport {
            arkade_unavailable: true,
            exceptions: vec![PaymentException {
                kind: PaymentExceptionKind::RefundError,
                is_action: true,
                ticket_id: "0199c1a2-0000-7000-8000-000000000001".into(),
                competition_id: "0199c1a2-0000-7000-8000-000000000002".into(),
                locations: "KDEN · KSEA".into(),
                sats: Some(5_200),
                age_secs: 1800,
                stage: "Refund minted".into(),
                detail: "<script>alert(1)</script> timeout".into(),
            }],
            error_pareto: vec![ErrorBucket {
                reason: "timeout".into(),
                count: 3,
                share_pct: 100.0,
            }],
            recent_refunds: vec![RefundActivityRow {
                ticket_id: "0199c1a2-0000-7000-8000-000000000001".into(),
                competition_id: "0199c1a2-0000-7000-8000-000000000002".into(),
                locations: "KDEN · KSEA".into(),
                state: "minted".into(),
                escrow_sats: Some(5_200),
                fee_sats: 20,
                recovery_remints: 2,
                error: Some("<b>bad</b>".into()),
                duration_secs: 900,
                updated_at: now,
            }],
            ..clean
        };
        let html = payments_page(&broken).into_string();
        assert!(html.contains("Arkade paused"));
        assert!(html.contains("1 action · 0 watch"));
        assert!(html.contains("/admin/funds?q=0199c1a2-0000-7000-8000-000000000001"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;b&gt;bad&lt;/b&gt;"));
    }
}
