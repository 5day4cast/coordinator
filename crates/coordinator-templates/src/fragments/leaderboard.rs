//! A competition's leaderboard: pot, prizes, and every entry's score.
//!
//! The page itself needs only the competition, so it renders at once; the
//! scores need the oracle and load into it afterwards, then every minute while
//! the window is open. They arrive as a [`LeaderboardView`] from the
//! leaderboard seam, best first; this module only decides how they are shown
//! (shared ranks for ties, player names, provisional scores, the viewer's own
//! entries).

use maud::{html, Markup};
use time::OffsetDateTime;

use crate::{
    assets,
    components::{avatar_image, tip, tip_start},
    format::{self, ordinal, sats, MetricText, TimeStyle},
    fragments::{
        entry_form::streak_choices,
        picks::{detail_url, LIVE_REFRESH},
    },
    pages::competitions::{phase_badge, CompetitionView, PoolLink, Queue, QueueView, Refunds},
    shared_map::{station_map, HeatPoint, MapMark, StationPin},
};
use coordinator_core::{
    leaderboard::{side, Metric, Phase, PickState, Rule},
    oracle::{
        EventRoundsResponse, ScoringRules, StreakPrediction, StreakRoundStatus, StreakRoundView,
        ValueOptions,
    },
};
use std::cmp::Ordering;
use uuid::Uuid;

/// One leaderboard row as shown.
#[derive(Debug, Clone)]
pub struct LeaderboardRow {
    /// Shared by tied scores: 20, 10, 10, 0 rank 1, 2, 2, 4.
    pub rank: usize,
    pub entry_id: String,
    pub player: String,
    /// The avatar's id, if the player picked one.
    pub avatar: Option<String>,
    /// Hash of the entrant's npub; the browser marks rows matching its own.
    pub owner: String,
    pub score: i32,
    /// How each pick stands, one square each; none before the window opens.
    pub picks: Vec<PickSquare>,
    /// The most the entry can still finish with, while the window is open.
    pub max: Option<i32>,
}

/// One pick's square in a leaderboard row.
#[derive(Debug, Clone)]
pub struct PickSquare {
    pub mark: PickMark,
    /// Which pick it is, for its tip: `Topeka, KS High · Over 72.0°F`.
    pub pick: String,
    /// True when this pick is the entry's 2× Captain under Showdown scoring.
    pub captain: bool,
}

/// How a pick stands, as one square in its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickMark {
    Void,
    Right,
    /// Right if the window ended now.
    LeaningRight,
    /// Wrong if the window ended now.
    LeaningWrong,
    Wrong,
    /// Nothing observed yet.
    Open,
}

impl PickMark {
    /// A pick in `state` with `points` if the window ended now.
    pub fn of(state: PickState, points: u64) -> Self {
        match state {
            PickState::LockedIn => PickMark::Right,
            PickState::Out => PickMark::Wrong,
            PickState::OnTrack => PickMark::LeaningRight,
            PickState::OffTrack => PickMark::LeaningWrong,
            PickState::AwaitingResult if points > 0 => PickMark::LeaningRight,
            PickState::AwaitingResult => PickMark::LeaningWrong,
            PickState::Final if points > 0 => PickMark::Right,
            PickState::Final => PickMark::Wrong,
            PickState::Void => PickMark::Void,
            PickState::Pending => PickMark::Open,
        }
    }

    pub fn class(self) -> &'static str {
        match self {
            PickMark::Right => "is-right",
            PickMark::LeaningRight => "is-leaning-right",
            PickMark::LeaningWrong => "is-leaning-wrong",
            PickMark::Wrong => "is-wrong",
            PickMark::Open | PickMark::Void => "is-open",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PickMark::Right => "Locked in",
            PickMark::LeaningRight => "Right so far",
            PickMark::LeaningWrong => "Wrong so far",
            PickMark::Wrong => "Out",
            PickMark::Void => "Void",
            PickMark::Open => "No reading yet",
        }
    }
}

/// How the entries split on one row of picks, once picks are public.
#[derive(Debug, Clone)]
pub struct Ownership {
    pub station_id: String,
    /// `Afton, WY`, when the oracle knows the station.
    pub city: Option<String>,
    pub metric: Metric,
    pub forecast: Option<f64>,
    /// Observed so far: the running high, low or peak wind.
    pub observed: Option<f64>,
    pub rule: Option<Rule>,
    /// Entries on Under, In range and Over.
    pub counts: [usize; 3],
    /// The side the reading so far is on: Under, In range or Over.
    pub right: Option<usize>,
    /// The reading can't leave its side before the window closes.
    pub locked: bool,
}

/// A station's readings over the window so far: the running high, low and peak wind.
#[derive(Debug, Clone, Default)]
pub struct StationReadings {
    pub station_id: String,
    /// `Afton, WY`, when the oracle knows the station.
    pub city: Option<String>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub wind: Option<f64>,
}

/// The address the leaderboard loads its rows from.
pub fn rows_url(competition_id: &str) -> String {
    format!("/competitions/{competition_id}/leaderboard/rows")
}

/// Everything the leaderboard's scores show, from the domain's leaderboard.
#[derive(Debug, Clone)]
pub struct LeaderboardView {
    /// Best first; tied scores share a rank.
    pub rows: Vec<LeaderboardRow>,
    /// The leaderboard's phase: `Scored` as soon as the oracle's result is final.
    pub phase: Phase,
    /// When the readings behind the scores last changed, if known.
    pub updated_at: Option<OffsetDateTime>,
    /// Any pick has a reading from the window.
    pub any_readings: bool,
    /// The oracle could not verify the window's weather data.
    pub unverified: bool,
    /// Each station's readings so far, in the competition's order.
    pub readings: Vec<StationReadings>,
    /// The stations on the map.
    pub pins: Vec<StationPin>,
    /// Highs observed so far across the country, which colour the map's land.
    pub heat: Vec<HeatPoint>,
    /// How the entries split on each row, in the competition's order, so a station's rows are
    /// together; none before the window opens, while picks are private.
    pub ownership: Vec<Ownership>,
}

/// Whether a competition in `phase` ran, so its entries have scores. One that didn't fill, or
/// was cancelled or failed before its contract, scores nothing.
pub fn ran(phase: Phase) -> bool {
    !matches!(phase, Phase::Unfilled | Phase::Cancelled | Phase::Failed)
}

/// Leaderboard page content. The scores load separately (see
/// [`leaderboard_scores`]), so the page shows at once.
pub fn leaderboard(competition: &CompetitionView, now: OffsetDateTime) -> Markup {
    let prizes = competition.prizes();
    let queue = competition.queue.queued();
    // A queue's entries move to its pools, whose pages show their scores.
    let split = queue.is_some_and(|queue| !queue.pools.is_empty());
    html! {
        div id="competitionLeaderboard" class="leaderboard" {
            a class="back-link" href="/competitions" hx-get="/competitions"
              hx-target="#main-content" hx-push-url="true" { "← Lobby" }

            p class="leaderboard-kicker" { (phase_badge(competition)) " Leaderboard" }
            div class="leaderboard-heading" {
                h1 class="title leaderboard-title" {
                    @if let Some(name) = competition.name.as_ref().filter(|_| competition.scoring_rules.is_streak()) {
                        (name)
                    } @else {
                        (format::time(competition.start, TimeStyle::Weekday))
                    }
                }
            }
            @if let Queue::Pool(pool) = &competition.queue {
                p class="pool-of" {
                    (pool.label()) " · "
                    a href=(pool.url()) hx-get=(pool.url()) hx-target="#main-content" hx-push-url="true" {
                        "All pools"
                    }
                }
            }
            p class="leaderboard-window" {
                (format::window(competition.start, competition.end))
                @match competition.phase {
                    Phase::Upcoming => { " · starts in " (format::duration(competition.start - now)) }
                    Phase::Live => {
                        " · ends in "
                        span class="pixel leaderboard-clock" data-countdown=(competition.end.unix_timestamp()) {
                            (format::duration(competition.end - now))
                        }
                    }
                    _ => {}
                }
            }

            dl class="leaderboard-facts" {
                div { dt { "Prize pool" } dd { (competition.pot()) } }
                @if let Some(queue) = queue {
                    div {
                        dt { "Paid places" (tip(&format!("{}.", queue.pool_note()))) }
                        dd {
                            @if let Some(split) = competition.prize_split() {
                                (split)
                                @if let Some(rule) = competition.prize_rule() {
                                    span class="cell-note prize-note" { (rule) }
                                }
                            } @else if let Some(rule) = competition.prize_rule() {
                                (rule)
                            } @else {
                                "Each pool's winner"
                            }
                        }
                    }
                } @else if competition.pot_refunded || competition.phase == Phase::Expired {
                    div class="refund-fact" {
                        dt { "Each entry's share" }
                        dd { (refund_allocation(competition)) }
                    }
                } @else if competition.has_ranked_prizes() {
                    div {
                        dt { "Paid places" }
                        dd {
                            @if prizes.len() == 1 {
                                "Winner takes all"
                            } @else {
                                @for (place, (_, amount)) in prizes.iter().enumerate() {
                                    span class="prize" { (ordinal(place + 1)) " " (sats(*amount)) }
                                }
                            }
                        }
                    }
                }
                div { dt { "Players" } dd { (competition.entries()) } }
            }
            @if competition.scoring_rules.is_streak() && ran(competition.phase) && competition.phase != Phase::Expired {
                @if split {
                    p class="notice" { "Open your pool below to make a pick or see your results." }
                } @else {
                    // This week's forecasts are the picker, beside the player's own season, as
                    // on the entry form where Round 1 is picked.
                    @let picking = matches!(competition.phase, Phase::Upcoming | Phase::Live);
                    div class=(if picking { "entry-form streak-season entry-layout" } else { "streak-season" }) {
                        @if picking {
                            div class="entry-main" { (streak_choices(&competition.id)) }
                        }
                        section class="streak-play entry-panel" data-streak-season=(competition.id)
                                data-entry-limit=(competition.max_entries_per_player)
                                data-weekly=(competition.weekly_game())
                                data-streak-signup=[competition.can_enter.then(|| competition.url())]
                                data-telemetry="off" hx-history="false" aria-label="Your season" {
                            p class="streak-kicker" { "Your season" }
                            div data-streak-content aria-live="polite" { "Loading your season…" }
                        }
                    }
                }
            }
            @if let Some(queue) = queue.filter(|_| split) {
                (queue_pools(&competition.id, queue, None))
            }

            @if !split && competition.result_is_late(now) {
                p class="notice" {
                    "Results are late. "
                    @match competition.expiry {
                        Some(expiry) => {
                            "If none arrive by " (format::zoned_time(expiry, TimeStyle::DateTime))
                            ", the pot is shared back among the entries."
                        }
                        None => { "If none arrive, the pot is shared back among the entries." }
                    }
                }
            }

            @if competition.pot_refunded || competition.phase == Phase::Expired {
                p class="notice" {
                    "The competition's terms set these shares; payment may still be pending."
                    @if competition.ticket_price > competition.entry_fee {
                        " The service fee included in the entry fee isn't part of the pot, so it \
                         isn't shared back."
                    }
                }
            }

            @if competition.can_enter && !competition.scoring_rules.is_streak() {
                a class="button is-primary mb-4"
                  href=(competition.url()) hx-get=(competition.url())
                  hx-target="#main-content" hx-push-url="true" { "Make picks" }
            }
            @if competition.did_not_fill() {
                p class="notice" {
                    @if queue.is_some() {
                        "Too few players entered to make a pool, so this competition "
                    } @else {
                        "Not enough entries arrived before the window started, so this competition "
                    }
                    "doesn't run and nothing is scored. "
                    (refund_note(competition, now))
                }
            } @else if !split && !ran(competition.phase) {
                p class="notice" {
                    "This competition did not run, so nothing is scored."
                    @if competition.owes_refunds() {
                        " " (refund_note(competition, now))
                    }
                }
            }

            @if split {
                // Each pool's page has its scores.
            } @else if competition.total_entries == 0 {
                // Fees paid for entries that never arrived are counted in the refund note.
                @if competition.entered() == 0 {
                    p class="empty-state" { "No entries yet." }
                }
            } @else {
                // Outside the scores, which refresh while live, so an opened board stays open.
                input id="leaderboardShowAll" class="is-sr-only" type="checkbox";
                div id="leaderboardScores" class="leaderboard-scores"
                    hx-get=(rows_url(&competition.id)) hx-trigger="load" hx-swap="outerHTML"
                    "hx-status:500"="swap:outerHTML" {
                    (scores_table(
                        html! {
                            tr class="rows-loading" {
                                td colspan="5" {
                                    span class="spinner" aria-hidden="true" {}
                                    "Loading scores…"
                                }
                            }
                        },
                        false,
                    ))
                }
            }

            @if let Some(funding) = &competition.funding {
                p class="help contract-funding" {
                    "Contract funding: " (format::chain_id(&funding.outpoint, funding.url.clone()))
                }
            }
        }
    }
}

/// The address a queue's pools load from, with the signed-in player's marked.
pub fn pools_url(competition_id: &str) -> String {
    format!("/competitions/{competition_id}/pools")
}

/// A queue's pools, each a competition with its own leaderboard. The page shows them to everyone
/// (`mine` is `None`), then loads them again from [`pools_url`], signed when the player is logged
/// in, with `mine` naming the pools that hold the player's entries; logging in or out reloads them.
pub fn queue_pools(competition_id: &str, queue: &QueueView, mine: Option<&[Uuid]>) -> Markup {
    let trigger = match mine {
        None => "load, fw:login from:body, fw:logout from:body",
        Some(_) => "fw:login from:body, fw:logout from:body",
    };
    let own = |pool: &PoolLink| {
        mine.is_some_and(|mine| Uuid::parse_str(&pool.id).is_ok_and(|id| mine.contains(&id)))
    };
    html! {
        section id="queuePools" class="queue-pools"
            hx-get=(pools_url(competition_id)) hx-trigger=(trigger) hx-swap="outerHTML" {
            h2 class="title is-6" { "Pools" }
            ul {
                @for (position, pool) in queue.pools.iter().enumerate() {
                    li class=[own(pool).then_some("is-own")] {
                        a href=(pool.url()) hx-get=(pool.url()) hx-target="#main-content" hx-push-url="true" {
                            (pool.label(position))
                        }
                        @if let Some(size) = pool.size {
                            " · " (size) " players"
                        }
                        @if own(pool) {
                            span class="you-badge" { "Your pool" }
                        }
                    }
                }
            }
        }
    }
}

/// The rows a long board shows until Show all (and the viewer's own, wherever it is).
const FIRST_ROWS: usize = 10;

/// Opens and closes a long board: the label of the checkbox beside the scores.
fn show_all(entries: usize) -> Markup {
    html! {
        @if entries > FIRST_ROWS {
            label class="button is-small is-fullwidth show-all-rows" for="leaderboardShowAll" {
                span class="when-closed" { "Show all " (entries) " entries" }
                span class="when-open" { "Show the top " (FIRST_ROWS) }
            }
        }
    }
}

/// The leaderboard's scores, loaded after the page. While the window is open
/// they reload every minute; the reload after it closes, or after the
/// competition is cancelled, carries no trigger, so the polling stops there.
pub fn leaderboard_scores(
    competition: &CompetitionView,
    board: &LeaderboardView,
    now: OffsetDateTime,
) -> Markup {
    let live = board.phase == Phase::Live;
    // The rows are in payout order, so the oracle's result pays the first ones.
    let paid = match board.phase {
        Phase::Scored if competition.has_ranked_prizes() && !competition.pot_refunded => {
            usize::try_from(competition.paid_places).unwrap_or(usize::MAX)
        }
        _ => 0,
    };
    let url = rows_url(&competition.id);
    html! {
        div id="leaderboardScores" class="leaderboard-scores"
            hx-get=[live.then_some(&url)] hx-trigger=[live.then_some(LIVE_REFRESH)]
            hx-swap=[live.then_some("outerHTML")] "hx-status:500"=[live.then_some("swap:outerHTML")] {
            @match board.phase {
                Phase::Live => {
                    p class="provisional-note" {
                        @match board.updated_at {
                            Some(at) => { "Updated " (format::ago(at, now)) }
                            None => { "Scores so far" }
                        }
                        (tip("Scored as if the window ended now; scores can change until the result is final."))
                    }
                }
                Phase::AwaitingResult => {
                    p class="provisional-note" {
                        "Window closed"
                        (tip_start("Scores so far; the oracle's own reading decides the final result."))
                    }
                }
                Phase::Expired if board.unverified => {
                    p class="notice" {
                        "The oracle couldn't verify the weather data for this window, so the pot is "
                        "shared back among the entries."
                    }
                }
                Phase::Expired => {
                    p class="notice" {
                        "The oracle never signed a result in time, so under the competition's terms "
                        "the pot is shared back among the entries."
                    }
                }
                Phase::Scored if competition.pot_refunded => {
                    p class="notice" {
                        strong { "No-score outcome. " }
                        @if !board.any_readings {
                            "No readings were recorded inside the window, so no entry scored any points. "
                        } @else {
                            "No entry scored any points. "
                        }
                        "Each entry receives a share of the pot under this competition's terms."
                        @if competition.refund_shares.as_ref().is_some_and(|shares| {
                            shares.first().is_some_and(|first| shares.iter().any(|amount| amount != first))
                        }) {
                            " This older competition used unequal pot-return shares."
                        }
                    }
                }
                Phase::Scored if !board.any_readings && !board.rows.is_empty() => {
                    p class="notice" {
                        "No readings are available for this window. The oracle's result decides the "
                        "payouts; this page couldn't work out each entry's share."
                    }
                }
                Phase::Scored => {
                    p class="provisional-note final-note" { "Final · signed by the 4cast Truth Oracle" }
                }
                _ => {}
            }
            @if paid > 0 {
                div class="podium" {
                    @for (place, (row, (_, amount))) in board.rows.iter().zip(competition.prizes()).take(paid).enumerate() {
                        div class="podium-place" {
                            span class="podium-rank" {
                                (ordinal(place + 1)) " · "
                                (competition.scoring_rules.format_score(row.score.max(0) as u64))
                            }
                            span class="podium-amount" { (sats(amount)) }
                            span class="podium-player" { (row.player) }
                        }
                    }
                }
            }
            (scores_table(
                leaderboard_rows_with_rules(
                    &board.rows,
                    ran(board.phase) && competition.has_ranked_prizes(),
                    paid,
                    &in_the_money(
                        competition,
                        board.phase,
                        board.rows.iter().any(|row| row.score > 0),
                    ),
                    competition.scoring_rules,
                ),
                live,
            ))
            (show_all(board.rows.len()))
            @if board.rows.iter().any(|row| !row.picks.is_empty()) {
                p class="pick-legend" {
                    @for mark in [PickMark::Right, PickMark::LeaningRight, PickMark::LeaningWrong, PickMark::Wrong, PickMark::Open] {
                        span { i class=(mark.class()) {} (mark.label()) }
                    }
                    @if live { span { "Max: points if every open pick comes right" } }
                }
            }
            @if !board.ownership.is_empty() { (ownership(&board.ownership)) }
            (conditions(board))
        }
    }
}

/// What each of the first rows would win if the result were the scores now, in payout order;
/// nothing while nobody has scored, or when nothing is won by rank.
pub fn in_the_money(competition: &CompetitionView, phase: Phase, anyone_scored: bool) -> Vec<u64> {
    let scored = matches!(phase, Phase::Live | Phase::AwaitingResult | Phase::Scored)
        && competition.has_ranked_prizes()
        && !competition.pot_refunded
        && anyone_scored;
    if scored {
        competition
            .prizes()
            .into_iter()
            .map(|(_, amount)| amount)
            .collect()
    } else {
        vec![]
    }
}

/// The readings so far, in the Weather Channel's style, over the map of the stations.
fn conditions(board: &LeaderboardView) -> Markup {
    let any = board
        .readings
        .iter()
        .any(|station| station.high.or(station.low).or(station.wind).is_some());
    if !any && board.pins.is_empty() {
        return html! {};
    }
    let title = match board.phase {
        Phase::Live => "Current conditions",
        Phase::AwaitingResult => "Readings so far",
        Phase::Upcoming => "The contest's cities",
        _ => "Final readings",
    };
    let temperature = |metric: Metric, value: f64| {
        html! { span class=(metric.color()) { (format!("{:.0}°", value.round())) } }
    };
    let marks: Vec<MapMark> = board
        .pins
        .iter()
        .map(|pin| {
            let station = board
                .readings
                .iter()
                .find(|station| station.station_id == pin.station_id);
            MapMark::new(pin, |metric| match metric {
                Metric::TempHigh => station.and_then(|station| station.high),
                Metric::TempLow => station.and_then(|station| station.low),
                _ => None,
            })
        })
        .collect();
    let kind = match board.phase {
        Phase::Upcoming | Phase::Live | Phase::AwaitingResult => "So far",
        _ => "Final",
    };
    html! {
        section class="conditions" {
            div class="wx-bar" {
                span { (title) }
                @if any { span class="wx-note" { "Stations report hourly" } }
            }
            div class="conditions-body" {
            @if !marks.is_empty() { (station_map(&marks, &board.heat, kind, false)) }
            @if any {
                div class="conditions-grid" {
                    @for station in &board.readings {
                        div class="condition" {
                            span class="condition-city" {
                                (station.city.as_deref().unwrap_or(&station.station_id))
                            }
                            span class="condition-values pixel" {
                                @if let Some(high) = station.high { em { "HI " } (temperature(Metric::TempHigh, high)) " " }
                                @if let Some(low) = station.low { em { "LO " } (temperature(Metric::TempLow, low)) " " }
                                @if let Some(wind) = station.wind {
                                    em { "WIND " }
                                    span class=(Metric::WindSpeed.color()) title=(format::mph(wind)) { (format!("{:.0} KT", wind.round())) }
                                }
                                @if station.high.or(station.low).or(station.wind).is_none() { "—" }
                            }
                        }
                    }
                }
            }
            }
        }
    }
}

/// Under, In range and Over, as the ownership cards colour them.
const SIDES: [(ValueOptions, &str); 3] = [
    (ValueOptions::Under, "is-under"),
    (ValueOptions::Par, "is-par"),
    (ValueOptions::Over, "is-over"),
];

/// What share of the entries took each side on each row, under a strip of the three sides that
/// marks the reading so far.
/// The cities on each page of pick ownership, so many cities don't make it tall.
const CITIES_PER_PAGE: usize = 6;

fn ownership(rows: &[Ownership]) -> Markup {
    let rule = rows.first().and_then(|row| row.rule);
    let cities: Vec<&[Ownership]> = rows.chunk_by(|a, b| a.station_id == b.station_id).collect();
    let pages: Vec<&[&[Ownership]]> = cities.chunks(CITIES_PER_PAGE).collect();
    let paged = pages.len() > 1;
    let page_id = |page: usize| format!("ownershipPage{page}");
    html! {
        section class="ownership" {
            h2 class="ownership-title" { "Pick ownership" }
            p class="ownership-note" {
                "The marker is the reading so far, and the bright part is the side it's on. A locked "
                "reading can't change sides. " (people()) " is the share of entries on each side."
            }
            p class="ownership-key" {
                @for (pick, class) in &SIDES { span class=(class) { i {} (format::pick_word(pick, rule)) } }
            }
            @for (page, on_page) in pages.iter().enumerate() {
                @let first = page * CITIES_PER_PAGE + 1;
                @let last = first + on_page.len() - 1;
                @if paged {
                    // Each page shows while its radio is checked. Preserved by id, so the
                    // choice outlasts the scores' refresh while live.
                    input id=(page_id(page)) class="is-sr-only ownership-page-pick" type="radio"
                        name="ownershipPage" checked[page == 0] hx-preserve="true"
                        aria-label=(format!("Cities {first} to {last} of {}", cities.len()));
                }
                div class="ownership-page" {
                    div class="ownership-cities" {
                        @for city in *on_page { (ownership_city(city)) }
                    }
                    @if paged {
                        div class="ownership-pager" {
                            @if page > 0 {
                                label class="button is-small" for=(page_id(page - 1)) { "‹ Previous" }
                            }
                            span { "Cities " (first) "–" (last) " of " (cities.len()) }
                            @if page + 1 < pages.len() {
                                label class="button is-small" for=(page_id(page + 1)) { "Next ›" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A city's card, with its rows.
fn ownership_city(rows: &[Ownership]) -> Markup {
    let locked = rows.iter().filter(|row| row.locked).count();
    html! {
        article class="ownership-city" {
            @if let Some(row) = rows.first() {
                h3 class="ownership-name" {
                    (row.city.as_deref().unwrap_or(&row.station_id))
                    @if locked > 0 { span class="ownership-locked" { (locked) " of " (rows.len()) " locked in" } }
                }
            }
            div class="ownership-rows" {
                @for row in rows { (ownership_row(row)) }
            }
        }
    }
}

/// One row of a city's card. The strip's marks are SVG, whose percentage positions are attributes, as the
/// CSP allows no inline styles.
fn ownership_row(row: &Ownership) -> Markup {
    let entries: usize = row.counts.iter().sum();
    let bounds = side_bounds(row.forecast, row.rule);
    // Held inside its side's third, where a rounded comparison can put it past a bound.
    let reading = row
        .observed
        .zip(bounds)
        .zip(row.right)
        .map(|((value, (low, high)), side)| {
            let third = 100.0 / 3.0;
            let start = side as f64 * third;
            (
                value,
                strip_position(value, low, high).clamp(start + 2.0, start + third - 2.0),
            )
        });
    let so_far = match row.metric {
        Metric::TempHigh => "Highest",
        Metric::TempLow => "Lowest",
        Metric::WindSpeed => "Peak",
        Metric::PrecipPhase => "Phase",
        _ => "Total",
    };
    let label = match (reading, row.right) {
        (Some((value, _)), Some(side)) => format!(
            "{so_far} so far {}, {}{}",
            row.metric.short_value(value),
            format::pick_word(&SIDES[side].0, row.rule),
            if row.locked { ", locked in" } else { "" },
        ),
        _ => "No reading yet".to_owned(),
    };
    let percent = |at: f64| format!("{at:.1}%");
    html! {
        div class=(if row.locked { "ownership-row is-locked" } else { "ownership-row" }) {
            p class="ownership-what" {
                span class=(row.metric.color()) { (row.metric.label()) }
                @if row.locked { span class="locked-chip" { (lock()) "Locked in" } }
            }
            div class="ownership-line" role="img" aria-label=(label) {
                div class="ownership-zones" {
                    @for (side, (_, class)) in SIDES.iter().enumerate() {
                        span class=(if row.right == Some(side) { format!("{class} is-on") } else { (*class).to_owned() }) {}
                    }
                }
                svg class="ownership-marks" aria-hidden="true" {
                    @if let Some((forecast, (low, high))) = row.forecast.zip(bounds) {
                        @let at = percent(strip_position(forecast, low, high));
                        line class="ownership-forecast" x1=(at) x2=(at) y1="20" y2="32" {}
                        @if high > low {
                            text class="ownership-bound" x="33.3%" y="47" { (bound(row.metric, low)) }
                            text class="ownership-bound" x="66.7%" y="47" { (bound(row.metric, high)) }
                        } @else {
                            text class="ownership-bound" x="50%" y="47" { (row.metric.short_value(forecast)) }
                        }
                    }
                    @if let Some((value, at)) = reading {
                        @let anchor = if at > 85.0 { "end" } else if at < 15.0 { "start" } else { "middle" };
                        line class="ownership-marker-edge" x1=(percent(at)) x2=(percent(at)) y1="16" y2="36" {}
                        line class="ownership-marker" x1=(percent(at)) x2=(percent(at)) y1="16" y2="36" {}
                        text class="ownership-reading" x=(percent(at)) y="12" text-anchor=(anchor) {
                            (row.metric.short_value(value))
                        }
                    }
                }
            }
            div class="ownership-shares" {
                @for side in 0..SIDES.len() {
                    @let share = (row.counts[side] * 100 + entries.max(1) / 2) / entries.max(1);
                    span class=(if row.right == Some(side) { "ownership-share is-on" } else { "ownership-share" }) {
                        (people()) (share) "%"
                    }
                }
            }
        }
    }
}

/// The bounds of the In range side: the forecast plus the rule's offsets, or both the forecast
/// itself for an exact pick.
pub fn side_bounds(forecast: Option<f64>, rule: Option<Rule>) -> Option<(f64, f64)> {
    forecast.zip(rule).map(|(forecast, rule)| match rule {
        Rule::Line { lower, upper } => (forecast + lower, forecast + upper),
        Rule::Fixed => (forecast, forecast),
    })
}

/// Where `value` sits on an ownership strip, or a pick line on the entry form, in percent. Under,
/// In range and Over take a third each, and the outer thirds reach three range widths, at least
/// 3 units, past the bounds.
pub(crate) fn strip_position(value: f64, low: f64, high: f64) -> f64 {
    let third = 100.0 / 3.0;
    let past = |miss: f64| (miss / (3.0 * (high - low)).max(3.0)).min(1.0) * third * 0.9;
    if value < low {
        third - past(low - value)
    } else if value > high {
        2.0 * third + past(value - high)
    } else if high > low {
        third + (value - low) / (high - low) * third
    } else {
        50.0
    }
}

/// A pick as its tips say it: `Under 73.4°F`, `In range 73.4–76.0°F` or `Exactly 71°F`.
pub fn pick_text(
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
    pick: &ValueOptions,
) -> String {
    let target = format::pick_target(metric, forecast, rule, pick);
    match pick {
        ValueOptions::Par => format!("{} {target}", format::pick_word(pick, rule)),
        _ => target,
    }
}

/// A bound under the strip: `70°`, or `73.4°` when it has tenths.
pub fn bound(metric: Metric, value: f64) -> String {
    let unit = metric.short_unit();
    if (value - value.round()).abs() < 0.05 {
        format!("{value:.0}{unit}")
    } else {
        format!("{value:.1}{unit}")
    }
}

/// Two people, beside a share of the entries.
fn people() -> Markup {
    html! {
        svg class="people" viewBox="0 0 16 12" aria-hidden="true" {
            circle cx="5" cy="3" r="2.4" {}
            path d="M0.5 11.5c0-2.8 2-4.6 4.5-4.6s4.5 1.8 4.5 4.6z" {}
            circle cx="11.3" cy="3.4" r="2" {}
            path d="M10.2 7.1c.4-.1.7-.1 1.1-.1 2.3 0 4.2 1.7 4.2 4.5h-4.4c0-1.8-.3-3.2-.9-4.4z" {}
        }
    }
}

pub(crate) fn lock() -> Markup {
    html! {
        svg class="lock" viewBox="0 0 12 14" aria-hidden="true" {
            path d="M3.2 6V4.2a2.8 2.8 0 0 1 5.6 0V6" fill="none" stroke="currentColor" stroke-width="1.6" {}
            rect x="1" y="6" width="10" height="7.5" rx="1.6" fill="currentColor" {}
        }
    }
}

fn scores_table(rows: Markup, live: bool) -> Markup {
    html! {
        div class="table-container" {
            table id="competitionLeaderboardData" class="table is-fullwidth is-hoverable leaderboard-table" {
                thead {
                    tr {
                        th { "Rank" }
                        th { "Player" }
                        th class="picks-column" { "Picks" }
                        th class="has-text-right" { "Points" }
                        @if live { th class="has-text-right max-column" { "Max" } }
                        th {}
                    }
                }
                tbody id="leaderboardRows" { (rows) }
            }
        }
    }
}

/// Show the signed allocation, never reconstruct refunds from the planned winner prizes.
fn refund_allocation(competition: &CompetitionView) -> Markup {
    let Some(shares) = competition
        .refund_shares
        .as_ref()
        .filter(|shares| !shares.is_empty())
    else {
        return html! { "Amounts unavailable" };
    };
    let mut amounts = std::collections::BTreeMap::<u64, usize>::new();
    for amount in shares {
        *amounts.entry(*amount).or_default() += 1;
    }
    html! {
        @if amounts.len() == 1 {
            (sats(shares[0])) " per entry"
        } @else {
            @for (amount, count) in amounts.iter().rev() {
                span class="refund-share" {
                    (count) " " (if *count == 1 { "entry" } else { "entries" }) " × " (sats(*amount))
                }
            }
        }
    }
}

/// What happened to the entry fees of a competition that didn't fill. Escrowed fees can't
/// move until their escrows' refund locktime, so until then it says when they will. Fees whose
/// refund an operator wrote off, or whose Lightning payment was settled, are no longer counted
/// as owed, but are said to be, with where to ask about them.
fn refund_note(competition: &CompetitionView, now: OffsetDateTime) -> Markup {
    let progress = competition.refunds;
    let returned = progress.refunded + progress.released;
    let kept = progress.paid().saturating_sub(returned);
    html! {
        @match competition.refunds(now) {
            Refunds::Nothing => { "No entry fees were paid." }
            Refunds::Partly if progress.written_off > 0 => {
                "Refunds are finished: " (returned) " of " (progress.paid()) " paid entry fees \
                 were returned; the operator closed the other " (kept) ", which could not be \
                 refunded automatically. If one of them is yours, contact us."
            }
            Refunds::Partly => {
                "Refunds are finished: " (returned) " of " (progress.paid()) " paid entry fees \
                 were returned; the other " (kept) " could not be refunded automatically. If one \
                 of them is yours, contact us."
            }
            Refunds::Done => { "Every entry fee has been returned." }
            Refunds::Locked(at) => {
                "Entry fees go back to the refund destination shown when entering. Refunds open "
                (format::time(at, TimeStyle::DateTime)) ", when the escrows holding them unlock."
            }
            Refunds::Pending if progress.escrowed > 0 => {
                "Refunding… Entry fees go back to the refund destination shown when entering: "
                (progress.refunded) " of " (progress.escrowed) " paid entry fees returned so far."
            }
            Refunds::Pending if progress.held > 0 && competition.phase != Phase::Unfilled => {
                "Refunding… Held entry fees go back to their payers: " (progress.released) " of "
                (progress.held) " released so far."
            }
            Refunds::Pending => {
                "Entry fees go back to the refund destination shown when entering once it is cancelled."
            }
        }
    }
}

/// The rows of the leaderboard's table. Entries of a competition that didn't run are listed
/// without a rank or score. `paid` is how many of the first rows, in payout order, the final
/// result pays: none until it is in. `money` is what each place's prize would pay now: a line
/// under those rows marks them, and says when a tie runs across it.
#[cfg(test)]
fn leaderboard_rows(rows: &[LeaderboardRow], scored: bool, paid: usize, money: &[u64]) -> Markup {
    leaderboard_rows_with_rules(rows, scored, paid, money, ScoringRules::Lines)
}

pub fn leaderboard_rows_with_rules(
    rows: &[LeaderboardRow],
    scored: bool,
    paid: usize,
    money: &[u64],
    scoring_rules: ScoringRules,
) -> Markup {
    // Until someone scores, everyone would share first place: no ranks yet.
    let ranked = scored && rows.iter().any(|row| row.score != 0);
    let columns = if rows.iter().any(|row| row.max.is_some()) {
        6
    } else {
        5
    };
    // With any avatar on the board, every row keeps room for one, so the badges still line up.
    let avatars = rows.iter().any(|row| row.avatar.is_some());
    let places = money.len();
    let line = (ranked && places > 0 && rows.len() > places).then_some(places);
    let tied = line.is_some_and(|line| rows[line - 1].score == rows[line].score);
    html! {
        @for (position, row) in rows.iter().enumerate() {
            @let more = position >= FIRST_ROWS;
            (leaderboard_row(row, scored, ranked, avatars, position < paid, more, line.and_then(|_| money.get(position).copied()), scoring_rules))
            @if line == Some(position + 1) {
                tr class={ "money-line" @if more { " is-more" } } aria-hidden="true" {
                    td colspan=(columns) {
                        span {
                            "In the money · " (places) " "
                            (if places == 1 { "place" } else { "places" }) " paid"
                            @if tied { " · Tie at " (ordinal(places)) ": the earliest entry is paid" }
                        }
                    }
                }
            }
        }
        @if rows.is_empty() {
            tr {
                td colspan=(columns) class="empty-state" {
                    "No scores yet: they appear once the oracle has the entries."
                }
            }
        }
    }
}

/// A click anywhere on the row opens the entry's picks; the Picks button's click reaches the
/// row. `money`: what the prizes would pay this entry if the result were the scores now.
#[allow(clippy::too_many_arguments)]
fn leaderboard_row(
    row: &LeaderboardRow,
    scored: bool,
    ranked: bool,
    avatars: bool,
    paid: bool,
    more: bool,
    money: Option<u64>,
    scoring_rules: ScoringRules,
) -> Markup {
    html! {
        tr class={ "is-clickable" @if money.is_some() { " is-in-the-money" } @if more { " is-more" } } data-owner=(row.owner)
           hx-get=(detail_url(&row.entry_id)) hx-target="#entryValues" hx-swap="innerHTML"
           "hx-status:500"="swap:innerHTML" {
            td data-label="Rank" class="rank-cell" {
                @if ranked { (row.rank) } @else { "—" }
                @if paid { " " span class="paid-badge" { "Paid" } }
            }
            td data-label="Player" {
                span class="player" {
                    button type="button" class="player-name player-picks-trigger" title=(row.player)
                           aria-label=(format!("View picks for {}", row.player)) { (row.player) }
                    @if avatars {
                        span class="player-avatar" {
                            @if let Some(avatar) = row.avatar.as_deref().and_then(assets::avatar) {
                                (avatar_image(avatar, ""))
                            }
                        }
                    }
                }
                @if let Some(amount) = money.filter(|_| !paid) { span class="money-badge" { (sats(amount)) } }
                span class="you-badge" { "You" }
            }
            td data-label="Picks" class="picks-column" {
                @if !row.picks.is_empty() {
                    span class="pick-squares" role="img"
                         aria-label=(pick_summary(&row.picks)) {
                        // Focusable without a tab stop each, so a tap shows the tip.
                        @for square in &row.picks {
                            @let tip = if square.captain {
                                format!("★ 2× {} · {}", square.pick, square.mark.label())
                            } else {
                                format!("{} · {}", square.pick, square.mark.label())
                            };
                            i class={ (square.mark.class()) @if square.captain { " is-captain" } } tabindex="-1"
                              data-tip=(tip) {}
                        }
                    }
                }
            }
            td data-label="Points" class="has-text-right points-cell" {
                @if scored {
                    (scoring_rules.format_score(row.score.max(0) as u64))
                } @else {
                    "not scored"
                }
            }
            @if let Some(max) = row.max {
                td data-label="Max" class="has-text-right max-column" {
                    (scoring_rules.format_points(max.max(0) as u64)) @if scoring_rules == ScoringRules::ShowdownAdjusted { " pts" }
                }
            }
            td class="has-text-right" {
                button type="button" class="button is-small is-text picks-button" { "Picks" }
            }
        }
    }
}

/// `4 locked in, 1 out, 4 still open`, for a screen reader.
fn pick_summary(picks: &[PickSquare]) -> String {
    let count = |marks: &[PickMark]| {
        picks
            .iter()
            .filter(|square| marks.contains(&square.mark))
            .count()
    };
    let right = count(&[PickMark::Right]);
    let wrong = count(&[PickMark::Wrong]);
    let void = count(&[PickMark::Void]);
    let open = picks.len() - right - wrong - void;
    if void > 0 {
        return format!("{right} locked in, {wrong} out, {void} void, {open} still open");
    }
    format!("{right} locked in, {wrong} out, {open} still open")
}

/// Live season standings and round schedule for a Streak competition, then how everyone picked
/// each round once its picks locked. `owners`: entry id to the tag the browser matches to mark
/// the viewer's own rows. `cities`: station id to the city players know.
pub fn streak_board(
    competition: &CompetitionView,
    rounds: &EventRoundsResponse,
    player_names: &std::collections::HashMap<Uuid, String>,
    owners: &std::collections::HashMap<Uuid, String>,
    cities: &std::collections::HashMap<String, String>,
    now: OffsetDateTime,
) -> Markup {
    use coordinator_core::oracle::{StreakEliminationReason, StreakPickOutcome, StreakRoundStatus};
    let config = rounds.streak;
    // A queued season already takes picks before the oracle has any standings.
    if rounds.standings.is_empty() {
        return html! {
            div id="leaderboardScores" class="streak-board" data-competition-id=(competition.id) {
                p class="box" {
                    @if competition.phase == Phase::Upcoming {
                        "Standings start with the season on "
                        (format::zoned_time(competition.start, TimeStyle::DateTime)) "."
                    } @else {
                        "Standings are unavailable."
                    }
                }
            }
        };
    }
    let alive_count = rounds.standings.iter().filter(|s| s.alive).count();
    let survivor = config.strikes_allowed > 0;
    let total_players = rounds.standings.len();
    let current = rounds
        .current_round
        .and_then(|rn| rounds.rounds.iter().find(|r| r.round_number == rn));

    let mut ranked = rounds.standings.clone();
    ranked.sort_by(|a, b| {
        let alive_a = config.strikes_allowed > 0 && a.alive;
        let alive_b = config.strikes_allowed > 0 && b.alive;
        alive_b
            .cmp(&alive_a)
            .then_with(|| b.best_streak.cmp(&a.best_streak))
            .then_with(|| b.best_margin.cmp(&a.best_margin))
            .then_with(|| a.entry_id.cmp(&b.entry_id))
    });

    html! {
        div id="leaderboardScores" class="streak-board" data-competition-id=(competition.id) {
            div class="box mb-4" {
                p class="has-text-weight-semibold mb-2" {
                    (config.mode_label()) " · " (config.total_rounds) " rounds · "
                    (alive_count) " of " (total_players) " surviving"
                }
                @if let Some(round) = current {
                    p class="is-size-7" {
                        "Round " (round.round_number) " of " (config.total_rounds) ": "
                        @match round.status {
                            StreakRoundStatus::Open => {
                                "picks close in "
                                (format::duration(round.start_observation_date - now))
                                ", " (format::zoned_time(round.start_observation_date, TimeStyle::DateTime))
                            }
                            StreakRoundStatus::Locked => {
                                "picks are locked. Results come after "
                                (format::zoned_time(round.end_observation_date, TimeStyle::DateTime))
                            }
                            StreakRoundStatus::Upcoming if round.round_number == 1 => {
                                "picks close " (format::zoned_time(round.start_observation_date, TimeStyle::DateTime))
                            }
                            StreakRoundStatus::Upcoming => {
                                "opens " (format::zoned_time(round.open_at, TimeStyle::DateTime))
                            }
                            StreakRoundStatus::Settled => { "results are in" }
                        }
                    }
                } @else {
                    p class="is-size-7" { "Season complete." }
                }
            }

            div class="table-container" {
                table class="table is-fullwidth is-striped is-hoverable" {
                    thead {
                        tr {
                            th { "#" }
                            th { "Player" }
                            th { "Status" }
                            @if config.strikes_allowed > 1 {
                                th { "Strikes" }
                            }
                            // A wrong pick in a Survivor pool costs a strike without resetting the
                            // streak, so its streak is the player's right picks.
                            @if survivor {
                                th { "Right picks" }
                            } @else {
                                th { "Streak now" }
                                th { "Best streak" }
                            }
                            th { "Margin" (tip("How far the counted right picks cleared their lines, added up. It breaks ties.")) }
                            th { "Rounds" }
                        }
                    }
                    tbody {
                        @for (idx, s) in ranked.iter().enumerate() {
                            @let name = player_names
                                .get(&s.entry_id)
                                .cloned()
                                .unwrap_or_else(|| format!("{}…", &s.entry_id.to_string()[..8]));
                            tr class=[(idx >= FIRST_ROWS).then_some("is-more")] data-owner=[owners.get(&s.entry_id)] {
                                td { (idx + 1) }
                                td { (name) span class="you-badge" { "You" } }
                                td {
                                    @if s.alive {
                                        span class="tag is-success is-light" { "Alive" }
                                    } @else {
                                        span class="tag is-danger is-light" {
                                            "Out in Round " (s.eliminated_round.unwrap_or(0))
                                            @match s.elimination_reason {
                                                Some(StreakEliminationReason::MissedPick) => { " · no pick" }
                                                Some(StreakEliminationReason::Loss) => { " · wrong pick" }
                                                None => {}
                                            }
                                        }
                                    }
                                }
                                @if config.strikes_allowed > 1 {
                                    td { (s.strikes) " / " (config.strikes_allowed) }
                                }
                                @if !survivor {
                                    td { (s.current_streak) "w" }
                                }
                                td { strong { (s.best_streak) @if !survivor { "w" } } }
                                td { (format!("+{}.{}", s.best_margin / 10, s.best_margin % 10)) }
                                td {
                                    @for round in &rounds.rounds {
                                        @if round.status == StreakRoundStatus::Settled {
                                            @let pick = round.picks.iter().find(|p| p.entry_id == s.entry_id);
                                            @match pick.map(|p| p.outcome) {
                                                Some(StreakPickOutcome::Win) => {
                                                    span class="tag is-success is-small mr-1" { "W" }
                                                }
                                                Some(StreakPickOutcome::Loss) => {
                                                    span class="tag is-danger is-small mr-1" { "L" }
                                                }
                                                Some(StreakPickOutcome::Push) => {
                                                    span class="tag is-warning is-small mr-1" { "P" }
                                                }
                                                _ => {
                                                    span class="tag is-light is-small mr-1" { "—" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            (show_all(ranked.len()))
            (crowd_split(rounds, cities))
        }
    }
}

/// How everyone picked each round whose picks have locked, newest first: for each forecast
/// picked, the share that took each side, and once settled, which sides won. Picks stay private
/// while a round takes them, so nobody can follow the crowd.
fn crowd_split(
    rounds: &EventRoundsResponse,
    cities: &std::collections::HashMap<String, String>,
) -> Markup {
    let shown: Vec<_> = rounds
        .rounds
        .iter()
        .rev()
        .filter(|round| !round.status.private_picks() && !round.picks.is_empty())
        .collect();
    if shown.is_empty() {
        return html! {};
    }
    html! {
        section class="streak-split" {
            h2 class="title is-5" { "How everyone picked" }
            @for round in shown {
                div class="streak-split-round" {
                    p class="streak-split-head" {
                        b { "Round " (round.round_number) }
                        " · " (picks(round.picks.len()))
                        @if round.status != StreakRoundStatus::Settled { " · results to come" }
                    }
                    ul {
                        @for split in Split::of(round) {
                            li {
                                span class="streak-split-what" {
                                    (cities.get(&split.target).map_or(split.target.as_str(), String::as_str))
                                    " " (split.metric.label())
                                }
                                span class="streak-split-bar" style=(format!("--share: {}%", split.warm_share())) aria-hidden="true" {}
                                @for (warm, share, won) in [
                                    (true, split.warm_share(), split.won.map(|(warm, _)| warm)),
                                    (false, 100 - split.warm_share(), split.won.map(|(_, cool)| cool)),
                                ] {
                                    span class=(if warm { "streak-split-side is-warm" } else { "streak-split-side is-cool" }) {
                                        (format::streak_word(split.metric, warm)) " " b { (share) "%" }
                                        @if won == Some(true) {
                                            " " span class="streak-split-won" { "won" }
                                        }
                                    }
                                }
                                small { (picks((split.warm + split.cool) as usize)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn picks(count: usize) -> String {
    format!("{count} {}", if count == 1 { "pick" } else { "picks" })
}

/// One forecast's picks in a round: how many took the warm side and the cool side, and once
/// the round has its reading, whether each side won.
struct Split {
    target: String,
    metric: Metric,
    warm: u32,
    cool: u32,
    won: Option<(bool, bool)>,
}

impl Split {
    /// The round's forecasts that were picked, most picked first.
    fn of(round: &StreakRoundView) -> Vec<Self> {
        let mut splits: Vec<Self> = vec![];
        for pick in &round.picks {
            let Some(metric) = Metric::ALL
                .into_iter()
                .find(|metric| metric.id() == pick.metric)
            else {
                continue;
            };
            let at = match splits
                .iter()
                .position(|split| split.target == pick.target && split.metric == metric)
            {
                Some(at) => at,
                None => {
                    splits.push(Self {
                        target: pick.target.clone(),
                        metric,
                        warm: 0,
                        cool: 0,
                        won: won(round, &pick.target, metric),
                    });
                    splits.len() - 1
                }
            };
            match pick.prediction {
                StreakPrediction::NotUnder => splits[at].warm += 1,
                StreakPrediction::NotOver => splits[at].cool += 1,
            }
        }
        splits.sort_by_key(|split| std::cmp::Reverse(split.warm + split.cool));
        splits
    }

    fn warm_share(&self) -> u32 {
        (f64::from(self.warm) * 100.0 / f64::from(self.warm + self.cool)).round() as u32
    }
}

/// Which sides of `metric` at `target` won `round`, warm then cool: both when the reading lands
/// in range. `None` until the round has its reading.
fn won(round: &StreakRoundView, target: &str, metric: Metric) -> Option<(bool, bool)> {
    let line = round
        .lines
        .iter()
        .find(|line| line.target == target && line.metric == metric.id())?;
    let reading = round
        .readings
        .iter()
        .find(|reading| reading.target == target && reading.metric == metric.id())?;
    let rule = Rule::Line {
        lower: line.lower,
        upper: line.upper,
    };
    let landed = side(Some(rule), metric, reading.baseline, reading.observed)?;
    Some((landed != Ordering::Less, landed != Ordering::Greater))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::competitions::tests::{view, NOW};

    fn row(entry_id: &str, player: &str, score: i32, rank: usize) -> LeaderboardRow {
        LeaderboardRow {
            rank,
            entry_id: entry_id.to_owned(),
            player: player.to_owned(),
            avatar: None,
            owner: format!("owner-{player}"),
            score,
            picks: vec![],
            max: None,
        }
    }

    #[test]
    fn opening_streak_has_one_personal_picker_and_waits_for_real_standings() {
        use coordinator_core::oracle::{EventRoundsResponse, ScoringRules, StreakConfig};
        let mut game = view("season", Phase::Upcoming, 60);
        assert!(leaderboard(&game, NOW).into_string().contains("Make picks"));
        game.scoring_rules = ScoringRules::Streak;
        game.name = Some("Weekly Weather".into());
        let page = leaderboard(&game, NOW).into_string();
        assert!(page.contains("Weekly Weather"));
        assert!(page.contains(r#"data-streak-signup="/competitions/season/entry-form""#));
        assert!(!page.contains("Make picks"));
        game.can_enter = false;
        assert!(!leaderboard(&game, NOW)
            .into_string()
            .contains("data-streak-signup"));

        let rounds = EventRoundsResponse {
            event_id: Uuid::now_v7(),
            streak: StreakConfig {
                total_rounds: 12,
                round_interval_secs: 604800,
                observation_window_secs: 86400,
                strikes_allowed: 1,
                pick_mode: Default::default(),
            },
            current_round: Some(1),
            standings: vec![],
            rounds: vec![],
        };
        let board = streak_board(
            &game,
            &rounds,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            NOW,
        )
        .into_string();
        assert!(board.contains("Standings start with the season"));
        assert!(!board.contains("0 of 0"));
        assert!(!board.contains("<table"));
    }

    #[test]
    fn a_long_survivor_board_shows_the_top_rows_until_show_all() {
        use coordinator_core::oracle::{StreakConfig, StreakStanding};
        let standing = |best_streak| StreakStanding {
            entry_id: Uuid::now_v7(),
            alive: true,
            strikes: 0,
            current_streak: best_streak,
            current_margin: 0,
            best_streak,
            best_margin: 0,
            eliminated_round: None,
            elimination_reason: None,
        };
        let mut rounds = EventRoundsResponse {
            event_id: Uuid::now_v7(),
            streak: StreakConfig {
                total_rounds: 12,
                round_interval_secs: 604800,
                observation_window_secs: 86400,
                strikes_allowed: 1,
                pick_mode: Default::default(),
            },
            current_round: None,
            standings: (1..=12).map(standing).collect(),
            rounds: vec![],
        };
        // The fewest right picks, so the last row.
        let owners =
            std::collections::HashMap::from([(rounds.standings[0].entry_id, "tag".to_string())]);
        let board = |rounds: &EventRoundsResponse| {
            streak_board(
                &view("season", Phase::Live, -60),
                rounds,
                &Default::default(),
                &owners,
                &Default::default(),
                NOW,
            )
            .into_string()
        };
        let long = board(&rounds);
        assert_eq!(long.matches(r#"class="is-more""#).count(), 2);
        assert!(long.contains(r#"<tr class="is-more" data-owner="tag"><td>12</td>"#));
        assert!(long.contains("Show all 12 entries"));

        rounds.standings.truncate(FIRST_ROWS);
        assert!(!board(&rounds).contains("show-all-rows"));
    }

    #[test]
    fn a_locked_round_shows_how_everyone_picked_and_which_side_won() {
        use coordinator_core::oracle::{
            OracleLine, StreakConfig, StreakPickOutcome, StreakReading, StreakRoundPick,
            StreakStanding,
        };
        let pick = |round_number, target: &str, metric: &str, prediction| StreakRoundPick {
            round_number,
            entry_id: Uuid::now_v7(),
            target: target.into(),
            metric: metric.into(),
            prediction,
            submitted_at: NOW,
            outcome: StreakPickOutcome::Pending,
            margin_tenths: 0,
        };
        let round = |round_number, status, picks| StreakRoundView {
            round_number,
            status,
            open_at: NOW,
            start_observation_date: NOW,
            end_observation_date: NOW,
            settled_at: None,
            lines: vec![OracleLine {
                target: "KORD".into(),
                metric: "temp_high".into(),
                lower: -1.0,
                upper: 1.0,
                window_hours: 24,
            }],
            readings: vec![StreakReading {
                target: "KORD".into(),
                metric: "temp_high".into(),
                baseline: Some(40.0),
                observed: Some(41.5),
            }],
            picks,
        };
        let warm = StreakPrediction::NotUnder;
        let cool = StreakPrediction::NotOver;
        let rounds = EventRoundsResponse {
            event_id: Uuid::now_v7(),
            streak: StreakConfig {
                total_rounds: 12,
                round_interval_secs: 604800,
                observation_window_secs: 86400,
                strikes_allowed: 1,
                pick_mode: Default::default(),
            },
            current_round: Some(2),
            standings: vec![StreakStanding {
                entry_id: Uuid::now_v7(),
                alive: true,
                strikes: 0,
                current_streak: 1,
                current_margin: 5,
                best_streak: 1,
                best_margin: 5,
                eliminated_round: None,
                elimination_reason: None,
            }],
            rounds: vec![
                round(
                    1,
                    StreakRoundStatus::Settled,
                    vec![
                        pick(1, "KORD", "temp_high", warm),
                        pick(1, "KDEN", "wind_speed", cool),
                        pick(1, "KORD", "temp_high", warm),
                        pick(1, "KORD", "temp_high", cool),
                    ],
                ),
                round(
                    2,
                    StreakRoundStatus::Open,
                    vec![pick(2, "KORD", "temp_low", warm)],
                ),
            ],
        };
        let cities = std::collections::HashMap::from([("KORD".to_string(), "Chicago".to_string())]);
        let board = streak_board(
            &view("season", Phase::Live, -60),
            &rounds,
            &Default::default(),
            &Default::default(),
            &cities,
            NOW,
        )
        .into_string();
        let split = &board[board.find("How everyone picked").expect(&board)..];
        assert!(split.contains("Round 1</b> · 4 picks"), "{split}");
        assert!(
            !split.contains("Round 2"),
            "an open round's picks stay private"
        );
        let chicago = &split[split.find("Chicago High").unwrap()..split.find("KDEN").unwrap()];
        assert!(
            chicago.contains("Warmer <b>67%</b> <span class=\"streak-split-won\">won</span>"),
            "{chicago}"
        );
        assert!(
            chicago.contains("Cooler <b>33%</b></span>"),
            "a reading over the range: {chicago}"
        );
        assert!(chicago.contains("3 picks"));
        assert!(
            split.contains("Calmer <b>100%</b></span>"),
            "no reading, no result: {split}"
        );
        assert!(
            split.find("Chicago High") < split.find("KDEN"),
            "most picked first"
        );
    }

    #[test]
    fn a_funded_contract_names_its_funding_output() {
        use crate::pages::competitions::FundingView;
        let mut competition = view("c1", Phase::Live, -5);
        assert!(!leaderboard(&competition, NOW)
            .into_string()
            .contains("Contract funding"));

        let outpoint = format!("{}:1", "f".repeat(64));
        competition.funding = Some(FundingView {
            outpoint: outpoint.clone(),
            url: Some(format!("https://mempool.example/tx/{}", "f".repeat(64))),
        });
        let html = leaderboard(&competition, NOW).into_string();
        assert!(html.contains("Contract funding: "));
        assert!(html.contains(&format!(r#"data-copy="{outpoint}""#)));
        assert!(html.contains(&format!(
            r#"href="https://mempool.example/tx/{}""#,
            "f".repeat(64)
        )));

        // Without an explorer, the outpoint is there to copy.
        competition.funding.as_mut().unwrap().url = None;
        let html = leaderboard(&competition, NOW).into_string();
        assert!(html.contains(&format!(r#"data-copy="{outpoint}""#)));
        assert!(!html.contains("explorer-link"));
    }

    #[test]
    fn the_page_shows_the_pot_and_prizes_and_loads_its_rows() {
        let mut competition = view("c1", Phase::Scored, -60);
        competition.paid_places = 2;
        let html = leaderboard(&competition, NOW).into_string();
        assert!(html.contains("15,000 sats"));
        assert!(html.contains("1st 10,500 sats"));
        assert!(html.contains("2nd 4,500 sats"));
        assert!(!html.contains("(70%)"));
        assert!(html.contains(r#"hx-get="/competitions/c1/leaderboard/rows""#));
        assert!(
            html.contains(r#"hx-trigger="load""#),
            "a finished board loads once"
        );
        assert!(html.contains("Loading scores"));
        // The tie rule and what a row does are on the help page, not under the table.
        assert!(!html.contains("earlier entry is paid") && !html.contains("Select an entry"));
        let one = leaderboard(&view("c1", Phase::Scored, -60), NOW).into_string();
        assert!(one.contains("Winner takes all") && !one.contains("1st"));
    }

    /// Past its signing time without a result, the page says so in one line, with when the
    /// pot goes back if none comes. Until then, and once the result is in, it says nothing.
    #[test]
    fn a_late_result_says_when_the_pot_is_shared_back() {
        // Ended ten minutes after its start; signing was due five minutes after that.
        let mut late = view("c1", Phase::AwaitingResult, -60);
        late.expiry = Some(NOW + time::Duration::hours(23));
        let html = leaderboard(&late, NOW).into_string();
        assert!(
            html.contains("Results are late. If none arrive by <time"),
            "{html}"
        );
        assert!(html.contains(r#"datetime="2026-09-25T11:00:00Z""#));
        assert!(html.contains("the pot is shared back among the entries."));
        for jargon in ["oracle", "attest", "expir", "contract", "refund"] {
            let notice = &html[html.find("Results are late").unwrap()..];
            let notice = &notice[..notice.find("</p>").unwrap()];
            assert!(
                !notice.to_lowercase().contains(jargon),
                "{jargon}: {notice}"
            );
        }

        late.expiry = None;
        let html = leaderboard(&late, NOW).into_string();
        assert!(html.contains("Results are late. If none arrive, the pot is shared back"));

        let due_soon = view("c1", Phase::AwaitingResult, -14);
        assert!(!leaderboard(&due_soon, NOW)
            .into_string()
            .contains("Results are late"));
        let scored = view("c1", Phase::Scored, -60);
        assert!(!leaderboard(&scored, NOW)
            .into_string()
            .contains("Results are late"));
    }

    #[test]
    fn a_one_pool_queue_shows_how_its_prizes_split() {
        let html =
            leaderboard(&crate::pages::competitions::tests::twenty_seats(4), NOW).into_string();
        assert!(html.contains("1st 70% · 2nd 30%"), "{html}");
        assert!(html.contains("Under 10 players: winner takes all"));
        assert!(html.contains("4 of 20 seats filled · 16 left"));
        assert!(html.contains(r#"data-tip="Up to 20 players, all in one pool.""#));

        let mut one = crate::pages::competitions::tests::twenty_seats(4);
        one.paid_places = 1;
        let html = leaderboard(&one, NOW).into_string();
        assert!(html.contains("Winner takes all"), "{html}");
        assert!(!html.contains("Under 10 players"));
    }

    #[test]
    fn a_queue_shows_how_many_entered_and_links_its_pools_once_split() {
        use crate::pages::competitions::{
            tests::{queued, POOL},
            PoolLink,
        };
        let queue = queued("q", 40);
        let waiting = leaderboard(&queue, NOW).into_string();
        assert!(waiting.contains("40 entered"));
        assert!(waiting.contains("100,000 sats per pool"));
        assert!(waiting
            .contains(r#"data-tip="Players are split into pools of up to 25 at the start.""#));
        assert!(
            waiting.contains("Each pool&#39;s winner") || waiting.contains("Each pool's winner")
        );
        assert!(!waiting.contains(" of 3"));
        assert!(waiting.contains("/competitions/q/leaderboard/rows"));

        let mut split = queue;
        split.phase = Phase::Unfilled;
        split.can_enter = false;
        if let Queue::Queued(queue) = &mut split.queue {
            queue.pools = vec![PoolLink {
                id: POOL.into(),
                index: Some(0),
                size: Some(20),
            }];
        }
        let html = leaderboard(&split, NOW).into_string();
        assert!(html.contains(&format!(r#"href="/competitions/{POOL}/leaderboard""#)));
        assert!(html.contains("Pool 1</a> · 20 players"), "{html}");
        // Loaded again, signed when logged in, to mark the player's pool.
        assert!(html.contains(r#"hx-get="/competitions/q/pools""#));
        assert!(html.contains(r#"hx-trigger="load, fw:login from:body, fw:logout from:body""#));
        assert!(!html.contains("Your pool"));
        assert!(
            !html.contains("leaderboard/rows"),
            "the scores are the pools'"
        );
        assert!(!html.contains("did not run") && !html.contains("Too few"));
    }

    #[test]
    fn the_players_pool_is_marked_and_the_marked_list_does_not_reload_itself() {
        use crate::pages::competitions::tests::POOL;
        const OTHER: &str = "01a0c226-0000-7000-8000-000000000002";
        let queue = QueueView {
            min_players: Some(2),
            max_players: 25,
            entries: Some(40),
            max_entries: None,
            held: None,
            pools: [POOL, OTHER]
                .into_iter()
                .enumerate()
                .map(|(index, id)| PoolLink {
                    id: id.into(),
                    index: Some(index as u64),
                    size: Some(20),
                })
                .collect(),
        };
        let mine = [Uuid::parse_str(OTHER).unwrap()];
        let html = queue_pools("q", &queue, Some(&mine)).into_string();
        assert_eq!(html.matches("Your pool").count(), 1);
        assert!(
            html.contains(r#"<li class="is-own"><a href="/competitions/01a0c226-0000-7000-8000-000000000002/leaderboard""#),
            "{html}"
        );
        assert!(html.contains(r#"hx-trigger="fw:login from:body, fw:logout from:body""#));
        assert!(!html.contains("load,"));
        let none = queue_pools("q", &queue, Some(&[])).into_string();
        assert!(!none.contains("Your pool") && !none.contains("is-own"));
    }

    #[test]
    fn a_pool_links_back_to_its_competition() {
        use crate::pages::competitions::PoolOf;
        let mut pool = view("p", Phase::Live, -5);
        pool.queue = Queue::Pool(PoolOf {
            parent_id: "q".into(),
            index: Some(0),
        });
        let html = leaderboard(&pool, NOW).into_string();
        assert!(html.contains("Pool 1 · <a"));
        assert!(html.contains(">All pools</a>"));
        assert!(html.contains(r#"href="/competitions/q/leaderboard""#));
        assert!(html.contains("1 of 3"));
        assert!(html.contains("/competitions/p/leaderboard/rows"));
    }

    #[test]
    fn rows_show_distinct_ids_players_and_owners() {
        let rows = vec![
            row("01a0d0f5-0000-7000-8000-00000000aaaa", "alice", 20, 1),
            row(
                "01a0d0f5-0000-7000-8000-00000000bbbb",
                "npub1abcd…wxyz",
                20,
                1,
            ),
            row("01a0d0f5-0000-7000-8000-00000000cccc", "carol", 20, 1),
        ];
        let html = leaderboard_rows(&rows, true, 0, &[]).into_string();
        // Each row opens its own entry's picks, where its id is shown.
        assert!(html.contains(r#"hx-get="/entries/01a0d0f5-0000-7000-8000-00000000aaaa/detail""#));
        assert!(html.contains(r#"hx-get="/entries/01a0d0f5-0000-7000-8000-00000000bbbb/detail""#));
        assert!(html.contains(r#"data-owner="owner-alice""#));
        assert!(html.contains("npub1abcd…wxyz"));
        assert!(!html.contains("No scores yet"));
        assert!(leaderboard_rows(&[], true, 0, &[])
            .into_string()
            .contains("No scores yet"));
    }

    #[test]
    fn an_avatar_follows_its_players_name_and_every_row_keeps_room_for_one() {
        let mut alice = row("01a0d0f5-0000-7000-8000-00000000aaaa", "alice", 20, 1);
        alice.avatar = Some("moon-full-moon".into());
        let bob = row("01a0d0f5-0000-7000-8000-00000000bbbb", "bob", 10, 2);
        let html = leaderboard_rows(&[alice, bob.clone()], true, 0, &[]).into_string();
        assert!(html.contains(r#"<img src="/assets/avatar-moon-full-moon."#));
        assert_eq!(html.matches("<picture>").count(), 1);
        assert_eq!(html.matches(r#"class="player-avatar""#).count(), 2);
        // A board with no avatars keeps no room for them.
        let plain = leaderboard_rows(&[bob], true, 0, &[]).into_string();
        assert!(!plain.contains("player-avatar"));
    }

    /// A line runs under the places the prizes would pay now, saying so when a tie crosses it;
    /// the rows above it are marked.
    #[test]
    fn the_money_line_runs_under_the_paid_places_and_says_when_a_tie_crosses_it() {
        let rows = vec![
            row("e1", "amy", 40, 1),
            row("e2", "bob", 30, 2),
            row("e3", "cal", 30, 2),
            row("e4", "dee", 10, 4),
        ];
        let html = leaderboard_rows(&rows, true, 0, &[7_000, 3_000]).into_string();
        let line = html.find("money-line").unwrap();
        assert!(html.find("/entries/e2/detail").unwrap() < line);
        assert!(line < html.find("/entries/e3/detail").unwrap());
        assert!(html.contains("2 places paid · Tie at 2nd: the earliest entry is paid"));
        // Each row above the line shows what it would win now, in payout order.
        assert_eq!(html.matches("money-badge").count(), 2);
        assert!(
            html.contains(r#"<span class="money-badge">7,000 sats</span>"#),
            "{html}"
        );
        assert!(html.contains(r#"<span class="money-badge">3,000 sats</span>"#));

        let untied = leaderboard_rows(&rows[2..], true, 0, &[7_000]).into_string();
        assert!(untied.contains("1 place paid<") && !untied.contains("Tie at"));
        // Nobody ranked yet, or no more rows than places: no line.
        assert!(!leaderboard_rows(&rows, false, 0, &[7_000, 3_000])
            .into_string()
            .contains("money-line"));
        assert!(!leaderboard_rows(&rows[..2], true, 0, &[7_000, 3_000])
            .into_string()
            .contains("money-line"));
    }

    /// Once picks are public, each row's split shows as shares under a strip of the sides, its
    /// bounds and the reading so far marked; a reading that can't leave its side is locked.
    #[test]
    fn pick_ownership_shows_each_sides_share_under_the_reading_so_far() {
        let row = Ownership {
            station_id: "KORD".into(),
            city: Some("Chicago, IL".into()),
            metric: Metric::TempHigh,
            forecast: Some(77.0),
            observed: Some(76.4),
            rule: Some(Rule::Line {
                lower: -1.0,
                upper: 1.0,
            }),
            counts: [1, 2, 0],
            right: Some(1),
            locked: false,
        };
        let html = ownership(std::slice::from_ref(&row)).into_string();
        assert!(html.contains("Chicago, IL"));
        assert!(
            html.contains(r#"aria-label="Highest so far 76°, In range""#),
            "{html}"
        );
        assert!(html.contains(r#"x="33.3%" y="47">76°</text>"#), "{html}");
        assert!(html.contains(r#"x="66.7%" y="47">78°</text>"#));
        // 76.4 is 0.4 into a 2° range: 33.3% + 0.2 of a third.
        assert!(html.contains(r#"x1="40.0%""#), "{html}");
        assert!(html.contains(">76°</text>"));
        assert!(html.contains(r#"<span class="is-par is-on">"#));
        // Each side's share, with no tip.
        assert!(html.contains("</svg>33%</span>") && html.contains("</svg>67%</span>"));
        assert!(!html.contains("data-tip"), "{html}");
        assert_eq!(html.matches("ownership-share is-on").count(), 1);
        assert!(!html.contains("Locked in"));

        let locked = ownership(&[Ownership {
            observed: Some(79.0),
            right: Some(2),
            locked: true,
            ..row.clone()
        }])
        .into_string();
        assert!(locked.contains(r#"class="ownership-row is-locked""#));
        assert!(locked.contains("</svg>Locked in</span>"));
        assert!(locked.contains(r#"aria-label="Highest so far 79°, Over, locked in""#));
        assert!(locked.contains("1 of 1 locked in"));

        // A city's rows share one card, which names it once.
        let cities = ownership(&[
            row.clone(),
            Ownership {
                metric: Metric::TempLow,
                ..row.clone()
            },
            Ownership {
                station_id: "KJFK".into(),
                city: None,
                ..row
            },
        ])
        .into_string();
        assert_eq!(cities.matches("ownership-city").count(), 2);
        assert_eq!(cities.matches("Chicago, IL").count(), 1);
        assert_eq!(cities.matches(r#"class="ownership-row""#).count(), 3);
        assert!(cities.contains(r#"<h3 class="ownership-name">KJFK</h3>"#));
    }

    #[test]
    fn many_cities_page_six_at_a_time() {
        let rows: Vec<Ownership> = (0..9)
            .map(|city| Ownership {
                station_id: format!("K{city:03}"),
                city: None,
                metric: Metric::TempHigh,
                forecast: Some(77.0),
                observed: None,
                rule: None,
                counts: [1, 1, 1],
                right: None,
                locked: false,
            })
            .collect();
        let html = ownership(&rows).into_string();
        assert_eq!(html.matches(r#"name="ownershipPage""#).count(), 2);
        assert_eq!(html.matches(" checked").count(), 1);
        assert!(html.contains("Cities 1–6 of 9") && html.contains("Cities 7–9 of 9"));
        assert!(html.contains(r#"for="ownershipPage1">Next ›</label>"#));
        assert!(html.contains(r#"for="ownershipPage0">‹ Previous</label>"#));

        let few = ownership(&rows[..6]).into_string();
        assert!(!few.contains("ownershipPage"));
    }

    #[test]
    fn the_strip_gives_each_side_a_third_and_reaches_past_the_bounds() {
        assert_eq!(strip_position(71.0, 70.0, 72.0), 50.0);
        assert!((strip_position(70.0, 70.0, 72.0) - 100.0 / 3.0).abs() < 1e-9);
        // Past a bound by a range width, a third of the way out; far past, near the end.
        assert!((strip_position(74.0, 70.0, 72.0) - 76.67).abs() < 0.01);
        assert!((strip_position(99.0, 70.0, 72.0) - 96.67).abs() < 0.01);
        assert!((strip_position(40.0, 70.0, 72.0) - 3.33).abs() < 0.01);
        // A fixed rule's Par is one value.
        assert_eq!(strip_position(71.0, 71.0, 71.0), 50.0);
        assert_eq!(bound(Metric::TempHigh, 73.4), "73.4°");
        // A middle pick names its side, as its button does.
        let line = Some(Rule::Line {
            lower: -1.0,
            upper: 1.0,
        });
        let par = |rule| pick_text(Metric::TempHigh, Some(71.0), rule, &ValueOptions::Par);
        assert_eq!(par(line), "In range 70.0–72.0°F");
        assert_eq!(par(Some(Rule::Fixed)), "Exactly 71°F");
        assert_eq!(
            pick_text(Metric::TempHigh, Some(71.0), line, &ValueOptions::Under),
            "Under 70.0°F"
        );
        assert_eq!(bound(Metric::WindSpeed, 16.0), "16 kt");
    }

    /// Each square says which pick it is and how it stands, on hover or a tap.
    #[test]
    fn each_square_names_its_pick() {
        let mut entry = row("e1", "bob", 10, 1);
        entry.picks = vec![PickSquare {
            mark: PickMark::LeaningRight,
            pick: "Topeka, KS High · Over 72.0°F".into(),
            captain: false,
        }];
        let html = leaderboard_rows(&[entry], true, 0, &[]).into_string();
        assert!(
            html.contains(r#"<i class="is-leaning-right" tabindex="-1" data-tip="Topeka, KS High · Over 72.0°F · Right so far"></i>"#),
            "{html}"
        );
        assert!(html.contains(r#"aria-label="0 locked in, 0 out, 1 still open""#));
    }

    #[test]
    fn rows_open_the_picks_without_script_filters() {
        let html = leaderboard_rows(&[row("e1", "bob", 0, 1)], true, 0, &[]).into_string();
        assert!(html.contains(r#"hx-get="/entries/e1/detail""#));
        assert!(
            !html.contains("hx-trigger"),
            "filters need eval, which the CSP forbids"
        );
        assert!(html.contains(
            r#"<button type="button" class="button is-small is-text picks-button">Picks</button>"#
        ));
    }

    #[test]
    fn a_long_board_shows_the_top_rows_until_show_all() {
        let rows: Vec<LeaderboardRow> = (1..=20)
            .map(|rank| row(&format!("e{rank}"), "bob", 100 - rank as i32, rank))
            .collect();
        let html = leaderboard_rows(&rows, true, 0, &[]).into_string();
        assert_eq!(html.matches(r#"class="is-clickable is-more""#).count(), 10);

        let competition = view("c1", Phase::Live, -5);
        let board = LeaderboardView {
            rows,
            phase: Phase::Live,
            updated_at: None,
            any_readings: true,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let scores = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(scores.contains(r#"for="leaderboardShowAll""#));
        assert!(scores.contains("Show all 20 entries"));
        assert!(leaderboard(&competition, NOW)
            .into_string()
            .contains(r#"id="leaderboardShowAll""#));
    }

    #[test]
    fn a_live_board_shows_provisional_scores_and_refreshes_until_the_window_closes() {
        let competition = view("c1", Phase::Live, -5);
        let page = leaderboard(&competition, NOW).into_string();
        assert!(page.contains(" · ends in ") && page.contains(">5 min</span>"));
        assert!(page.contains(r#"hx-trigger="load""#));

        let board = LeaderboardView {
            rows: vec![row("e1", "bob", 30, 1)],
            phase: Phase::Live,
            updated_at: Some(NOW - time::Duration::minutes(12)),
            any_readings: true,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let live = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(live.contains("Updated <time"));
        assert!(live.contains("12 min ago"));
        assert!(!live.contains("Provisional") && !live.contains("Score so far"));
        assert!(live.contains(r#"hx-trigger="every 60s""#));
        assert!(live.contains(r#"hx-swap="outerHTML""#));

        // Closed, then scored: no more polling, and "Final" only once scored.
        let closed = view("c1", Phase::AwaitingResult, -30);
        let waiting = LeaderboardView {
            phase: Phase::AwaitingResult,
            ..board.clone()
        };
        let awaiting = leaderboard_scores(&closed, &waiting, NOW).into_string();
        assert!(
            !awaiting.contains("hx-trigger"),
            "polling stops once the window closes"
        );
        assert!(awaiting.contains("Window closed"));
        let scored = LeaderboardView {
            phase: Phase::Scored,
            ..board
        };
        let done = leaderboard_scores(&closed, &scored, NOW).into_string();
        assert!(!done.contains("hx-trigger"));
        assert!(!done.contains("Updated") && !done.contains("Window closed"));
        assert!(done.contains("30 pts"));
    }

    /// Rows are in payout order: with one paid place and a tie for first, the earlier entry
    /// (listed first) is the one paid, and only the final result says so.
    #[test]
    fn the_final_result_marks_the_paid_rows() {
        let competition = view("c1", Phase::Scored, -60);
        let tied = LeaderboardView {
            rows: vec![
                row("e1", "bob", 30, 1),
                row("e2", "amy", 30, 1),
                row("e3", "cat", 20, 3),
            ],
            phase: Phase::Scored,
            updated_at: None,
            any_readings: true,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let html = leaderboard_scores(&competition, &tied, NOW).into_string();
        assert_eq!(html.matches("paid-badge").count(), 1);
        assert!(html.contains(
            r#"<td data-label="Rank" class="rank-cell">1 <span class="paid-badge">Paid</span></td>"#
        ));
        let live = LeaderboardView {
            phase: Phase::Live,
            ..tied
        };
        let provisional = leaderboard_scores(&competition, &live, NOW).into_string();
        assert!(!provisional.contains("paid-badge"));
    }

    /// With every score at 0 everyone would share first place, so no rank shows until
    /// someone scores.
    #[test]
    fn no_ranks_show_until_someone_scores() {
        let competition = view("c1", Phase::Live, -5);
        let mut board = LeaderboardView {
            rows: vec![row("e1", "amy", 0, 1), row("e2", "bob", 0, 1)],
            phase: Phase::Live,
            updated_at: None,
            any_readings: false,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let html = leaderboard_scores(&competition, &board, NOW).into_string();
        assert_eq!(
            html.matches(r#"<td data-label="Rank" class="rank-cell">—</td>"#)
                .count(),
            2
        );
        assert_eq!(html.matches("0 pts").count(), 2);
        board.rows = vec![row("e2", "bob", 10, 1), row("e1", "amy", 0, 2)];
        let html = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(html.contains(r#"<td data-label="Rank" class="rank-cell">1</td>"#));
        assert!(html.contains(r#"<td data-label="Rank" class="rank-cell">2</td>"#));
    }

    /// A competition cancelled mid-window stops polling.
    #[test]
    fn a_cancelled_board_does_not_poll() {
        let competition = view("c1", Phase::Cancelled, -5);
        let board = LeaderboardView {
            rows: vec![row("e1", "bob", 0, 1)],
            phase: Phase::Cancelled,
            updated_at: None,
            any_readings: false,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        assert!(!leaderboard_scores(&competition, &board, NOW)
            .into_string()
            .contains("hx-trigger"));
    }

    #[test]
    fn an_unfilled_competition_explains_its_refunds() {
        let mut competition = view("c1", Phase::Cancelled, -60);
        competition.total_entries = 0;
        let html = leaderboard(&competition, NOW).into_string();
        assert!(html.contains("No entry fees were paid."));
        assert!(html.contains("No entries yet."));
        assert!(
            !html.contains("leaderboard/rows"),
            "nothing to load without entries"
        );
    }

    /// A competition that didn't run lists its entries without ranks or scores, and says why
    /// and where the entry fees stand.
    #[test]
    fn a_competition_that_did_not_run_scores_nothing() {
        let mut competition = view("c1", Phase::Unfilled, -60);
        competition.total_entries = 2;
        competition.refunds = coordinator_core::competition::RefundProgress {
            escrowed: 2,
            refunded: 1,
            written_off: 0,
            opens_at: Some(NOW - time::Duration::minutes(5)),
            ..Default::default()
        };
        let page = leaderboard(&competition, NOW).into_string();
        assert!(page.contains("nothing is scored"));
        assert!(page.contains("Refunding… "));
        assert!(page.contains("1 of 2 paid entry fees returned so far"));

        // Until the escrows unlock, it says when refunds open rather than "0 of 2".
        let mut locked = competition.clone();
        locked.refunds.refunded = 0;
        locked.refunds.opens_at = Some(NOW + time::Duration::hours(15));
        let page = leaderboard(&locked, NOW).into_string();
        assert!(
            page.contains(r#"Refunds open <time datetime="2026-09-25T03:00:00Z""#),
            "{page}"
        );
        assert!(!page.contains("returned so far") && !page.contains("Refunding"));

        let board = LeaderboardView {
            rows: vec![row("e1", "bob", 30, 1), row("e2", "amy", 30, 1)],
            phase: Phase::Unfilled,
            updated_at: None,
            any_readings: true,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let scores = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(!scores.contains("30 pts"), "{scores}");
        assert_eq!(scores.matches("not scored").count(), 2);

        competition.refunds.refunded = 2;
        assert!(leaderboard(&competition, NOW)
            .into_string()
            .contains("Every entry fee has been returned."));
        competition.total_entries = 0;
        competition.refunds = Default::default();
        assert!(leaderboard(&competition, NOW)
            .into_string()
            .contains("No entry fees were paid."));
    }

    /// An escrow whose refund an operator wrote off is no longer owed: once the rest are
    /// returned, refunds are finished, and the page says how many were not.
    #[test]
    fn written_off_refunds_leave_the_rest_done() {
        let mut competition = view("c1", Phase::Unfilled, -60);
        competition.total_entries = 0;
        competition.refunds = coordinator_core::competition::RefundProgress {
            escrowed: 2,
            refunded: 1,
            written_off: 1,
            opens_at: Some(NOW - time::Duration::minutes(5)),
            ..Default::default()
        };
        let page = leaderboard(&competition, NOW).into_string();
        assert!(
            page.contains("1 of 2 paid entry fees returned so far"),
            "{page}"
        );

        competition.refunds.refunded = 2;
        let page = leaderboard(&competition, NOW).into_string();
        assert!(!page.contains("Refunding"), "{page}");
        assert!(
            page.contains(
                "Refunds are finished: 2 of 3 paid entry fees were returned; the operator \
                 closed the other 1, which could not be refunded automatically. If one of them \
                 is yours, contact us."
            ),
            "{page}"
        );

        // Every paid fee written off: nothing is owed, and it was not a competition nobody paid.
        competition.refunds = coordinator_core::competition::RefundProgress {
            escrowed: 0,
            refunded: 0,
            written_off: 1,
            opens_at: None,
            ..Default::default()
        };
        let page = leaderboard(&competition, NOW).into_string();
        assert!(page.contains("Refunds are finished: 0 of 1"), "{page}");
        assert!(!page.contains("No entry fees were paid."));
        // Its entries are the rows; the paid fee keeps "No entries yet" away.
        assert!(page.contains("<dd>0 of 3</dd>"), "{page}");
        assert!(!page.contains("No entries yet."), "{page}");
    }

    /// A competition cancelled with entry fees held by Lightning, not escrowed, says where they
    /// stand: released, being released, or settled so they couldn't be.
    #[test]
    fn a_cancelled_competition_paid_by_lightning_explains_its_refunds() {
        let mut competition = view("c1", Phase::Cancelled, -60);
        competition.total_entries = competition.total_allowed_entries;
        competition.refunds = coordinator_core::competition::RefundProgress {
            held: 2,
            released: 1,
            ..Default::default()
        };
        let page = leaderboard(&competition, NOW).into_string();
        assert!(page.contains("Refunding… Held entry fees go back to their payers: 1 of 2"));

        competition.refunds.released = 2;
        let page = leaderboard(&competition, NOW).into_string();
        assert!(
            page.contains("Every entry fee has been returned."),
            "{page}"
        );

        competition.refunds.released = 1;
        competition.refunds.settled = 1;
        let page = leaderboard(&competition, NOW).into_string();
        assert!(
            page.contains(
                "Refunds are finished: 1 of 2 paid entry fees were returned; the other 1 could \
                 not be refunded automatically. If one of them is yours, contact us."
            ),
            "{page}"
        );
    }

    /// A full competition cancelled before it ran, as by a failed kickoff check, still says
    /// where its escrowed entry fees stand; an operator's cancellation with nothing escrowed
    /// does not.
    #[test]
    fn a_cancelled_competition_with_escrows_explains_its_refunds() {
        let mut competition = view("c1", Phase::Cancelled, -60);
        competition.total_entries = competition.total_allowed_entries;
        let page = leaderboard(&competition, NOW).into_string();
        assert!(page.contains("did not run, so nothing is scored."));
        assert!(!page.contains("Refund") && !page.contains("returned"));

        competition.refunds = coordinator_core::competition::RefundProgress {
            escrowed: 3,
            refunded: 1,
            written_off: 0,
            opens_at: Some(NOW - time::Duration::minutes(5)),
            ..Default::default()
        };
        let page = leaderboard(&competition, NOW).into_string();
        assert!(page.contains("did not run, so nothing is scored. Refunding… "));
        assert!(page.contains("1 of 3 paid entry fees returned so far"));
        assert!(phase_badge(&competition)
            .into_string()
            .contains(">Cancelled</span>"));
    }

    /// A no-score outcome explains why each entry has an allocation without
    /// claiming that the allocation has already been paid.
    #[test]
    fn a_finished_competition_without_readings_explains_its_result() {
        let mut competition = view("c1", Phase::Scored, -60);
        competition.total_entries = 3;
        competition.pot_refunded = true;
        let mut board = LeaderboardView {
            rows: vec![
                row("e1", "amy", 0, 1),
                row("e2", "bob", 0, 1),
                row("e3", "cat", 0, 1),
            ],
            phase: Phase::Scored,
            updated_at: None,
            any_readings: false,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let html = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(html.contains("No-score outcome."));
        assert!(html.contains("No readings were recorded inside the window"));
        assert!(html.contains("Each entry receives a share of the pot"));
        assert!(!html.contains("equal shares"));
        assert!(!html.contains("network fees"));
        assert!(!html.contains("earlier entry is paid"));
        assert!(!html.contains("0 pts"), "{html}");
        assert_eq!(html.matches("not scored").count(), 3);
        let badge = phase_badge(&competition).into_string();
        assert!(badge.contains(">Final</span>"));
        assert!(badge.contains("the pot is shared back"));

        board.any_readings = true;
        let with_readings = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(with_readings.contains("No entry scored any points."));
        assert!(!with_readings.contains("No readings"));
        assert!(!with_readings.contains("No station reported"));

        competition.pot_refunded = false;
        board.any_readings = false;
        let html = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(
            html.contains("couldn&#39;t work out each entry&#39;s share")
                || html.contains("couldn't work out each entry's share")
        );
        assert!(html.contains("0 pts"));
        assert!(phase_badge(&competition)
            .into_string()
            .contains(">Final</span>"));

        board.any_readings = true;
        assert!(!leaderboard_scores(&competition, &board, NOW)
            .into_string()
            .contains("No readings"));
    }

    #[test]
    fn pot_return_pages_show_signed_amounts_and_explain_nonreturnable_ticket_charges() {
        let mut competition = view("c1", Phase::Scored, -60);
        competition.entry_fee = 1_000;
        competition.ticket_price = 1_100;
        competition.pot_refunded = true;
        competition.refund_shares = Some(vec![1_020, 990, 990]);
        let historical = leaderboard(&competition, NOW).into_string();
        assert!(
            historical.contains("Each entry&#39;s share")
                || historical.contains("Each entry's share")
        );
        assert!(historical.contains("1 entry × 1,020 sats"));
        assert!(historical.contains("2 entries × 990 sats"));
        assert!(historical.contains("payment may still be pending"));
        assert!(historical.contains("The service fee included in the entry fee isn"));
        assert!(!historical.contains("1,100 sats"), "{historical}");
        assert!(!historical.contains("coordinator fee") && !historical.contains("signed contract"));
        assert!(!historical.contains("Pot returned"));
        assert!(!historical.contains("Paid places"));
        assert!(!historical.contains("1st"));
        assert!(!historical.contains("earlier entry is paid"));

        let board = LeaderboardView {
            rows: vec![row("e1", "amy", 0, 1)],
            phase: Phase::Scored,
            updated_at: None,
            any_readings: false,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        assert!(leaderboard_scores(&competition, &board, NOW)
            .into_string()
            .contains("older competition used unequal pot-return shares"));
        competition.refund_shares = Some(vec![1_000; 3]);
        assert!(leaderboard(&competition, NOW)
            .into_string()
            .contains("1,000 sats per entry"));
        assert!(!leaderboard_scores(&competition, &board, NOW)
            .into_string()
            .contains("unequal pot-return shares"));

        competition.refund_shares = None;
        assert!(leaderboard(&competition, NOW)
            .into_string()
            .contains("Amounts unavailable"));
    }

    #[test]
    fn expiry_shows_contract_return_terms_without_promising_a_completed_refund() {
        let mut competition = view("expired", Phase::Expired, -60);
        competition.entry_fee = 1_000;
        competition.ticket_price = 1_000;
        competition.refund_shares = Some(vec![1_000; 3]);
        let html = leaderboard(&competition, NOW).into_string();
        assert!(html.contains(">Final</span>"));
        assert!(html.contains("Each entry&#39;s share") || html.contains("Each entry's share"));
        assert!(html.contains("1,000 sats per entry"));
        assert!(html.contains("payment may still be pending"));
        assert!(!html.contains("service fee"));
        assert!(!html.contains("Paid places"));
        assert!(!html.contains("Pot returned"));

        let board = LeaderboardView {
            rows: vec![row("e1", "amy", 0, 1)],
            phase: Phase::Expired,
            updated_at: None,
            any_readings: false,
            unverified: false,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            heat: vec![],
        };
        let scores = leaderboard_scores(&competition, &board, NOW).into_string();
        assert!(scores.contains("never signed a result in time"));
        assert!(!scores.contains("attestation") && !scores.contains("signed expiry terms"));
        assert!(!scores.contains("No-score outcome"));
        assert!(!scores.contains("0 pts"));
        // The oracle couldn't verify the window's data: said plainly, with no detail.
        let unverified = LeaderboardView {
            unverified: true,
            readings: vec![],
            pins: vec![],
            ownership: vec![],
            ..board
        };
        let scores = leaderboard_scores(&competition, &unverified, NOW).into_string();
        assert!(
            scores.contains("The oracle couldn&#39;t verify the weather data for this window")
                || scores.contains("The oracle couldn't verify the weather data for this window")
        );
        assert!(scores.contains("so the pot is shared back among the entries."));
        assert!(!scores.contains("never signed a result in time"));
        assert_eq!(scores.matches(r#"class="notice""#).count(), 1);

        // Only an expired competition says so.
        let awaiting = LeaderboardView {
            phase: Phase::AwaitingResult,
            ..unverified
        };
        let scores = leaderboard_scores(&competition, &awaiting, NOW).into_string();
        assert!(!scores.contains("couldn"));
    }
}
