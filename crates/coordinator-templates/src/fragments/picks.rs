//! An entry's picks with the oracle's forecast and reading for each, and
//! whether the pick scored. While the competition's window is open each pick
//! shows the reading so far and how it stands, and the dialog refreshes
//! itself every minute until the window closes. Before the window opens the
//! picks are withheld from everyone but the player who made them, who loads
//! their own from [`own_detail_url`].

use maud::{html, Markup};
use time::OffsetDateTime;

use crate::{
    components::{tip_end, tip_start},
    format::{self, city_name, MetricText},
    fragments::leaderboard::{bound, lock, PickMark},
};
use coordinator_core::leaderboard::{Phase, PickProgress, PickState};

/// How often an open window's picks and leaderboard refresh.
pub const LIVE_REFRESH: &str = "every 60s";

const WITHHELD: &str = "Picks become public when entries close.";

/// One pick as the leaderboard computed it, with its station's name as
/// players know it.
#[derive(Debug, Clone)]
pub struct PickView<'a> {
    pub pick: &'a PickProgress,
    pub station_name: Option<String>,
}

/// Who is looking at an entry's picks before its window opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Viewer {
    /// Not known: the public dialog, which then asks for the viewer's own.
    Unknown,
    /// The player who made the entry.
    Owner,
    /// Anyone else, or the owner logged out.
    Other,
}

/// Whether the window or the oracle can still change how the picks of a competition in `phase`
/// stand.
fn unsettled(phase: Phase) -> bool {
    matches!(phase, Phase::Live | Phase::AwaitingResult)
}

/// How a pick stands; open until it has both a forecast and a reading.
pub fn mark(pick: &PickProgress) -> PickMark {
    if pick.state == PickState::Void {
        return PickMark::Void;
    }
    if pick.forecast.is_some() && pick.observed.is_some() {
        PickMark::of(pick.state, pick.points)
    } else {
        PickMark::Open
    }
}

/// A mark in words, with the same signs as its square on the leaderboard: a lock on a pick that
/// is settled before the result, and a hit or a miss once there is nothing left to change.
pub(crate) fn mark_text(mark: PickMark, phase: Phase) -> Markup {
    let open = unsettled(phase);
    let word = mark_word(mark, phase);
    html! {
        @match mark {
            PickMark::Right | PickMark::Wrong if open => { (lock()) }
            PickMark::Right | PickMark::LeaningRight => { span class="pick-sign" aria-hidden="true" { "✓" } }
            PickMark::Wrong | PickMark::LeaningWrong => { span class="pick-sign" aria-hidden="true" { "✕" } }
            PickMark::Open | PickMark::Void => {}
        }
        (word)
    }
}

/// A mark in words: a hit or a miss once there is nothing left to change.
pub fn mark_word(mark: PickMark, phase: Phase) -> &'static str {
    match mark {
        PickMark::Right | PickMark::LeaningRight if !unsettled(phase) => "Hit",
        PickMark::Wrong | PickMark::LeaningWrong if !unsettled(phase) => "Miss",
        _ => mark.label(),
    }
}

/// What a pick's state means, on hover or a tap.
fn state_tip(state: PickState) -> Option<&'static str> {
    match state {
        PickState::Pending => None,
        PickState::Void => Some("Excluded from the available points for this entry"),
        PickState::LockedIn => Some("Right, and the rest of the window can't change that"),
        PickState::OnTrack => Some("Right if the window ended now, but it can still change"),
        PickState::OffTrack => Some("Wrong if the window ended now, but it can still come right"),
        PickState::Out => Some("Wrong, and the rest of the window can't change that"),
        PickState::AwaitingResult => {
            Some("The window has closed; the oracle's own reading decides")
        }
        PickState::Final => Some("The oracle's attested result"),
    }
}

/// Where an entry's picks load from.
pub fn detail_url(entry_id: &str) -> String {
    format!("/entries/{entry_id}/detail")
}

/// Where a player's own picks load from before the window opens: signed when
/// the player is logged in, so the server can tell the entry's owner.
pub fn own_detail_url(entry_id: &str) -> String {
    format!("/entries/{entry_id}/detail/mine")
}

/// The picks dialog's content. While the window is open it reloads itself
/// every minute; the reload after the window closes, or after the
/// competition is cancelled, carries no trigger, so the polling stops there.
/// `updated_at` is when the readings so far last changed, if known.
pub fn picks_detail(
    entry_id: &str,
    picks: &[PickView],
    phase: Phase,
    updated_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Markup {
    detail(entry_id, picks, phase, updated_at, now, Viewer::Unknown)
}

/// The dialog's content for the entry's owner before the window opens, with
/// the forecasts so far: what [`picks_detail`] withholds until then.
pub fn own_picks_detail(entry_id: &str, picks: &[PickView], now: OffsetDateTime) -> Markup {
    detail(entry_id, picks, Phase::Upcoming, None, now, Viewer::Owner)
}

/// What anyone but the owner gets from [`own_detail_url`].
pub fn withheld_picks_detail(entry_id: &str, now: OffsetDateTime) -> Markup {
    detail(entry_id, &[], Phase::Upcoming, None, now, Viewer::Other)
}

fn detail(
    entry_id: &str,
    picks: &[PickView],
    phase: Phase,
    updated_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
    viewer: Viewer,
) -> Markup {
    let live = phase == Phase::Live;
    let url = detail_url(entry_id);
    html! {
        div class="picks-detail"
            hx-get=[live.then_some(&url)] hx-trigger=[live.then_some(LIVE_REFRESH)]
            hx-target=[live.then_some("this")] hx-swap=[live.then_some("outerHTML")] {
            (content(entry_id, picks, phase, updated_at, now, viewer))
        }
    }
}

/// What the picks dialog shows, without the refresh: How to play draws an example with it.
pub(crate) fn example_picks(
    entry_id: &str,
    picks: &[PickView],
    phase: Phase,
    updated_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Markup {
    content(entry_id, picks, phase, updated_at, now, Viewer::Unknown)
}

fn content(
    entry_id: &str,
    picks: &[PickView],
    phase: Phase,
    updated_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
    viewer: Viewer,
) -> Markup {
    let any_observed = picks.iter().any(|view| view.pick.observed.is_some());
    let rules = picks
        .first()
        .map(|view| view.pick.rules)
        .unwrap_or_default();
    let total: u64 = picks.iter().map(|view| view.pick.points).sum();
    let max: u64 = picks.iter().map(|view| view.pick.max_points()).sum();
    let mut stations: Vec<&str> = Vec::new();
    for view in picks {
        if !stations.contains(&view.pick.station_id.as_str()) {
            stations.push(&view.pick.station_id);
        }
    }
    html! {
        div class="entry-detail-header" {
            div {
                h2 class="title is-5 mb-1" {
                    @if viewer == Viewer::Owner { "Your picks" } @else { "Picks" }
                }
                span class="entry-id" { "Entry " (format::copyable_id(entry_id)) }
            }
            @if any_observed {
                div class="entry-detail-score" {
                    (rules.format_points(total)) " pts"
                    @match phase {
                        Phase::Live => { span class="fact-note" { "so far · " (rules.format_points(max)) " max" } }
                        Phase::AwaitingResult => { span class="fact-note" { "pending" } }
                        Phase::Scored => { span class="fact-note" { "final" } }
                        _ => {}
                    }
                }
            }
        }
        @match phase {
            Phase::Live => {
                p class="provisional-note" {
                    @if let Some(at) = updated_at { "Updated " (format::ago(at, now)) }
                    @if let Some((covered, total)) = coverage(picks) {
                        @if updated_at.is_some() { " · " }
                        "reports in for " (covered) " of " (total) " h"
                    }
                    (tip_end("Scored as if the window ended now; picks can still change until it closes."))
                }
            }
            Phase::AwaitingResult => {
                p class="provisional-note" {
                    "Window closed"
                    (tip_start("The oracle's own reading decides the final scores."))
                }
            }
            Phase::Unfilled => {
                p class="notice" { "Not enough entries arrived before the window started, so nothing is scored and entry fees are refunded." }
            }
            Phase::Expired => {
                p class="notice" { "The oracle never signed a result in time, so the pot is shared back among the entries." }
            }
            Phase::Cancelled | Phase::Failed => {
                p class="notice" { "This competition did not run, so nothing is scored." }
            }
            Phase::Upcoming | Phase::Scored => {}
        }
        @if picks.is_empty() {
            @match (phase, viewer) {
                // Asks for the viewer's own picks; the request is signed when they are logged in.
                (Phase::Upcoming, Viewer::Unknown) => {
                    p class="empty-state" hx-get=(own_detail_url(entry_id)) hx-trigger="load"
                      hx-target="#entryValues" hx-swap="innerHTML" { (WITHHELD) }
                }
                (Phase::Upcoming, Viewer::Other) => { p class="empty-state" { (WITHHELD) } }
                _ => { p class="empty-state" { "No picks recorded." } }
            }
        } @else if !any_observed && matches!(phase, Phase::Live | Phase::AwaitingResult | Phase::Scored) {
            p class="entry-pending-msg mb-3" {
                @if phase == Phase::Scored {
                    "No readings were recorded for these stations in the window, so no pick scored."
                } @else {
                    "No readings yet."
                }
            }
        }
        @if any_observed { (tally(picks, phase)) }
        @for station in &stations {
            @let station_picks: Vec<&PickView> = picks.iter().filter(|view| view.pick.station_id == *station).collect();
            section class="picks-station" {
                @let name = station_picks.first().and_then(|view| view.station_name.as_deref());
                // Airport details stay in the tooltip. Without the station's name,
                // show its code rather than guessing a city.
                h3 class="picks-station-name" title=[name.map(|name| format!("Weather station: {name} ({station})"))] {
                    @if let Some(name) = name {
                        (city_name(name))
                    } @else {
                        (station)
                    }
                }
                div class="pick-tiles" {
                    @for view in station_picks { (pick_tile(view.pick, phase)) }
                }
            }
        }
    }
}

/// How many picks stand each way. While the window is open every mark is there, as the key to
/// the tiles below; after it, only those the entry has.
fn tally(picks: &[PickView], phase: Phase) -> Markup {
    let counts = [
        PickMark::Right,
        PickMark::LeaningRight,
        PickMark::LeaningWrong,
        PickMark::Wrong,
    ]
    .map(|each| {
        let count = picks.iter().filter(|view| mark(view.pick) == each).count();
        (each, count)
    });
    html! {
        div class="pick-tally" {
            @for (mark, count) in counts {
                @if phase == Phase::Live || count > 0 {
                    p class=(mark.class()) { b { (count) } " " (mark_text(mark, phase)) }
                }
            }
        }
    }
}

/// How much of the window the stations have reported, the least-covered pick's: `(9, 24)`.
fn coverage(picks: &[PickView]) -> Option<(u32, u32)> {
    picks
        .iter()
        .map(|view| view.pick)
        .filter(|pick| pick.hours_total > 0.0)
        .map(|pick| {
            let total = pick.hours_total.ceil() as u32;
            ((pick.hours_covered.floor() as u32).min(total), total)
        })
        .min()
}

/// A pick: the reading, what the pick needs and how it stands, in the colours of its square on
/// the leaderboard. Before the window opens it is just the pick.
fn pick_tile(pick: &PickProgress, phase: Phase) -> Markup {
    let mark = mark(pick);
    let tip = state_tip(pick.state)
        .filter(|_| mark != PickMark::Open && (unsettled(phase) || phase == Phase::Scored));
    html! {
        div class={ "pick-tile " (mark.class()) @if pick.captain { " is-captain" } } tabindex=[tip.map(|_| "0")] data-tip=[tip] {
            p class="pick-tile-head" {
                span {
                    (pick.metric.label())
                    @if pick.captain { " " span class="captain-badge" title="2× Captain pick" { "★ 2×" } }
                }
                @if !matches!(mark, PickMark::Open | PickMark::Void) {
                    span class="pick-points" {
                        @if pick.hit { "+" (pick.rules.format_points(pick.points)) } @else { "0" }
                    }
                }
            }
            @if let Some(observed) = pick.observed { p class="pick-reading" { (bound(pick.metric, observed)) } }
            p class="pick-target" {
                (format::pick_target(pick.metric, pick.forecast, pick.rule, &pick.pick))
            }
            @if mark != PickMark::Open || (pick.observed.is_none() && unsettled(phase)) {
                p class="pick-word" { (mark_text(mark, phase)) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coordinator_core::{
        leaderboard::{progress::points, Metric, Rule},
        oracle::{ScoringRules, ValueOptions},
    };
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-09-24 12:52 UTC);

    fn pick(
        metric: Metric,
        choice: ValueOptions,
        forecast: f64,
        observed: Option<f64>,
        state: PickState,
    ) -> PickProgress {
        let points = points(&choice, metric, Some(Rule::Fixed), Some(forecast), observed);
        PickProgress {
            station_id: "KJFK".into(),
            metric,
            pick: choice,
            captain: false,
            rules: ScoringRules::Fixed,
            rule: Some(Rule::Fixed),
            forecast: Some(forecast),
            observed,
            state,
            points,
            hit: points > 0,
            hours_covered: 9.4,
            hours_total: 24.0,
        }
    }

    fn views(picks: &[PickProgress]) -> Vec<PickView<'_>> {
        picks
            .iter()
            .map(|pick| PickView {
                pick,
                station_name: Some("New York/JFK International, NY".into()),
            })
            .collect()
    }

    #[test]
    fn a_scored_entry_shows_readings_hits_and_misses_as_final() {
        let picks = [
            pick(
                Metric::TempHigh,
                ValueOptions::Under,
                69.0,
                Some(55.04),
                PickState::Final,
            ),
            pick(
                Metric::WindSpeed,
                ValueOptions::Over,
                18.0,
                Some(11.0),
                PickState::Final,
            ),
        ];
        let html = picks_detail(
            "01a0-entry-1234abcd",
            &views(&picks),
            Phase::Scored,
            None,
            NOW,
        )
        .into_string();
        // Saved picks show the city; airport details stay in the tooltip.
        assert!(html.contains(
            r#"title="Weather station: New York/JFK International, NY (KJFK)">New York, NY</h3>"#
        ));
        assert!(html.contains(r#"<p class="pick-target">Under 69°F</p>"#));
        assert!(html.contains(r#"<p class="pick-reading">55°</p>"#));
        assert!(html.contains("Over 18 knots"));
        assert!(html.contains(r#"<span class="pick-points">+10</span>"#));
        assert!(html.contains(r#"<span class="pick-points">0</span>"#));
        assert!(html.contains("10 pts"));
        // Solid like a settled pick's square, without the lock: nothing is left to change.
        assert!(html.contains(r#"class="pick-tile is-right""#));
        assert!(html.contains(r#"class="pick-tile is-wrong""#));
        assert_eq!(html.matches("</span>Hit").count(), 2, "tally and tile");
        assert_eq!(html.matches("</span>Miss").count(), 2, "tally and tile");
        assert!(!html.contains("so far") && !html.contains(r#"class="lock""#));
        assert!(!html.contains("mph"));
        assert!(
            !html.contains("hx-trigger"),
            "a scored entry does not refresh"
        );
    }

    /// Final is the oracle's attested result only.
    #[test]
    fn a_closed_window_awaits_the_oracle_and_says_so() {
        let picks = [pick(
            Metric::TempHigh,
            ValueOptions::Over,
            69.0,
            Some(70.8),
            PickState::AwaitingResult,
        )];
        let html =
            picks_detail("e1", &views(&picks), Phase::AwaitingResult, None, NOW).into_string();
        // Tenths, as the oracle compares them.
        assert!(html.contains(r#"<p class="pick-reading">70.8°</p>"#));
        assert!(html.contains(r#"<span class="pick-points">+10</span>"#));
        assert!(html.contains("Right so far") && !html.contains(">Hit"));
        assert!(html.contains("Window closed"));
        assert!(
            html.contains("oracle&#39;s own reading decides")
                || html.contains("oracle's own reading decides")
        );
        assert!(!html.contains("hx-trigger"));
    }

    /// Once the contract has expired unsigned nothing is awaited any more, and the pot's
    /// shares may not have been paid yet: the dialog claims neither.
    #[test]
    fn an_expired_competition_awaits_nothing_and_does_not_say_refunds_are_done() {
        let picks = [pick(
            Metric::TempHigh,
            ValueOptions::Over,
            69.0,
            Some(71.0),
            PickState::AwaitingResult,
        )];
        let html = picks_detail("e1", &views(&picks), Phase::Expired, None, NOW).into_string();
        assert!(html.contains("so the pot is shared back among the entries."));
        assert!(!html.contains("was refunded"));
        assert!(
            !html.contains("so far")
                && !html.contains("oracle&#39;s own")
                && !html.contains("oracle's own")
        );
        assert!(html.contains(r#"<p class="pick-reading">71°</p>"#));
    }

    #[test]
    fn missing_readings_say_whether_they_can_still_come() {
        let picks = [pick(
            Metric::TempLow,
            ValueOptions::Par,
            55.0,
            None,
            PickState::Pending,
        )];
        let waiting =
            picks_detail("e", &views(&picks), Phase::AwaitingResult, None, NOW).into_string();
        assert!(waiting.contains("No readings yet."));
        let over = picks_detail("e", &views(&picks), Phase::Scored, None, NOW).into_string();
        assert!(over.contains("No readings were recorded"));
        let before = picks_detail("e", &[], Phase::Upcoming, None, NOW).into_string();
        assert!(before.contains("Picks become public when entries close."));
        assert!(before.contains(r#"hx-get="/entries/e/detail/mine" hx-trigger="load""#));
    }

    /// Before the window opens the owner sees their own picks with the forecasts;
    /// anyone else gets the same message as the public dialog, without asking again.
    #[test]
    fn the_owner_sees_their_own_picks_before_the_window_opens() {
        let picks = [pick(
            Metric::TempHigh,
            ValueOptions::Over,
            69.0,
            None,
            PickState::Pending,
        )];
        let own = own_picks_detail("e", &views(&picks), NOW).into_string();
        assert!(own.contains("Your picks"));
        assert!(own.contains(r#"<p class="pick-target">Over 69°F</p>"#));
        assert!(
            !own.contains("No readings"),
            "nothing is due before the window"
        );
        assert!(!own.contains("hx-"));
        for later in [
            "pick-reading",
            "pick-points",
            "pick-word",
            "pick-tally",
            "data-tip",
        ] {
            assert!(!own.contains(later), "{later}");
        }
        let withheld = withheld_picks_detail("e", NOW).into_string();
        assert!(withheld.contains("Picks become public when entries close."));
        assert!(!withheld.contains("hx-"));
    }

    #[test]
    fn an_open_window_shows_readings_so_far_and_how_each_pick_stands() {
        let picks = [
            pick(
                Metric::TempHigh,
                ValueOptions::Over,
                69.0,
                Some(71.0),
                PickState::LockedIn,
            ),
            pick(
                Metric::TempLow,
                ValueOptions::Par,
                55.0,
                Some(55.0),
                PickState::OnTrack,
            ),
            pick(
                Metric::WindSpeed,
                ValueOptions::Under,
                12.0,
                Some(14.0),
                PickState::Out,
            ),
            pick(
                Metric::TempHigh,
                ValueOptions::Par,
                60.0,
                Some(58.0),
                PickState::OffTrack,
            ),
        ];
        let updated = Some(NOW - time::Duration::minutes(12));
        let html = picks_detail("e1", &views(&picks), Phase::Live, updated, NOW).into_string();
        // One tile per pick: the metric and its points, the reading so far, what the pick needs.
        assert!(html.contains(
            r#"<span>High</span><span class="pick-points">+10</span></p><p class="pick-reading">71°</p><p class="pick-target">Over 69°F</p>"#
        ), "{html}");
        assert!(html.contains(r#"<p class="pick-reading">14 kt</p>"#));
        assert!(!html.contains("Forecast") && !html.contains("lately"));
        // Coverage is said once for the dialog, not per pick.
        assert_eq!(html.matches("reports in for 9 of 24 h").count(), 1);
        // Every pick says how it stands, in its tally and its tile; only settled ones are locked.
        for (class, word) in [
            ("is-right", "</svg>Locked in"),
            ("is-leaning-right", "</span>Right so far"),
            ("is-leaning-wrong", "</span>Wrong so far"),
            ("is-wrong", "</svg>Out"),
        ] {
            assert!(
                html.contains(&format!(r#"class="pick-tile {class}""#)),
                "{class}"
            );
            assert_eq!(html.matches(word).count(), 2, "{word}");
        }
        assert!(
            html.contains(r#"data-tip="Wrong, and the rest of the window can&#39;t change that""#)
                || html
                    .contains(r#"data-tip="Wrong, and the rest of the window can't change that""#)
        );
        assert!(
            !html.contains("say how a pick stands"),
            "the legend is on the help page"
        );
        // Locked in (10) and a right Par so far (20), as if the window ended now, pick by pick.
        assert!(html.contains("30 pts"));
        // Locked in (10), and two open Pars worth 20 each; the pick that's out adds nothing.
        assert!(html.contains("so far · 50 max"));
        assert!(html.contains(r#"<span class="pick-points">+10</span>"#));
        assert!(html.contains(r#"<span class="pick-points">+20</span>"#));
        assert_eq!(
            html.matches(r#"<span class="pick-points">0</span>"#)
                .count(),
            2
        );
        assert!(html.contains("Updated <time"));
        assert!(html.contains("12 min ago"));
        assert!(!html.contains("Provisional"));
        assert!(html.contains(r#"hx-get="/entries/e1/detail""#));
        assert!(html.contains(r#"hx-trigger="every 60s""#));
        assert!(html.contains(r#"hx-swap="outerHTML""#));
    }

    #[test]
    fn a_pick_without_a_reading_yet_says_so() {
        let picks = [pick(
            Metric::TempLow,
            ValueOptions::Par,
            55.0,
            None,
            PickState::Pending,
        )];
        let html = picks_detail("e1", &views(&picks), Phase::Live, None, NOW).into_string();
        assert_eq!(html.matches("No readings yet.").count(), 1);
        assert!(html.contains(r#"<p class="pick-word">No reading yet</p>"#));
        assert!(!html.contains("pick-points") && !html.contains("pick-tally"));
    }

    /// A competition cancelled mid-window stops refreshing.
    #[test]
    fn only_an_open_window_refreshes() {
        let picks = [pick(
            Metric::TempHigh,
            ValueOptions::Over,
            69.0,
            Some(71.0),
            PickState::OnTrack,
        )];
        for phase in [
            Phase::Cancelled,
            Phase::Failed,
            Phase::Unfilled,
            Phase::Expired,
        ] {
            let html = picks_detail("e1", &views(&picks), phase, None, NOW).into_string();
            assert!(!html.contains("hx-trigger"), "{phase:?}");
        }
    }

    /// A tile's words read at WCAG AA: on the stripes' brighter half, and on the solid colours.
    #[test]
    fn a_tile_s_words_read_at_4_5_to_1() {
        use crate::css_check::{contrast, rgba, rule, value};
        const PICKS: &str = include_str!("picks.css");
        const SITE: &str = include_str!("../static/styles.css");
        let site = |name: &str| rgba(value(rule(SITE, "html.site"), name)).0;
        for (class, solid) in [("right", "--win"), ("wrong", "--out")] {
            let (fill, box_) = (site(solid), site("--navy"));
            let stripe = [0, 1, 2].map(|i| 0.24 * fill[i] + 0.76 * box_[i]);
            let word = value(
                rule(PICKS, &format!(".picks-detail .is-leaning-{class}")),
                "--mark",
            );
            for (text, background) in [
                (rgba(word).0, stripe),
                (site("--ink"), stripe),
                (site("--night"), fill),
            ] {
                let ratio = contrast(text, background);
                assert!(ratio >= 4.5, "{class}: {ratio:.2}:1");
            }
        }
    }
}
