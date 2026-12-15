//! Operator Game & Player Stats Andon board (`/admin/stats`).
//!
//! Answers:
//! - How often are players picking Over / Par (in range) / Under vs what actually lands?
//! - Do players tend toward a specific metric type or pick side?
//! - Is skill separating repeat players from luck?
//! - Are too many payout-deciding ties happening?

use maud::{html, Markup};
use time::macros::format_description;

use coordinator_core::admin_reports::stats::{
    RulesFilter, SideCounts, SkillVerdict, StatsReport, StatsWindow, MIN_REPEAT_GAMES,
};

use crate::{
    admin::andon::{
        andon_strip, pareto_bar, pct_text, segmented_bar, status_chip, AndonLamp, AndonLevel,
        BarSegment,
    },
    format::{sats, short_id, thousands},
};

fn utc_compact(at: time::OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default()
}

fn fmt_pct(value: f64) -> String {
    format!("{value:.1}%")
}

fn fmt_signed_sats(net: i64) -> String {
    if net > 0 {
        format!("+{}", sats(net as u64))
    } else if net < 0 {
        format!("-{}", sats(net.unsigned_abs()))
    } else {
        "0 sats".into()
    }
}

fn side_bar(label: &str, over_pct: f64, par_pct: f64, under_pct: f64) -> Markup {
    segmented_bar(
        label,
        &[
            BarSegment {
                class: "seg-over",
                pct: over_pct,
                title: format!("Over: {over_pct:.1}%"),
            },
            BarSegment {
                class: "seg-par",
                pct: par_pct,
                title: format!("Par (in range): {par_pct:.1}%"),
            },
            BarSegment {
                class: "seg-under",
                pct: under_pct,
                title: format!("Under: {under_pct:.1}%"),
            },
        ],
    )
}

fn side_counts_card(title: &str, counts: &SideCounts) -> Markup {
    let actual_total = counts.actual_total();
    html! {
        article.panel-card {
            h3 { (title) }
            @if counts.total() == 0 {
                p.note { "No paid picks in this slice yet." }
            } @else {
                p.note {
                    (thousands(counts.total())) " picks · "
                    strong { "Over " (fmt_pct(counts.over_pct())) } " · "
                    strong { "Par " (fmt_pct(counts.par_pct())) } " · "
                    strong { "Under " (fmt_pct(counts.under_pct())) }
                    @if let Some(hit) = counts.hit_rate_pct() {
                        " · hit rate " strong { (fmt_pct(hit)) }
                    }
                }
                (side_bar(
                    &format!("{title} player pick mix"),
                    counts.over_pct(),
                    counts.par_pct(),
                    counts.under_pct(),
                ))
                @if actual_total > 0 {
                    @let a_over = SideCounts::pct(counts.actual_over, actual_total);
                    @let a_par = SideCounts::pct(counts.actual_par, actual_total);
                    @let a_under = SideCounts::pct(counts.actual_under, actual_total);
                    p.note {
                        "Actual weather outcomes (" (thousands(actual_total)) " pairs): "
                        "Over " (fmt_pct(a_over)) " · Par " (fmt_pct(a_par)) " · Under " (fmt_pct(a_under))
                    }
                    (side_bar(
                        &format!("{title} actual outcome mix"),
                        a_over,
                        a_par,
                        a_under,
                    ))
                }
                div.scroll { table.ops-table {
                    thead { tr { th { "Side" } th { "Picked" } th { "Share" } th { "Hit rate" } } }
                    tbody {
                        tr {
                            td { "Over" }
                            td.num { (thousands(counts.over)) }
                            td.num { (fmt_pct(counts.over_pct())) }
                            td.num { (pct_text(counts.over_hits, counts.over_evaluated)) }
                        }
                        tr {
                            td { "Par (in range)" }
                            td.num { (thousands(counts.par)) }
                            td.num { (fmt_pct(counts.par_pct())) }
                            td.num { (pct_text(counts.par_hits, counts.par_evaluated)) }
                        }
                        tr {
                            td { "Under" }
                            td.num { (thousands(counts.under)) }
                            td.num { (fmt_pct(counts.under_pct())) }
                            td.num { (pct_text(counts.under_hits, counts.under_evaluated)) }
                        }
                    }
                } }
            }
        }
    }
}

/// Render `/admin/stats`.
pub fn stats_page(report: &StatsReport) -> Markup {
    let ties = &report.ties;
    let skill = &report.skill;
    let overall = &report.overall_picks;

    // 1. 3-second Andon Strip
    let tie_pct = ties.payout_tie_rate_pct();
    let tie_level = match (ties.scored_competitions, tie_pct) {
        (0, _) => AndonLevel::Unknown,
        (n, Some(pct)) if n >= 4 && pct >= 30.0 => AndonLevel::Action,
        (_, Some(pct)) if pct >= 15.0 => AndonLevel::Watch,
        _ => AndonLevel::Ok,
    };
    let tie_lamp = AndonLamp {
        title: "Tie Pressure".into(),
        level: tie_level,
        status_text: None,
        value: tie_pct.map(fmt_pct).unwrap_or_else(|| "Unknown".into()),
        detail: format!(
            "{}/{} scored games had a payout-deciding tie · {} tied-out entries · {} all-zero",
            ties.payout_deciding_tie_competitions,
            ties.scored_competitions,
            ties.tied_out_entries,
            ties.all_zero_refund_competitions
        ),
        target: Some("<15% payout-deciding ties".into()),
        link: Some(("Tie breakdown".into(), "#tie-analysis".into())),
    };

    let skew_pct = overall.max_side_pct();
    let skew_level = if overall.total() < 15 {
        AndonLevel::Unknown
    } else if skew_pct >= 60.0 {
        AndonLevel::Action
    } else if skew_pct >= 50.0 {
        AndonLevel::Watch
    } else {
        AndonLevel::Ok
    };
    let skew_lamp = AndonLamp {
        title: "Pick Balance".into(),
        level: skew_level,
        status_text: None,
        value: match overall.dominant_side() {
            Some((side, pct)) => format!("{side} {pct:.0}%"),
            None => "No picks".into(),
        },
        detail: format!(
            "Over {:.0}% · Par {:.0}% · Under {:.0}% ({} picks)",
            overall.over_pct(),
            overall.par_pct(),
            overall.under_pct(),
            thousands(report.total_picks)
        ),
        target: Some("No side >50%".into()),
        link: Some(("Pick tendencies".into(), "#pick-tendencies".into())),
    };

    let skill_level = match skill.verdict {
        SkillVerdict::SmallSample => AndonLevel::Unknown,
        SkillVerdict::SkillEmerging => AndonLevel::Ok,
        SkillVerdict::BalancedOrFlat => AndonLevel::Watch,
    };
    let skill_lamp = AndonLamp {
        title: "Skill Signal".into(),
        level: skill_level,
        status_text: Some(skill.verdict.label().into()),
        value: match (
            skill.top_quartile_accuracy_pct,
            skill.bottom_quartile_accuracy_pct,
        ) {
            (Some(top), Some(bot)) => format!("+{:.1}pp spread", top - bot),
            _ => format!("{} repeat players", skill.repeat_players),
        },
        detail: match (skill.top_quartile_accuracy_pct, skill.field_accuracy_pct) {
            (Some(top), Some(field)) => format!(
                "Top quartile {:.1}% vs field {:.1}% ({} repeat ≥{} games)",
                top, field, skill.repeat_players, MIN_REPEAT_GAMES
            ),
            (_, Some(field)) => format!(
                "Field accuracy {:.1}% · need ≥4 players with ≥{} scored games",
                field, MIN_REPEAT_GAMES
            ),
            _ => format!(
                "Need ≥4 repeat players with ≥{} scored games.",
                MIN_REPEAT_GAMES
            ),
        },
        target: Some("Top quartile beats field".into()),
        link: Some(("Player leaderboard".into(), "#player-skill".into())),
    };

    let participation_lamp = AndonLamp {
        title: "Active Cohort".into(),
        level: if report.total_entries > 0 {
            AndonLevel::Ok
        } else {
            AndonLevel::Unknown
        },
        status_text: None,
        value: format!("{} players", thousands(skill.unique_players as u64)),
        detail: format!(
            "{} paid entries · {} repeat players (≥{} scored)",
            thousands(report.total_entries),
            thousands(skill.repeat_players as u64),
            MIN_REPEAT_GAMES
        ),
        target: Some("Growing repeat play".into()),
        link: Some(("Competition scorecard".into(), "/admin/scorecard".into())),
    };

    let stats_url = |w: StatsWindow, r: RulesFilter| {
        format!("/admin/stats?window={}&rules={}", w.as_str(), r.as_str())
    };

    html! {
        main.admin-workspace {
            p.eyebrow { "Game balance · Mieruka" }
            h1 { "Game & player stats" }
            p { "How players pick Over / Par (in range) / Under, which weather types they favor, whether skill separates repeat players, and whether too many ties are deciding payouts." }

            nav.window-bar aria-label="Time window and scoring rules" {
                @for window in StatsWindow::ALL {
                    a.window-pill href=(stats_url(window, report.rules))
                        aria-current=[(window == report.window).then_some("page")] {
                        (window.label())
                    }
                }
                span.note { " · " }
                @for rule in RulesFilter::ALL {
                    a.window-pill href=(stats_url(report.window, rule))
                        aria-current=[(rule == report.rules).then_some("page")] {
                        (rule.label())
                    }
                }
                span.note { "Updated " (utc_compact(report.generated_at)) }
            }

            (andon_strip("Game balance and player skill", &[tie_lamp, skew_lamp, skill_lamp, participation_lamp]))

            @if ties.unsynced_settled_competitions > 0 {
                p.notice {
                    (ties.unsynced_settled_competitions) " settled competition(s) in this window do not yet have synced local oracle snapshots, so they are excluded from accuracy, tie, and skill metrics until background sync completes."
                }
            }

            // Section 1: Pick tendencies (Over / Par / Under + Metric Types)
            section id="pick-tendencies" {
                h2 { "Pick distribution vs. actual outcomes" }
                p.note {
                    "Bar legend: blue = Over, teal = Par (in range), amber = Under. Compare what players pick against what the weather actually did."
                }
                div.split-grid {
                    (side_counts_card("Overall picks", overall))
                    article.panel-card {
                        h3 { "Tendency by weather type" }
                        @if report.total_picks == 0 {
                            p.note { "No paid picks in this window yet." }
                        } @else {
                            div.scroll { table.ops-table {
                                thead { tr {
                                    th { "Metric" }
                                    th { "Pick share" }
                                    th { "Over / Par / Under mix" }
                                    th { "Player hit rate" }
                                } }
                                tbody {
                                    @for row in &report.by_metric {
                                        tr {
                                            td { strong { (row.label) } br; span.note { (thousands(row.counts.total())) " picks" } }
                                            td.num { (fmt_pct(row.share_of_all_picks_pct)) }
                                            td {
                                                (side_bar(
                                                    &format!("{} pick mix", row.label),
                                                    row.counts.over_pct(),
                                                    row.counts.par_pct(),
                                                    row.counts.under_pct(),
                                                ))
                                                span.note {
                                                    "O " (format!("{:.0}%", row.counts.over_pct()))
                                                    " · P " (format!("{:.0}%", row.counts.par_pct()))
                                                    " · U " (format!("{:.0}%", row.counts.under_pct()))
                                                }
                                            }
                                            td.num {
                                                (pct_text(row.counts.hits_total(), row.counts.evaluated_total()))
                                            }
                                        }
                                    }
                                }
                            } }
                        }
                    }
                }
                @if report.rules == RulesFilter::All && (report.showdown_picks.total() > 0 || report.lines_picks.total() > 0 || report.fixed_picks.total() > 0) {
                    div.split-grid {
                        @if report.showdown_picks.total() > 0 {
                            (side_counts_card("Showdown scoring", &report.showdown_picks))
                        }
                        (side_counts_card("Lines scoring", &report.lines_picks))
                        (side_counts_card("Fixed scoring", &report.fixed_picks))
                    }
                }
            }

            // Section 2: Tie Pressure
            section id="tie-analysis" class=(format!("andon-board {}", tie_level.class())) {
                div.andon-board-head {
                    h2 { "Tie pressure & payout tie-breakers" }
                    (status_chip(
                        tie_level,
                        Some(&match tie_pct {
                            Some(pct) => format!("{pct:.1}% payout-deciding"),
                            None => "No scored games".into(),
                        })
                    ))
                }
                p.note {
                    "Ties on base_score are broken by earliest entry_id (UUIDv7) — tied players do not split a place. "
                    "A payout-deciding tie means at least one player tied a paying score and won nothing solely on timestamp."
                }
                @if ties.scored_competitions == 0 {
                    p.note { "No scored competitions with synced snapshots in this window yet." }
                } @else {
                    div.metric-grid {
                        article.metric {
                            span { "Any tie in pool" }
                            strong { (pct_text(ties.any_tie_competitions, ties.scored_competitions)) }
                            p.note { (ties.any_tie_competitions) " of " (ties.scored_competitions) " scored games" }
                        }
                        article.metric {
                            span { "Payout-deciding ties" }
                            strong { (pct_text(ties.payout_deciding_tie_competitions, ties.scored_competitions)) }
                            p.note { (ties.tied_out_entries) " entry(s) lost money on tiebreaker" }
                        }
                        article.metric {
                            span { "1st-place ties" }
                            strong { (pct_text(ties.first_place_tie_competitions, ties.scored_competitions)) }
                            p.note { (ties.first_place_tie_competitions) " games tied at the top" }
                        }
                        article.metric {
                            span { "All-zero refund-all" }
                            strong { (ties.all_zero_refund_competitions) }
                            p.note { "Everyone scored 0 → pot refunded" }
                        }
                    }

                    @if !ties.by_format.is_empty() {
                        h3 { "Tie rate by game format (worst first)" }
                        div.scroll { table.ops-table {
                            thead { tr {
                                th { "Rules" }
                                th { "Picks / entry" }
                                th { "Pool size" }
                                th { "Games" }
                                th { "Any tie" }
                                th { "1st tie" }
                                th { "Payout-deciding rate" }
                            } }
                            tbody {
                                @for bucket in &ties.by_format {
                                    @let rate = bucket.payout_tie_rate_pct();
                                    @let lvl = if rate >= 30.0 && bucket.competitions >= 3 {
                                        AndonLevel::Action
                                    } else if rate >= 15.0 {
                                        AndonLevel::Watch
                                    } else {
                                        AndonLevel::Ok
                                    };
                                    tr {
                                        td { (bucket.rules_label) }
                                        td.num { (bucket.picks_per_entry) }
                                        td { (bucket.pool_bucket) }
                                        td.num { (bucket.competitions) }
                                        td.num { (bucket.any_tie) }
                                        td.num { (bucket.first_place_ties) }
                                        td { (pareto_bar(bucket.payout_deciding_ties, rate, lvl)) }
                                    }
                                }
                            }
                        } }
                    }

                    @if !ties.recent_payout_ties.is_empty() {
                        h3 { "Recent payout-deciding ties" }
                        div.scroll { table.ops-table {
                            thead { tr {
                                th { "Competition" }
                                th { "Format" }
                                th { "Cutoff score" }
                                th { "Tied at cutoff" }
                                th { "Tied out" }
                            } }
                            tbody {
                                @for ex in &ties.recent_payout_ties {
                                    tr {
                                        td {
                                            a href=(format!("/admin/operations/{}", ex.competition_id)) { (ex.locations) }
                                            br; span.note { (utc_compact(ex.created_at)) " · " code { "…" (short_id(&ex.competition_id.to_string())) } }
                                        }
                                        td { (ex.rules_label) " · " (ex.pool_size) " players · top " (ex.places_win) }
                                        td.num { (ex.cutoff_score) " pts" }
                                        td.num { (ex.tied_at_cutoff) }
                                        td.num { strong.attention { (ex.tied_out_count) } }
                                    }
                                }
                            }
                        } }
                    }
                }
            }

            // Section 3: Repeat Player Skill & Consistency
            section id="player-skill" class="panel-card" {
                div.andon-board-head {
                    h2 { "Repeat player skill (≥" (MIN_REPEAT_GAMES) " scored games)" }
                    (status_chip(skill_level, Some(skill.verdict.label())))
                }
                p.note {
                    "Ranked by average pool percentile (100% = top of pool, 50% = middle, pool-size independent). "
                    "Wins vs. expected compares actual money finishes against fair random odds given each game's pool size and paying places."
                }
                @if skill.leaderboard.is_empty() {
                    p.note {
                        "No player has ≥" (MIN_REPEAT_GAMES) " scored competitions with synced snapshots in this window yet (" (skill.unique_players) " total unique players seen)."
                    }
                } @else {
                    div.scroll { table.ops-table {
                        thead { tr {
                            th { "Player" }
                            th { "Scored" }
                            th { "Avg pool pct" }
                            th { "Pick accuracy" }
                            th { "Wins vs exp" }
                            th { "Pick style (O/P/U)" }
                            th { "Net sats" }
                        } }
                        tbody {
                            @for row in &skill.leaderboard {
                                @let wae = row.wins_above_expected();
                                @let net = row.net_sats();
                                tr {
                                    td {
                                        a href=(format!("/admin/visitors?user={}", row.pubkey)) { strong { (row.display_name) } }
                                        br; span.note { (row.entries_total) " total entries" }
                                    }
                                    td.num { (row.scored_entries) }
                                    td { (pareto_bar(row.avg_pool_percentile.round() as u64, row.avg_pool_percentile, if row.avg_pool_percentile >= 60.0 { AndonLevel::Ok } else { AndonLevel::Unknown })) }
                                    td.num {
                                        @if let Some(acc) = row.pick_accuracy_pct {
                                            strong { (fmt_pct(acc)) }
                                            br; span.note { (row.correct_picks) "/" (row.evaluated_picks) }
                                        } @else { "–" }
                                    }
                                    td.num {
                                        (row.wins) " / " (format!("{:.1}", row.expected_wins))
                                        br;
                                        span class=(if wae >= 0.5 { "signal-ok" } else if wae <= -0.5 { "attention" } else { "note" }) {
                                            (format!("{wae:+.1}"))
                                        }
                                    }
                                    td {
                                        (side_bar(
                                            &format!("{} pick style", row.display_name),
                                            row.over_pct,
                                            row.par_pct,
                                            row.under_pct,
                                        ))
                                        span.note {
                                            "O " (format!("{:.0}%", row.over_pct))
                                            " · P " (format!("{:.0}%", row.par_pct))
                                            " · U " (format!("{:.0}%", row.under_pct))
                                        }
                                    }
                                    td.num {
                                        span class=(if net > 0 { "signal-ok" } else { "note" }) {
                                            (fmt_signed_sats(net))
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
    use coordinator_core::{
        admin_reports::stats::{
            MetricBreakdown, PlayerSkillRow, SkillAnalysis, TieAnalysis, TieExample,
            TieFormatBucket,
        },
        leaderboard::progress::Metric,
    };
    use time::OffsetDateTime;
    use uuid::Uuid;

    #[test]
    fn stats_page_renders_pick_mix_ties_skill_and_escapes_player_names() {
        let now = OffsetDateTime::now_utc();
        let report = StatsReport {
            window: StatsWindow::Month,
            rules: RulesFilter::All,
            generated_at: now,
            total_entries: 24,
            total_picks: 72,
            overall_picks: SideCounts {
                over: 36,
                par: 20,
                under: 16,
                over_evaluated: 30,
                par_evaluated: 18,
                under_evaluated: 12,
                over_hits: 15,
                par_hits: 9,
                under_hits: 6,
                actual_over: 12,
                actual_par: 10,
                actual_under: 8,
            },
            showdown_picks: SideCounts::default(),
            lines_picks: SideCounts::default(),
            fixed_picks: SideCounts::default(),
            by_metric: vec![MetricBreakdown {
                metric: Metric::TempHigh,
                label: "Temp High",
                counts: SideCounts {
                    over: 18,
                    par: 6,
                    under: 6,
                    ..Default::default()
                },
                share_of_all_picks_pct: 41.7,
            }],
            ties: TieAnalysis {
                scored_competitions: 6,
                unsynced_settled_competitions: 0,
                any_tie_competitions: 3,
                payout_deciding_tie_competitions: 2,
                first_place_tie_competitions: 1,
                all_zero_refund_competitions: 0,
                tied_out_entries: 2,
                by_format: vec![TieFormatBucket {
                    rules_label: "Lines",
                    picks_per_entry: 3,
                    pool_bucket: "4–6 players",
                    competitions: 6,
                    any_tie: 3,
                    payout_deciding_ties: 2,
                    first_place_ties: 1,
                    all_zero_refunds: 0,
                }],
                recent_payout_ties: vec![TieExample {
                    competition_id: Uuid::now_v7(),
                    locations: "KDEN · KSEA".into(),
                    created_at: now,
                    rules_label: "Lines",
                    pool_size: 5,
                    places_win: 1,
                    cutoff_score: 20,
                    tied_at_cutoff: 2,
                    tied_out_count: 1,
                }],
            },
            skill: SkillAnalysis {
                unique_players: 8,
                repeat_players: 4,
                field_accuracy_pct: Some(50.0),
                top_quartile_accuracy_pct: Some(68.0),
                bottom_quartile_accuracy_pct: Some(34.0),
                top_quartile_percentile: Some(82.0),
                bottom_quartile_percentile: Some(25.0),
                verdict: SkillVerdict::SkillEmerging,
                leaderboard: vec![PlayerSkillRow {
                    pubkey: "abcd1234abcd1234".into(),
                    display_name: "<script>alice</script>".into(),
                    entries_total: 5,
                    scored_entries: 5,
                    wins: 3,
                    expected_wins: 1.2,
                    avg_pool_percentile: 82.0,
                    evaluated_picks: 15,
                    correct_picks: 10,
                    pick_accuracy_pct: Some(66.7),
                    over_pct: 50.0,
                    par_pct: 30.0,
                    under_pct: 20.0,
                    paid_sats: 25_000,
                    won_sats: 55_000,
                }],
            },
        };
        let html = stats_page(&report).into_string();
        assert!(html.contains("Game &amp; player stats"));
        assert!(html.contains("33.3%"));
        assert!(html.contains("Skill separating"));
        assert!(html.contains("+30,000 sats"));
        assert!(!html.contains("<script>alice</script>"));
        assert!(html.contains("&lt;script&gt;alice&lt;/script&gt;"));
        assert!(!html.contains("onclick"));
    }
}
