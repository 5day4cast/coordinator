//! UX Funnel, Client Friction & Stuck Sessions Andon board shown by default on
//! `/admin/visitors` before a specific visitor lookup is entered.

use maud::{html, Markup};
use time::{macros::format_description, OffsetDateTime};

use crate::{
    domain::admin_ux::{UxReport, UxWindow},
    infra::visitor_logs::{FrictionReport, SearchError, VisitorLogs, Window},
    templates::{
        admin::andon::{
            andon_strip, flow_line, pareto_bar, pct_text, status_chip, AndonLamp, AndonLevel,
            FlowStage,
        },
        format::thousands,
    },
};

fn utc_compact(at: OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default()
}

fn utc_ns(ns: i64) -> String {
    let Ok(at) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ns)) else {
        return "?".into();
    };
    utc_compact(at)
}

fn loki_window_for(w: UxWindow) -> Window {
    match w {
        UxWindow::Hour => Window::Hour,
        UxWindow::SixHours => Window::SixHours,
        UxWindow::Day => Window::Day,
        UxWindow::Week | UxWindow::Month => Window::Week,
    }
}

/// Render the UX & Funnel Andon overview below the visitor lookup form.
pub fn ux_overview(report: &UxReport, logs: &VisitorLogs, synthetic: bool) -> Markup {
    let login_start = report.mark("login_start");
    let login_ok = report.mark("login_ok");
    let login_fail = report.mark("login_fail");
    let session_restored = report.mark("session_restored");

    let signup_start = report.mark("signup_start");
    let signup_val_fail = report.mark("signup_validation_fail");
    let signup_step1_ok = report.mark("signup_step1_ok");
    let signup_ok = report.mark("signup_ok");
    let signup_fail = report.mark("signup_fail");

    let picks_incomplete = report.mark("picks_incomplete");
    let entry_auth_gate = report.mark("entry_auth_gate");
    let entry_start = report.mark("entry_start");
    let pay_shown = report.mark("pay_shown");
    let pay_copy = report.mark("pay_copy");
    let pay_closed = report.mark("pay_closed_unpaid");
    let pay_reopen = report.mark("pay_reopen");
    let pay_ok = report.mark("pay_ok");
    let pay_expired = report.mark("pay_expired");
    let pay_fail = report.mark("pay_fail");
    let entry_done = report.mark("entry_done");
    let entry_fail = report.mark("entry_fail");

    let satchel_handoff = report.mark("satchel_handoff");
    let satchel_blocked = report.mark("satchel_popup_blocked");
    let satchel_fail = report.mark("satchel_fail");

    let payout_open = report.mark("payout_modal_open");
    let payout_submit = report.mark("payout_submit");
    let payout_ok = report.mark("payout_ok");
    let payout_fail = report.mark("payout_fail");
    let ln_addr_ok = report.mark("ln_address_ok");
    let ln_addr_fail = report.mark("ln_address_fail");

    // 1. 3-second Andon Strip
    let traffic_lamp = if !report.telemetry_enabled {
        AndonLamp {
            title: "Browser Telemetry".into(),
            level: AndonLevel::Unknown,
            status_text: Some("Off".into()),
            value: "Disabled".into(),
            detail: "Enable [telemetry] enabled = true (COORDINATOR_TELEMETRY_ENABLED=true) to capture real UX funnels.".into(),
            target: Some("Telemetry enabled".into()),
            link: None,
        }
    } else {
        AndonLamp {
            title: "Real Page Views".into(),
            level: AndonLevel::Ok,
            status_text: None,
            value: thousands(report.page_views_total),
            detail: format!(
                "{} game views · {} restored sessions · {} slow pages",
                thousands(report.game_page_views),
                thousands(session_restored),
                thousands(report.slow_pages_total)
            ),
            target: Some("<400ms TTFB · <2.5s LCP".into()),
            link: Some(("Slow routes & pages".into(), "#ux-pareto".into())),
        }
    };

    let auth_starts = report.auth_starts();
    let auth_oks = report.auth_oks();
    let auth_fails = report.auth_fails();
    let auth_rate = if auth_starts > 0 {
        Some((auth_oks as f64 / auth_starts as f64) * 100.0)
    } else {
        None
    };
    let auth_level = match (report.telemetry_enabled, auth_starts, auth_rate) {
        (false, _, _) => AndonLevel::Unknown,
        (_, n, Some(r)) if n >= 5 && r < 50.0 => AndonLevel::Action,
        (_, n, Some(r)) if n >= 5 && r < 80.0 => AndonLevel::Watch,
        (_, 0, _) if auth_fails > 0 => AndonLevel::Watch,
        _ => AndonLevel::Ok,
    };
    let auth_lamp = AndonLamp {
        title: "Auth & Signup".into(),
        level: auth_level,
        status_text: None,
        value: pct_text(auth_oks, auth_starts),
        detail: format!(
            "{} ok / {} starts · {} fails · {} Satchel popup blocks",
            thousands(auth_oks),
            thousands(auth_starts),
            thousands(auth_fails),
            thousands(satchel_blocked)
        ),
        target: Some("≥80% start → ok".into()),
        link: Some(("Onboarding funnel".into(), "#ux-funnels".into())),
    };

    let pay_conv = if pay_shown > 0 {
        Some((entry_done as f64 / pay_shown as f64) * 100.0)
    } else {
        None
    };
    let entry_level = match (report.telemetry_enabled, pay_shown, pay_conv) {
        (false, _, _) => AndonLevel::Unknown,
        (_, _, _) if pay_ok > entry_done && (pay_ok - entry_done) >= 2 => AndonLevel::Action,
        (_, n, Some(r)) if n >= 5 && r < 50.0 => AndonLevel::Action,
        (_, n, Some(r)) if n >= 5 && r < 75.0 => AndonLevel::Watch,
        (_, _, _) if entry_fail > 0 => AndonLevel::Watch,
        _ => AndonLevel::Ok,
    };
    let entry_lamp = AndonLamp {
        title: "Entry & Pay UX".into(),
        level: entry_level,
        status_text: None,
        value: pct_text(entry_done, pay_shown),
        detail: format!(
            "{} pay shown → {} paid → {} entered · {} incomplete picks · {} entry fails",
            thousands(pay_shown),
            thousands(pay_ok),
            thousands(entry_done),
            thousands(picks_incomplete),
            thousands(entry_fail)
        ),
        target: Some("≥75% pay modal → entry · 0 paid drop".into()),
        link: Some(("Payments DB board".into(), "/admin/payments".into())),
    };

    let friction_level = if !report.telemetry_enabled {
        AndonLevel::Unknown
    } else if report.js_errors_total > 0 || report.htmx_5xx_total > 0 {
        AndonLevel::Action
    } else if report.htmx_errors_total > 0 || report.slow_htmx_total > 0 {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    };
    let friction_lamp = AndonLamp {
        title: "Client Friction".into(),
        level: friction_level,
        status_text: None,
        value: if report.js_errors_total > 0 || report.htmx_5xx_total > 0 {
            format!(
                "{} JS · {} 5xx",
                thousands(report.js_errors_total),
                thousands(report.htmx_5xx_total)
            )
        } else {
            "Clean".into()
        },
        detail: format!(
            "{} HTMX 4xx/5xx · {} slow HTMX (>400ms) · {} slow pages",
            thousands(report.htmx_errors_total),
            thousands(report.slow_htmx_total),
            thousands(report.slow_pages_total)
        ),
        target: Some("0 JS errors · 0 HTMX 5xx".into()),
        link: Some(("Error Pareto".into(), "#ux-pareto".into())),
    };

    // 2. Onboarding Assembly Line
    let auth_stages = vec![
        FlowStage {
            label: "Login Start".into(),
            count: thousands(login_start),
            meta: format!("{} silent restores", thousands(session_restored)),
            level: AndonLevel::Ok,
            exit_note: (login_fail > 0).then(|| {
                (
                    AndonLevel::Watch,
                    format!("↳ {} login fails", thousands(login_fail)),
                )
            }),
        },
        FlowStage {
            label: "Login OK".into(),
            count: thousands(login_ok),
            meta: format!("{} of starts", pct_text(login_ok, login_start)),
            level: if login_fail > 0 && login_ok < login_start {
                AndonLevel::Watch
            } else {
                AndonLevel::Ok
            },
            exit_note: None,
        },
        FlowStage {
            label: "Signup Start".into(),
            count: thousands(signup_start),
            meta: format!("{} step-1 ok", thousands(signup_step1_ok)),
            level: if signup_val_fail > 0 {
                AndonLevel::Watch
            } else {
                AndonLevel::Ok
            },
            exit_note: (signup_val_fail > 0).then(|| {
                (
                    AndonLevel::Watch,
                    format!("↳ {} validation bounces", thousands(signup_val_fail)),
                )
            }),
        },
        FlowStage {
            label: "Signup OK".into(),
            count: thousands(signup_ok),
            meta: format!("{} of starts", pct_text(signup_ok, signup_start)),
            level: if signup_fail > 0 {
                AndonLevel::Action
            } else {
                AndonLevel::Ok
            },
            exit_note: (signup_fail > 0 || satchel_blocked > 0).then(|| {
                let lvl = if signup_fail > 0 {
                    AndonLevel::Action
                } else {
                    AndonLevel::Watch
                };
                (
                    lvl,
                    format!(
                        "↳ {} fails · {} Satchel popups blocked",
                        thousands(signup_fail),
                        thousands(satchel_blocked)
                    ),
                )
            }),
        },
    ];

    // 3. Entry & Pay Assembly Line
    let entry_stages = vec![
        FlowStage {
            label: "1. Game Views".into(),
            count: thousands(report.game_page_views),
            meta: "Contest detail loads".into(),
            level: AndonLevel::Ok,
            exit_note: (picks_incomplete > 0 || entry_auth_gate > 0).then(|| {
                (
                    AndonLevel::Watch,
                    format!(
                        "↳ {} incomplete picks · {} hit login gate",
                        thousands(picks_incomplete),
                        thousands(entry_auth_gate)
                    ),
                )
            }),
        },
        FlowStage {
            label: "2. Entry Start".into(),
            count: thousands(entry_start),
            meta: format!(
                "{} of game views",
                pct_text(entry_start, report.game_page_views)
            ),
            level: AndonLevel::Ok,
            exit_note: None,
        },
        FlowStage {
            label: "3. Pay Shown".into(),
            count: thousands(pay_shown),
            meta: format!(
                "{} copied · {} reopened · {} Satchel",
                thousands(pay_copy),
                thousands(pay_reopen),
                thousands(satchel_handoff)
            ),
            level: if pay_fail > 0 || satchel_fail > 0 {
                AndonLevel::Action
            } else if pay_closed > 0 || pay_expired > 0 {
                AndonLevel::Watch
            } else {
                AndonLevel::Ok
            },
            exit_note: (pay_closed > 0 || pay_expired > 0 || pay_fail > 0).then(|| {
                let lvl = if pay_fail > 0 {
                    AndonLevel::Action
                } else {
                    AndonLevel::Watch
                };
                (
                    lvl,
                    format!(
                        "↳ {} closed unpaid · {} expired · {} failed",
                        thousands(pay_closed),
                        thousands(pay_expired),
                        thousands(pay_fail)
                    ),
                )
            }),
        },
        FlowStage {
            label: "4. Paid (UI)".into(),
            count: thousands(pay_ok),
            meta: format!("{} of pay shown", pct_text(pay_ok, pay_shown)),
            level: AndonLevel::Ok,
            exit_note: None,
        },
        FlowStage {
            label: "5. Entry Done".into(),
            count: thousands(entry_done),
            meta: format!("{} of paid", pct_text(entry_done, pay_ok)),
            level: if entry_fail > 0 || pay_ok > entry_done {
                AndonLevel::Action
            } else {
                AndonLevel::Ok
            },
            exit_note: (entry_fail > 0).then(|| {
                (
                    AndonLevel::Action,
                    format!("↳ {} entry submission fails", thousands(entry_fail)),
                )
            }),
        },
    ];

    let loki_win = loki_window_for(report.window);
    let synth_param = if synthetic { "&synth=1" } else { "" };

    html! {
        section id="ux-overview" {
            nav.window-bar aria-label="UX window" {
                @for w in UxWindow::ALL {
                    a.window-pill href=(format!("/admin/visitors?ux_window={}{}", w.as_str(), synth_param))
                        aria-current=[(w == report.window).then_some("page")] {
                        (w.label())
                    }
                }
                span.note { "Anonymous real-user rollups (synthetic traffic excluded) · updated " (utc_compact(report.generated_at)) }
            }

            (andon_strip("Site UX and friction", &[traffic_lamp, auth_lamp, entry_lamp, friction_lamp]))

            section id="ux-funnels" {
                h2 { "Entry & payment UI line (" (report.window.label()) ")" }
                p.note { "Where players drop off or bounce before money ever hits the database." }
                (flow_line("Entry and payment UX line", &entry_stages))

                h2 { "Onboarding & account UI line" }
                (flow_line("Auth and signup UX line", &auth_stages))

                @if payout_open > 0 || payout_submit > 0 || ln_addr_ok > 0 || ln_addr_fail > 0 || satchel_fail > 0 {
                    div.metric-grid {
                        article.metric {
                            span { "Manual payout modal" }
                            strong { (payout_ok) " / " (payout_submit) " ok" }
                            p.note { (payout_open) " opened · " (payout_fail) " failed" }
                        }
                        article.metric {
                            span { "Lightning Address saves" }
                            strong { (ln_addr_ok) " ok · " (ln_addr_fail) " fail" }
                            p.note { "Payouts profile settings" }
                        }
                        article.metric {
                            span { "Satchel handoffs" }
                            strong { (satchel_handoff) " ok" }
                            p.note { (satchel_blocked) " popup blocked · " (satchel_fail) " failed" }
                        }
                    }
                }
            }

            // Pareto defect tables
            div id="ux-pareto" class="split-grid" {
                section.panel-card {
                    h2 { "JS error Pareto" }
                    p.note { "Top client exceptions across real browser sessions." }
                    @if report.js_error_pareto.is_empty() {
                        p.note { "No JavaScript errors recorded in this window." }
                    } @else {
                        div.scroll { table.ops-table {
                            thead { tr { th { "Error signature" } th { "Share" } } }
                            tbody {
                                @for row in &report.js_error_pareto {
                                    tr {
                                        td { code { (row.key) } }
                                        td { (pareto_bar(row.count, row.share_pct, AndonLevel::Action)) }
                                    }
                                }
                            }
                        } }
                    }
                }

                section.panel-card {
                    h2 { "HTMX failures & slow calls" }
                    p.note { "Failed (4xx/5xx/network 0) and slow (>400ms) browser HTMX requests." }
                    @if report.htmx_error_pareto.is_empty() && report.slow_htmx_pareto.is_empty() && report.slow_pages_pareto.is_empty() {
                        p.note { "No failed or slow HTMX/page requests recorded in this window." }
                    } @else {
                        @if !report.htmx_error_pareto.is_empty() {
                            h3 { "Failed HTMX requests" }
                            div.scroll { table.ops-table {
                                thead { tr { th { "Request -> status" } th { "Share" } } }
                                tbody {
                                    @for row in &report.htmx_error_pareto {
                                        tr {
                                            td { code { (row.key) } }
                                            td { (pareto_bar(row.count, row.share_pct, AndonLevel::Action)) }
                                        }
                                    }
                                }
                            } }
                        }
                        @if !report.slow_htmx_pareto.is_empty() {
                            h3 { "Slow HTMX requests (>400ms)" }
                            div.scroll { table.ops-table {
                                thead { tr { th { "Request" } th { "Share" } } }
                                tbody {
                                    @for row in &report.slow_htmx_pareto {
                                        tr {
                                            td { code { (row.key) } }
                                            td { (pareto_bar(row.count, row.share_pct, AndonLevel::Watch)) }
                                        }
                                    }
                                }
                            } }
                        }
                        @if !report.slow_pages_pareto.is_empty() {
                            h3 { "Slow pages (TTFB >400ms / LCP >2.5s / INP >200ms)" }
                            div.scroll { table.ops-table {
                                thead { tr { th { "Page" } th { "Share" } } }
                                tbody {
                                    @for row in &report.slow_pages_pareto {
                                        tr {
                                            td { code { (row.key) } }
                                            td { (pareto_bar(row.count, row.share_pct, AndonLevel::Watch)) }
                                        }
                                    }
                                }
                            } }
                        }
                    }
                }
            }

            // Recent stuck / errored real sessions from Loki (async fragment, 1-click Gemba)
            @if logs.configured() {
                section id="ux-friction-sessions"
                    hx-get=(format!("/admin/visitors/friction?window={}{}", loki_win.as_str(), synth_param))
                    hx-trigger="load" hx-swap="outerHTML" aria-busy="true" {
                    h2 { "Recent stuck or errored sessions (Loki)" }
                    p.note { "Scanning recent browser sessions for errors and drop-offs…" }
                }
            } @else {
                section.panel-card {
                    h2 { "Per-session drill-down" }
                    p.note { "Aggregate funnels and error counts above are read directly from SQLite. Configure " code { "COORDINATOR_LOGS_URL" } " to list recent stuck sessions with full per-tab timelines." }
                }
            }
        }
    }
}

/// Render the HTMX fragment for `/admin/visitors/friction`.
pub fn friction_sessions_fragment(
    result: Result<&FrictionReport, &SearchError>,
    window: Window,
) -> Markup {
    html! {
        section id="ux-friction-sessions" class="panel-card" {
            div.andon-board-head {
                h2 { "Recent stuck or errored sessions (" (window.as_str()) ")" }
                @match result {
                    Ok(report) if report.sessions.is_empty() => (status_chip(AndonLevel::Ok, Some("None found"))),
                    Ok(report) => (status_chip(AndonLevel::Action, Some(&format!("{} sessions", report.sessions.len())))),
                    Err(_) => (status_chip(AndonLevel::Unknown, Some("Unavailable"))),
                }
            }
            @match result {
                Ok(report) => {
                    p.note {
                        "Scanned " (report.total_sessions_scanned) " sessions in " (report.took.as_millis()) " ms. Click any session to open its full timeline."
                    }
                    @if report.truncated {
                        p.notice { "Loki returned the line limit (2000); oldest sessions in this window are omitted." }
                    }
                    @if report.sessions.is_empty() {
                        p.note { "No real sessions hit JS errors, HTMX failures, or mid-flow drop-offs in this window." }
                    } @else {
                        div.scroll { table.ops-table {
                            thead { tr {
                                th { "Session" }
                                th { "Last seen (UTC)" }
                                th { "Errors" }
                                th { "Friction signals" }
                                th { "Milestones seen" }
                                th { "Gemba" }
                            } }
                            tbody {
                                @for s in &report.sessions {
                                    tr {
                                        td { code { (s.sid) } }
                                        td.num { (utc_ns(s.last_ns)) }
                                        td.num {
                                            @if s.js_errors + s.htmx_errors > 0 {
                                                strong.attention { (s.js_errors) " JS · " (s.htmx_errors) " HTMX" }
                                            } @else { "0" }
                                        }
                                        td { (s.reasons.join(" · ")) }
                                        td { @for (i, m) in s.marks.iter().enumerate() { @if i > 0 { " → " } code { (m) } } }
                                        td { a href=(format!("/admin/visitors?sid={}&window={}", s.sid, window.as_str())) { "Open timeline →" } }
                                    }
                                }
                            }
                        } }
                    }
                }
                Err(SearchError::NotConfigured) => p.note { "Visitor logs are not configured." },
                Err(SearchError::TimedOut) => p.notice { "Loki did not answer within 4 seconds." },
                Err(SearchError::Failed(reason)) => p.notice { "Could not read recent sessions: " (reason.chars().take(160).collect::<String>()) },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::LogsSettings, domain::admin_ux::UxBucket, infra::visitor_logs::FrictionSession,
    };
    use std::collections::BTreeMap;

    #[test]
    fn ux_overview_renders_funnels_pareto_and_escapes_errors() {
        let now = OffsetDateTime::now_utc();
        let report = UxReport {
            window: UxWindow::Day,
            generated_at: now,
            telemetry_enabled: true,
            page_views_total: 120,
            game_page_views: 45,
            top_pages: vec![],
            marks: BTreeMap::from([
                ("login_start".into(), 10),
                ("login_ok".into(), 9),
                ("login_fail".into(), 1),
                ("signup_start".into(), 8),
                ("signup_ok".into(), 6),
                ("signup_fail".into(), 2),
                ("picks_incomplete".into(), 4),
                ("entry_start".into(), 20),
                ("pay_shown".into(), 18),
                ("pay_closed_unpaid".into(), 3),
                ("pay_ok".into(), 14),
                ("entry_done".into(), 14),
            ]),
            js_errors_total: 2,
            js_error_pareto: vec![UxBucket {
                key: "entry_form.js:42 · <script>oops</script>".into(),
                count: 2,
                share_pct: 100.0,
            }],
            htmx_errors_total: 1,
            htmx_5xx_total: 1,
            htmx_error_pareto: vec![UxBucket {
                key: "POST /api/v1/tickets -> 503".into(),
                count: 1,
                share_pct: 100.0,
            }],
            slow_htmx_total: 0,
            slow_htmx_pareto: vec![],
            slow_pages_total: 0,
            slow_pages_pareto: vec![],
        };
        let logs = VisitorLogs::from_settings(&LogsSettings::default());
        let html = ux_overview(&report, &logs, false).into_string();
        assert!(html.contains("Entry &amp; payment UI line"));
        assert!(html.contains("4 incomplete picks"));
        assert!(html.contains("3 closed unpaid"));
        assert!(html.contains("&lt;script&gt;oops&lt;/script&gt;"));
        assert!(!html.contains("<script>oops</script>"));
        assert!(!html.contains("onclick"));

        let friction = FrictionReport {
            total_sessions_scanned: 5,
            sessions: vec![FrictionSession {
                sid: "Xq3vT9mPa1Lw0Zb8Yc7Rkd".into(),
                first_ns: 1_791_398_962_000_000_000,
                last_ns: 1_791_398_999_000_000_000,
                js_errors: 1,
                htmx_errors: 0,
                marks: vec!["pay_shown".into(), "pay_closed_unpaid".into()],
                reasons: vec![
                    "1 JS error(s)".into(),
                    "Opened payment modal without paying".into(),
                ],
            }],
            truncated: false,
            took: std::time::Duration::from_millis(42),
        };
        let frag = friction_sessions_fragment(Ok(&friction), Window::Day).into_string();
        assert!(frag.contains("/admin/visitors?sid=Xq3vT9mPa1Lw0Zb8Yc7Rkd&amp;window=24h"));
        assert!(frag.contains("Opened payment modal without paying"));
    }
}
