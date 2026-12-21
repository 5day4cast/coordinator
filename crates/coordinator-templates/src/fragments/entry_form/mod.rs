//! The entry form: the competition's terms, a pick for each forecast, and the
//! button that pays for the ticket. Picks are plain radio buttons; paying needs
//! the WASM wallet, so `entry_form.js` handles the submit.

use maud::{html, Markup};

mod history;
mod satellite;

pub use history::{history, history_id, history_url};
pub use satellite::SatelliteLoop;

use crate::{
    components::{tip, tip_end, tip_start},
    format::{self, city_name, sats, MetricText, TimeStyle},
    fragments::entries_paused_banner,
    fragments::hourly_forecast::{hourly_id, hourly_url},
    fragments::loading::{placeholder, Pending},
    pages::competitions::CompetitionView,
    shared_map::{station_map, HeatPoint, MapMark, StationPin},
};
use coordinator_core::{
    competition::{
        PaidTicket, PayoutTermsQuote, TicketStatus, UnenteredTickets, UnpaidTicket,
        ARKADE_UNAVAILABLE, ENTRIES_PAUSED, LAPSED_ENTRY, SETTLE_ONLY_PAUSED,
    },
    leaderboard::{Metric, Rule},
    oracle::ScoringRules,
};

/// One station's forecasts, the values its picks are judged against.
#[derive(Debug, Clone)]
pub struct StationForecast {
    pub station_id: String,
    /// `Portland International, ME`, when the oracle knows the station.
    pub station_name: Option<String>,
    /// Where NOAA's satellite loops of the station's region play, one per view under it, when
    /// NOAA has them (`api/satellite.rs`).
    pub satellite_loop: Option<SatelliteLoop>,
    /// Each metric's forecast and what a pick on it is scored against; the rule is `None` while
    /// a lines competition's band is not known yet.
    pub forecasts: Vec<(Metric, Option<f64>, Option<Rule>)>,
}

/// How a competition's picks are made on its forecasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickKind {
    /// Under, In range or Over on each forecast.
    Sides,
    /// Sides, with one pick starred as the 2× Captain.
    Showdown,
    /// One pick for the round: the warm or the cool side of one forecast. `None` when the
    /// season has no round left to pick.
    Streak(Option<StreakRound>),
}

impl PickKind {
    pub fn of(rules: ScoringRules, round: Option<StreakRound>) -> Self {
        match rules {
            ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => Self::Showdown,
            ScoringRules::Streak => Self::Streak(round),
            ScoringRules::Lines | ScoringRules::Fixed => Self::Sides,
        }
    }
}

/// The Streak round whose forecasts are shown, and the day it observes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreakRound {
    pub number: u32,
    pub start: time::OffsetDateTime,
    pub end: time::OffsetDateTime,
}

/// Where this entry's winnings (and any refund) go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayoutDestination {
    /// Nobody is logged in, so the account is unknown.
    LoggedOut,
    /// The Lightning Address on the entrant's account.
    Address(String),
    /// The account has no Lightning Address; winners submit an invoice.
    NoAddress,
}

/// The entry form's forecasts: each station's, or why they aren't here yet.
#[derive(Debug, Clone)]
pub enum Forecasts {
    Ready {
        stations: Vec<StationForecast>,
        pins: Vec<StationPin>,
        /// Forecast highs across the country, which colour the map's land.
        heat: Vec<HeatPoint>,
    },
    Pending(Pending),
}

/// The network fee the form shows: what a ticket issued now would carry. A ticket's own fee
/// replaces it once the ticket is issued (`entry_form.js`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkFee {
    Estimate(u64),
    /// No ticket is issued while the fee is this high a share of the entry.
    Paused(u64),
    /// No ticket for this Arkade competition is issued while the Arkade server is failing
    /// batch steps.
    ArkadeUnavailable(u64),
    /// No fee estimate, so no ticket either.
    Unavailable,
    /// The coordinator takes no new entries (settle-only mode).
    SettleOnly,
}

impl NetworkFee {
    fn sats(self) -> Option<u64> {
        match self {
            NetworkFee::Estimate(fee)
            | NetworkFee::Paused(fee)
            | NetworkFee::ArkadeUnavailable(fee) => Some(fee),
            NetworkFee::Unavailable | NetworkFee::SettleOnly => None,
        }
    }
}

/// What the entry form says of the logged-in player's paid tickets in the competition whose entry
/// never went in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaidNotice<'a> {
    /// The first they can still enter, which Pay enters without paying again (`entry_form.js`).
    pub ticket: Option<&'a PaidTicket>,
    /// One was not entered within the hour its entry id allows: its fee is refunded.
    pub lapsed: bool,
    /// That lapsed ticket keeps the player from paying for another seat, as in a single
    /// competition, where it still counts as their entry. Otherwise Pay starts a new entry.
    pub pay_refused: bool,
}

impl<'a> PaidNotice<'a> {
    /// What to say of `tickets`, the player's paid tickets without an entry in one competition.
    pub fn of(tickets: &'a UnenteredTickets) -> Self {
        Self {
            ticket: tickets.paid.first(),
            lapsed: !tickets.lapsed.is_empty(),
            pay_refused: tickets.pay_refused,
        }
    }

    /// Whether Pay is hidden: no paid ticket is left to enter, and no new one would be issued.
    fn hides_pay(&self) -> bool {
        self.pay_refused && self.ticket.is_none()
    }
}

/// Entry form for a competition. `unpaid` is the logged-in player's oldest unpaid ticket in it,
/// which Pay resumes, and `paid` what to say of their paid tickets whose entry never went in.
///
/// The picks run down the page; beside them on a wide screen, and pinned along the bottom on a
/// phone, the entry panel counts them and holds Pay.
pub fn entry_form(
    competition: &CompetitionView,
    forecasts: &Forecasts,
    terms: Option<&PayoutTermsQuote>,
    destination: &PayoutDestination,
    network_fee: NetworkFee,
    unpaid: Option<&UnpaidTicket>,
    paid: PaidNotice<'_>,
) -> Markup {
    // Why no ticket is issued now, in the one sentence the player sees.
    let paused = match network_fee {
        NetworkFee::Paused(_) => Some(format!(
            "{ENTRIES_PAUSED}. Entries already taken are unaffected; check back later."
        )),
        NetworkFee::ArkadeUnavailable(_) => Some(format!("{ARKADE_UNAVAILABLE}.")),
        NetworkFee::SettleOnly => Some(format!("{SETTLE_ONLY_PAUSED}.")),
        NetworkFee::Estimate(_) | NetworkFee::Unavailable => None,
    };
    // Settle-only mode says so in a banner at the top instead of beside the button.
    let banner = network_fee == NetworkFee::SettleOnly;
    let streak = competition.scoring_rules.is_streak();
    let picks_allowed = competition.number_of_values_per_entry;
    let blocked = paused.is_some() && paid.ticket.is_none();
    // A row is one metric at one station; a competition may take fewer picks than it has rows.
    let rows = (competition.locations.len() * competition.metrics.len()).max(picks_allowed);
    let queue = competition.queue.queued();
    let cities: Vec<String> = match forecasts {
        Forecasts::Ready { stations, .. } => stations
            .iter()
            .filter_map(|station| station.station_name.as_deref().map(city_name))
            .collect(),
        Forecasts::Pending(_) => vec![],
    };
    html! {
        div id="entryContainer" class="entry-form" {
            a class="back-link" href="/competitions" hx-get="/competitions"
              hx-target="#main-content" hx-push-url="true" { "← Lobby" }
            @if banner { (entries_paused_banner()) }

            header class="entry-head" {
                p class="entry-kicker" { span class="badge badge-enterable" { "Open" }
                    @if streak { " Weekly " (competition.weekly_game()) } @else { " Make your picks" }
                }
                h1 class="title entry-title" { (format::zoned_time(competition.start, TimeStyle::Weekday)) }
                @if let Some(name) = &competition.name {
                    p class="entry-cities" { (name) }
                } @else if !cities.is_empty() {
                    p class="entry-cities" { (cities.join(" · ")) }
                }
                dl class="entry-facts" {
                    div class="fact-lock" {
                        dt {
                            @if streak { "Entry closes in" } @else {
                                "Locks in" (tip_start("Picks lock when the observation window starts, and the readings count from then on."))
                            }
                        }
                        dd {
                            span class="pixel lock-clock" data-countdown=(competition.start.unix_timestamp()) data-clock {
                                (format::clock(competition.start - time::OffsetDateTime::now_utc()))
                            }
                        }
                    }
                    div {
                        dt { "Duration" }
                        dd { (competition.duration_label()) }
                    }
                    div {
                        dt { "Entry fee" }
                        dd { (price(competition, network_fee)) }
                    }
                    div {
                        dt {
                            @if streak && queue.is_some() { "Projected 1st prize" } @else { "1st wins" }
                            @if queue.is_some() {
                                (tip("What a pool's winner takes; it grows as more players enter."))
                            }
                        }
                        dd {
                            (competition.win())
                            @if let Some(split) = competition.prize_split() {
                                span class="fact-note prize-note" { (split) }
                            }
                            @if let Some(rule) = competition.prize_rule() {
                                span class="fact-note prize-note" { (rule) }
                            }
                            @if !streak { span class="fact-note prize-note" { "Ties go to the earliest entry" } }
                        }
                    }
                    div {
                        dt {
                            "Seats"
                            @if let Some(queue) = queue {
                                (tip(&format!("{}.", queue.pool_note())))
                            }
                        }
                        dd { (seats(competition)) }
                    }
                    @if competition.max_entries_per_player > 1 {
                        div {
                            dt { "Per player" }
                            dd { "up to " (competition.max_entries_per_player) " entries" }
                        }
                    }
                }
                p class="entry-rules" {
                    (scoring_line(competition))
                    " "
                    a href="/help#scoring" target="_blank" rel="noopener" { "How scoring works" }
                }
            }

            div class="entry-layout" {
                div class="entry-main" {
                    // What the wallet checks the entry's terms against: what this form shows.
                    form id="entryForm" data-competition-id=(competition.id)
                         data-entry-fee=(competition.entry_fee)
                         data-ticket-price=(competition.ticket_price)
                         data-network-fee=[network_fee.sats()]
                         data-total-pool=(competition.total_pool)
                         data-winner-count=(competition.paid_places)
                         data-max-values=(picks_allowed)
                         data-pick-rows=(rows)
                         data-scoring-rules=(competition.scoring_rules.as_str())
                         data-weekly=[streak.then(|| competition.weekly_game())]
                         data-kind=[queue.map(|_| "queued")]
                         data-pool-min-players=[queue.and_then(|queue| queue.min_players)]
                         data-pool-max-players=[queue.map(|queue| queue.max_players)] {
                        @if streak {
                            section class="streak-play" data-streak-join=(competition.id)
                                    data-entry-limit=(competition.max_entries_per_player)
                                    data-weekly=(competition.weekly_game())
                                    data-telemetry="off" hx-history="false" aria-label="Round 1 pick" {
                                p class="streak-kicker" { "Weekly " (competition.weekly_game()) }
                                h2 { "Make your Round 1 pick" }
                                p data-streak-intro { "Pick one forecast for Round 1 and pay once for the whole season. Come back each week to pick the next round." }
                                div data-streak-content aria-live="polite" { "Loading Round 1…" }
                            }
                            (streak_choices(&competition.id))
                        } @else {
                            (forecast_choices(
                                &competition.id,
                                forecasts,
                                PickKind::of(competition.scoring_rules, None),
                                0,
                            ))
                        }
                    }
                    p class="how-to-pick" {
                        a href=(format!("/help?open=advanced&competition={}#advanced", competition.id))
                          target="_blank" rel="noopener" { "How your entry is held and paid" }
                    }
                }

                aside class="entry-panel" aria-label="Your entry" {
                    div class="entry-panel-head" {
                        h2 { "Your entry" }
                        @if !streak {
                            span class="pick-count" id="pickCount" { "0 of " (picks_allowed) }
                        }
                    }
                    @if !streak {
                        div class="pick-meter" id="pickMeter" aria-hidden="true" {
                            @for _ in 0..picks_allowed { i {} }
                        }
                        ul class="pick-summary" id="pickSummary" {}
                    }

                    @if streak {
                        p class="streak-summary" data-streak-summary data-telemetry="off" aria-live="polite" {
                            "Choose your Round 1 pick to continue."
                        }
                    }
                    (payout_line(&competition.id, terms, destination))

                    div class="entry-submit" {
                        (unpaid_notice(&competition.id, unpaid, time::OffsetDateTime::now_utc()))
                        (paid_notice(&competition.id, paid, time::OffsetDateTime::now_utc()))
                        @if let (Some(reason), false) = (&paused, banner) {
                            div id="entriesPaused" class="notification is-warning" { (reason) }
                        }
                        @let pay_label = match network_fee.sats() {
                            Some(fee) if streak => format!("Join {} · {}", competition.weekly_game(), sats(competition.ticket_price + fee)),
                            None if streak => format!("Join {}", competition.weekly_game()),
                            Some(fee) => pay_label(picks_allowed, competition.ticket_price + fee),
                            None => "Lock in picks".to_string(),
                        };
                        @let pay_class = if paid.hides_pay() {
                            "button is-primary is-medium is-fullwidth is-hidden"
                        } else {
                            "button is-primary is-medium is-fullwidth"
                        };
                        // A paid ticket is entered without paying again, paused or not. `entry_form.js`
                        // relabels the button when the paid notice comes or goes with a log-in, and hides
                        // it while the notice says no ticket would be issued; while entries are paused
                        // there is no price to go back to.
                        // A click before selecting a side focuses the Streak picker.
                        button type="button" id="submitEntry" class=(pay_class)
                               disabled[blocked] aria-disabled=(if streak && !blocked { "false" } else { "true" })
                               data-pay-label=[paused.is_none().then_some(&pay_label)] {
                            @if paid.ticket.is_some() {
                                (FINISH_LABEL)
                            } @else if paused.is_some() {
                                "Entries paused"
                            } @else {
                                (pay_label)
                            }
                        }
                        div id="successMessage" class="notification is-success hidden" {
                            p {
                                "You're in. "
                                a href="/entries" hx-get="/entries" hx-target="#main-content" hx-push-url="true" { "See your entries" }
                            }
                            div id="entryRecoveryPrompt" class="mt-3 is-hidden" {
                                p class="is-size-7 mb-2" {
                                    (crate::pages::payouts::RECOVERY_FILES_ONE_LINER)
                                }
                                div class="buttons are-small" {
                                    button type="button" class="button is-light"
                                           data-payout-action="recovery-file" {
                                        "Download recovery file"
                                    }
                                    a class="button is-light" href="/recover/5day4cast-recovery.html"
                                      download="5day4cast-recovery.html" {
                                        "Download 5day4cast-recovery.html"
                                    }
                                    button type="button" class="button is-light is-hidden"
                                           id="entryShowRecoveryKey"
                                           data-payout-action="show-recovery-key" {
                                        "Show my recovery key"
                                    }
                                }
                            }
                        }
                        div id="errorMessage" class="notification is-danger hidden" {}
                    }
                }
            }
        }
    }
}

/// Pay's label: `Lock in 9 picks · 5,383 sats`. `entry_form.js` builds the same once a ticket
/// gives the final price.
fn pay_label(picks: usize, total: u64) -> String {
    format!(
        "Lock in {picks} {} · {}",
        if picks == 1 { "pick" } else { "picks" },
        sats(total)
    )
}

/// What a right pick scores, in one line above the picks.
fn scoring_line(competition: &CompetitionView) -> String {
    use coordinator_core::leaderboard::progress::{LINE_POINTS, OVER_OR_UNDER_POINTS, PAR_POINTS};
    match competition.scoring_rules {
        ScoringRules::ShowdownAdjusted => "Make nine picks and star one double-weight Captain. Your rank is the percentage of available points you earn. If one station loses data, only its unverified picks are void. Four stations must have complete readings.".into(),
        ScoringRules::Showdown => {
            "Pick Under, In range or Over, and star one 2× Captain. Right picks score 10.0–15.0 points by margin or bullseye closeness (20.0–30.0 for your Captain); wrong picks score none."
                .to_string()
        }
        ScoringRules::Streak => match competition.streak.map_or(1, |config| config.strikes_allowed) {
            0 => "One pick each week. A wrong pick resets your streak, and a missed week puts you out. The longest streak of right picks wins, and the winning margin breaks ties."
                .to_string(),
            1 => "One pick each week. A wrong pick or a missed week puts you out. The last player standing wins. If more than one is left at the end, the most right picks wins, then the winning margin."
                .to_string(),
            strikes => format!("One pick each week. {strikes} wrong picks or a missed week puts you out. The last player standing wins. If more than one is left at the end, the most right picks wins, then the winning margin."),
        },
        ScoringRules::Lines => format!(
            "Pick Under, In range or Over in each row. A right pick scores {LINE_POINTS} points; a wrong one scores none."
        ),
        ScoringRules::Fixed => format!(
            "Pick Under, Exactly or Over in each row. A right Under or Over scores {OVER_OR_UNDER_POINTS} points and a right Exactly {PAR_POINTS}; a wrong pick scores none."
        ),
    }
}

/// How full the competition is, as a bar: `4 of 20 seats filled · 16 left`.
pub fn seats(competition: &CompetitionView) -> Markup {
    html! {
        @match competition.seat_fill() {
            Some((filled, seats)) => {
                span class="seat-meter" {
                    meter min="0" max=(seats) value=(filled) {}
                    span class="seat-text" { (competition.entries()) }
                }
            }
            None => { (competition.entries()) }
        }
    }
}

/// Pay's label for a ticket already paid for.
const FINISH_LABEL: &str = "Enter";

/// Where the paid-entry notice reloads from when the player logs in or out.
pub fn paid_url(competition_id: &str) -> String {
    format!("/competitions/{competition_id}/entry-form/paid")
}

/// The player's paid ticket in this competition whose entry never went in (their page reloaded
/// before it did), if they hold one, and how long is left to finish it: Pay enters the picks on
/// the form under it, without paying again. Below it, one line however many there are, for paid
/// entries not finished in time: their fees are refunded, and Pay starts a new entry, unless such
/// a ticket still counts as the player's entry, as in a single competition. Then the notice says
/// no ticket would be issued (`data-pay-refused`), and Pay is hidden. Empty otherwise, and
/// reloaded on log-in and log-out without touching the picks.
pub fn paid_notice(
    competition_id: &str,
    paid: PaidNotice<'_>,
    now: time::OffsetDateTime,
) -> Markup {
    let ticket = paid.ticket;
    html! {
        div id="entryPaid" hx-get=(paid_url(competition_id))
            hx-trigger="fw:login from:body, fw:logout from:body" hx-swap="outerHTML"
            data-pay-refused=[paid.hides_pay().then_some("true")]
            data-ticket-id=[ticket.map(|ticket| ticket.ticket_id)]
            data-entry-id=[ticket.map(|ticket| ticket.entry_id)]
            data-entry-key=[ticket.and_then(|ticket| ticket.ephemeral_pubkey.as_deref())] {
            @if let Some(ticket) = ticket {
                p class="notification is-info paid-entry" {
                    "Paid — finish your entry. "
                    (format::duration(ticket.finish_by - now)) " left."
                }
            }
            @if paid.lapsed {
                p class="notification is-info lapsed-entry" { (LAPSED_ENTRY) }
            }
        }
    }
}

/// Where the unpaid-entry notice reloads from when the player logs in or out.
pub fn unpaid_url(competition_id: &str) -> String {
    format!("/competitions/{competition_id}/entry-form/unpaid")
}

/// The player's unpaid entry in this competition, if they hold one: Pay pays its invoice, with
/// the picks on the form, rather than starting another entry. Empty otherwise, and reloaded on
/// log-in and log-out without touching the picks.
pub fn unpaid_notice(
    competition_id: &str,
    unpaid: Option<&UnpaidTicket>,
    now: time::OffsetDateTime,
) -> Markup {
    html! {
        div id="entryUnpaid" hx-get=(unpaid_url(competition_id))
            hx-trigger="fw:login from:body, fw:logout from:body" hx-swap="outerHTML"
            data-ticket-id=[unpaid.map(|ticket| ticket.ticket_id)] {
            @if let Some(ticket) = unpaid {
                p class="notification is-warning unpaid-entry" {
                    "You have an unpaid entry"
                    @if let Some(expires) = ticket.invoice_expires_at {
                        "; its invoice expires in " (format::duration(expires - now))
                    }
                    ". Continue below to pay the existing invoice."
                }
            }
        }
    }
}

/// The total the player pays. The issued ticket can replace the estimate through its id.
fn price(competition: &CompetitionView, network_fee: NetworkFee) -> Markup {
    html! {
        span id="ticketTotal" {
            @match network_fee.sats() {
                Some(fee) => (sats(competition.ticket_price + fee)),
                None => "Unavailable right now",
            }
        }
    }
}

/// Where the entry form's forecasts load from while they are on their way:
/// public, so it loads again without a signature and without touching the
/// payout line or picks already made.
pub fn forecasts_url(competition_id: &str) -> String {
    format!("/competitions/{competition_id}/entry-forecasts")
}

/// The picks: a weather map of the stations, then a forecast panel for each with its picks for
/// each forecast; or, while the forecasts are not here, a placeholder that loads them (see
/// `fragments::loading`). `asked`: how many times the placeholder has asked.
pub fn forecast_choices(
    competition_id: &str,
    forecasts: &Forecasts,
    kind: PickKind,
    asked: u8,
) -> Markup {
    match (forecasts, kind) {
        (Forecasts::Ready { .. }, PickKind::Streak(None)) => html! {
            div id="entryForecasts" {
                p class="notice" { "No round is open for picks." }
            }
        },
        (
            Forecasts::Ready {
                stations,
                pins,
                heat,
            },
            kind,
        ) => html! {
            div id="entryForecasts"
                data-streak-round=[match kind { PickKind::Streak(round) => round.map(|round| round.number), _ => None }] {
                @if let PickKind::Streak(Some(round)) = kind {
                    div class="streak-day" {
                        dl class="streak-deadline" {
                            div {
                                dt { "Round " (round.number) " picks lock" }
                                dd class="streak-lock" { (format::zoned_time(round.start, TimeStyle::DateTime)) }
                            }
                            div {
                                dt { "Round " (round.number) " plays" }
                                dd { (format::window(round.start, round.end)) }
                            }
                        }
                        ul class="streak-how" {
                            li { "Pick one forecast below and a side." }
                            li {
                                b class="is-warm" { "Warmer" } " or " b class="is-warm" { "Windier" }
                                " wins if the real reading comes in at its number or higher."
                            }
                            li {
                                b class="is-cool" { "Cooler" } " or " b class="is-cool" { "Calmer" }
                                " wins if the real reading comes in at its number or lower."
                            }
                        }
                        p class="streak-day-note" {
                            @if stations.iter().all(|station| station.forecasts.iter().all(|(_, value, _)| value.is_none())) {
                                "NOAA hasn't forecast this day yet, so the numbers show on the buttons \
                                 once it does. Your pick is judged against NOAA's last forecast before \
                                 the day starts."
                            } @else {
                                "The numbers come from NOAA's latest forecast for that day. Your pick is \
                                 judged against NOAA's last forecast before the day starts, so they can \
                                 still move a little."
                            }
                        }
                    }
                }
                @if !pins.is_empty() { (station_map(&map_marks(stations, pins), heat, "Forecast", true)) }
                // Says so when Pay is clicked with nothing picked (`entry_form.js`), right above
                // the first pick, which then takes focus.
                p id="picksMessage" class="notification is-danger hidden" role="alert" {}
                @for station in stations {
                    // Its hourly forecast is a map, so it is there for the stations on one.
                    @let hourly = pins
                        .iter()
                        .any(|pin| pin.station_id == station.station_id)
                        .then(|| hourly_url(competition_id, &station.station_id));
                    (station_picks(competition_id, station, hourly.as_deref(), kind))
                }
            }
        },
        (Forecasts::Pending(pending), _) => placeholder(
            "entryForecasts",
            &forecasts_url(competition_id),
            "forecasts",
            *pending,
            asked,
        ),
    }
}

/// Where a Streak round's forecasts load once the page is up: the round to pick from moves on
/// each week, so the page never carries them.
pub fn streak_choices(competition_id: &str) -> Markup {
    html! {
        div id="entryForecasts" hx-get=(forecasts_url(competition_id)) hx-trigger="load"
            hx-swap="outerHTML" "hx-status:500"="swap:outerHTML" {
            p class="notice" role="status" {
                span class="spinner" aria-hidden="true" {} " Loading this round's forecasts…"
            }
        }
    }
}

/// Each pin with its station's forecast, low then high: `15° / 37°`.
pub fn map_marks<'a>(stations: &[StationForecast], pins: &'a [StationPin]) -> Vec<MapMark<'a>> {
    pins.iter()
        .map(|pin| {
            MapMark::new(pin, |metric| {
                stations
                    .iter()
                    .find(|station| station.station_id == pin.station_id)
                    .and_then(|station| {
                        station
                            .forecasts
                            .iter()
                            .find(|(of, ..)| *of == metric)
                            .and_then(|(_, value, _)| *value)
                    })
            })
        })
        .collect()
}

/// What the entry form's forecasts say once nobody can enter: that the competition is full, as
/// its badge says, or that its entries have closed; and where its leaderboard is.
pub fn entries_closed(competition: &CompetitionView) -> Markup {
    let leaderboard = format!("/competitions/{}/leaderboard", competition.id);
    html! {
        p class="notice" {
            @if competition.full_before_start() {
                "This competition is full. "
            } @else {
                "Entries have closed. "
            }
            a href=(leaderboard) { "View the leaderboard" }
        }
    }
}

/// Where winnings and refunds go, as one line. Refreshed when the user logs
/// in or out without touching the picks already made.
pub fn payout_line(
    competition_id: &str,
    terms: Option<&PayoutTermsQuote>,
    destination: &PayoutDestination,
) -> Markup {
    let refunds = terms.is_some_and(|terms| terms.arkade);
    let url = format!("/competitions/{competition_id}/entry-form/payout");
    html! {
        p id="entryPayoutDestination" class="payout-line"
          hx-get=(url) hx-trigger="fw:login from:body, fw:logout from:body" hx-swap="outerHTML" {
            @match (terms.map(|terms| terms.enabled), destination) {
                (Some(false), _) => {
                    "Winners of this competition submit a Lightning invoice after the result."
                }
                (_, PayoutDestination::LoggedOut) => {
                    "Log in to complete your entry."
                }
                (_, PayoutDestination::Address(address)) => {
                    "Winnings"
                    @if refunds { " and refunds" }
                    " go to " strong { (address) }
                }
                (_, PayoutDestination::NoAddress) => {
                    "No Lightning Address on your account: "
                    a href="/wallet" hx-get="/wallet" hx-target="#main-content" hx-push-url="true" { "add one" }
                    " to be paid automatically, or submit an invoice to collect winnings."
                }
            }
        }
    }
}

/// A station's forecast panel: the city, then a row of picks for each forecast. The city's
/// Satellite, Forecast and History buttons, on a strip between the two, open its region's loops,
/// its hourly forecast (`hourly`, its address) and its past results under them, which load only
/// then (`entry_form.js`).
fn station_picks(
    competition_id: &str,
    station: &StationForecast,
    hourly: Option<&str>,
    kind: PickKind,
) -> Markup {
    let city = match &station.station_name {
        Some(name) => city_name(name),
        None => station.station_id.clone(),
    };
    let loop_id = format!("loop-{}", station.station_id);
    let forecast_id = format!("forecast-{}", station.station_id);
    let history_panel = format!("history-{}", station.station_id);
    html! {
        fieldset class="station-picks" id=(format!("station-{}", station.station_id)) data-station=(station.station_id) {
            legend class="station-head" {
                span class="station-city" { (city) }
                span class="station-source" {
                    "NOAA forecast · "
                    span class="station-code" { (station.station_id) }
                    @if let Some(name) = &station.station_name {
                        (tip_end(&format!("Measured at {name} ({}). The forecast is NOAA's; the ranges come from how past forecasts missed.", station.station_id)))
                    }
                }
            }
            div class="station-strip" {
                @if station.satellite_loop.is_some() {
                    (loop_toggle(&loop_id, "Satellite", SATELLITE_ICON))
                }
                @if hourly.is_some() {
                    (loop_toggle(&forecast_id, "Forecast", FORECAST_ICON))
                }
                (loop_toggle(&history_panel, "History", HISTORY_ICON))
            }
            @if let Some(url) = &station.satellite_loop {
                (satellite::satellite_panel(&loop_id, url, &city))
            }
            @if let Some(url) = hourly {
                figure class="station-loop station-forecast" id=(forecast_id) hidden {
                    div id=(hourly_id(&station.station_id)) hx-get=(url) hx-trigger="fw:open once"
                        hx-swap="outerHTML" "hx-status:500"="swap:outerHTML" {
                        p class="notice" role="status" {
                            span class="spinner" aria-hidden="true" {} " Loading hourly forecasts from NOAA…"
                        }
                    }
                }
            }
            figure class="station-loop station-history" id=(history_panel) hidden {
                div id=(history_id(&station.station_id))
                    hx-get=(history_url(competition_id, &station.station_id)) hx-trigger="fw:open once"
                    hx-swap="outerHTML" "hx-status:500"="swap:outerHTML" {
                    p class="notice" role="status" {
                        span class="spinner" aria-hidden="true" {} " Loading past results…"
                    }
                }
            }
            div class="station-rows" {
                @for (metric, forecast, rule) in &station.forecasts {
                    @if let PickKind::Streak(_) = kind {
                        (streak_row(&station.station_id, &city, *metric, *forecast, *rule))
                    } @else {
                        (pick_row_with_captain(&station.station_id, *metric, *forecast, *rule, kind == PickKind::Showdown))
                    }
                }
            }
        }
    }
}

pub(crate) const SATELLITE_ICON: &str =
    "M12 8l4 4-4 4-4-4zM8.5 8.5L4 4M15.5 15.5L20 20M3 7l4-4M17 21l4-4\
    M5.5 14.5a4 4 0 0 0 4 4M2.5 15.5a6.5 6.5 0 0 0 6 6";
pub(crate) const HISTORY_ICON: &str = "M4 12a8 8 0 1 0 2.6-5.9M4 4v4h4M12 8v4.5l3 1.8";
pub(crate) const FORECAST_ICON: &str = "M7 18.5h9.5a4 4 0 0 0 .6-7.95A5.5 5.5 0 0 0 6.7 9.6 \
    4.5 4.5 0 0 0 7 18.5ZM15.5 3.5v1.2M20.2 5.4l-.9.9M21.8 10h-1.2";

/// A button that shows and hides the figure `controls`; `icon` is its outline on a 24 unit square.
pub(crate) fn loop_toggle(controls: &str, label: &str, icon: &str) -> Markup {
    html! {
        button type="button" class="station-loop-toggle" aria-expanded="false" aria-controls=(controls) {
            svg viewBox="0 0 24 24" aria-hidden="true" { path d=(icon) {} }
            (label)
        }
    }
}

/// How a ticket's payment stands, as the payment dialog shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketProgress {
    Waiting,
    Paid,
    Failed(&'static str),
}

impl From<&TicketStatus> for TicketProgress {
    fn from(status: &TicketStatus) -> Self {
        match status {
            TicketStatus::Created | TicketStatus::Reserved => TicketProgress::Waiting,
            TicketStatus::Paid | TicketStatus::Settled => TicketProgress::Paid,
            TicketStatus::Expired => {
                TicketProgress::Failed("Ticket payment expired. Please request a new ticket.")
            }
            TicketStatus::Used => TicketProgress::Failed("Ticket has already been used."),
            TicketStatus::Cancelled => TicketProgress::Failed("Competition has been cancelled."),
        }
    }
}

impl TicketProgress {
    /// The `HX-Trigger` header that tells `entry_form.js` the payment is
    /// over, once it is.
    pub fn event(self, ticket_id: &str) -> Option<String> {
        match self {
            TicketProgress::Waiting => None,
            TicketProgress::Paid => {
                Some(serde_json::json!({ "fw:ticket-paid": { "ticket_id": ticket_id } }).to_string())
            }
            TicketProgress::Failed(message) => {
                Some(serde_json::json!({ "fw:ticket-failed": { "ticket_id": ticket_id, "message": message } }).to_string())
            }
        }
    }
}

/// The payment dialog's status line. While the ticket is unpaid it asks
/// again every 2 s, replacing itself; once paid or failed it stops. A tick
/// while a request is still out (a Nostr extension waiting for approval, say)
/// is dropped, so no request is left queued to run after the paid answer.
pub fn ticket_status(url: &str, progress: TicketProgress) -> Markup {
    html! {
        @match progress {
            TicketProgress::Waiting => {
                div id="paymentStatus" class="mt-4" hx-get=(url) hx-trigger="every 2s" hx-sync="drop"
                    hx-swap="outerHTML" {
                    p { "Waiting for payment..." }
                    progress class="progress is-info" max="100" {}
                }
            }
            TicketProgress::Paid => {
                div id="paymentStatus" class="mt-4" { p class="has-text-success" { "Payment received!" } }
            }
            TicketProgress::Failed(message) => {
                div id="paymentStatus" class="mt-4" { p class="has-text-danger" { (message) } }
            }
        }
    }
}

/// Thresholds and a range for one forecast, as radio buttons named `KPWM_temp_high`, none
/// checked at first; choosing the checked one again takes the pick back (`entry_form.js`).
/// The buttons sit beside the forecast's thermometer, each bound written once on its scale.
/// Each button says which side it takes; its label reads the whole pick.
pub(crate) fn pick_row(
    station_id: &str,
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
) -> Markup {
    pick_row_with_captain(station_id, metric, forecast, rule, false)
}

fn pick_row_with_captain(
    station_id: &str,
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
    showdown: bool,
) -> Markup {
    use coordinator_core::{leaderboard::progress::ParRule, oracle::ValueOptions};
    let name = format!("{station_id}_{}", metric.id());

    if metric.is_categorical() {
        let forecast_phase = forecast.and_then(ValueOptions::from_phase_code);
        let options = [
            ("dry", ValueOptions::Dry),
            ("rain", ValueOptions::Rain),
            ("mix", ValueOptions::Mix),
            ("snow", ValueOptions::Snow),
        ];
        return html! {
            div class="pick-row is-categorical" data-pick-key=(name) {
                div class="pick-metric" {
                    span class="pick-label" { (metric.label()) }
                    @match forecast {
                        Some(value) => {
                            strong class=(format!("pick-forecast pixel {}", metric.color())) {
                                (metric.short_value(value))
                            }
                        }
                        None => { span class="pick-forecast is-missing" { "no forecast yet" } }
                    }
                    @if showdown {
                        button type="button" class="captain-toggle"
                               data-captain-target=(station_id)
                               data-captain-metric=(metric.id())
                               aria-pressed="false"
                               disabled[forecast_phase.is_none() || rule.is_none()]
                               title="Star this pick as your 2× Captain" {
                            "★ 2×"
                        }
                    }
                }
                div class="pick-line" data-metric=(metric.id()) {
                    div class="pick-options is-phase" role="radiogroup" aria-label=(format!("{} at {station_id}", metric.label())) {
                        @for (value, pick) in &options {
                            @let is_forecast = forecast_phase.as_ref() == Some(pick);
                            @let pts_note = if showdown {
                                if is_forecast { "10 pts · forecast" } else { "15 pts · upset" }
                            } else if is_forecast {
                                "10 pts · forecast"
                            } else {
                                "20 pts · upset"
                            };
                            label class=(format!("pick-option is-{value}{}", if is_forecast { " is-forecast" } else { "" }))
                                  title=(format!("{} ({pts_note})", format::pick_word(pick, rule))) {
                                input type="radio" name=(name) value=(value) disabled[forecast_phase.is_none() || rule.is_none()]
                                      aria-label=(format!("{} at {station_id} ({pts_note})", format::pick_word(pick, rule)));
                                span class="pick-choice" {
                                    (format::pick_word(pick, rule))
                                    small { (pts_note) }
                                }
                            }
                        }
                    }
                }
            }
        };
    }

    let options = [
        ("under", ValueOptions::Under),
        ("par", ValueOptions::Par),
        ("over", ValueOptions::Over),
    ];
    let within_tol = match (rule, metric.par_rule()) {
        (Some(Rule::Fixed), ParRule::Within(tol)) => Some(tol),
        _ => None,
    };
    let bounds = forecast.zip(rule).map(|(forecast, rule)| match rule {
        Rule::Line { lower, upper } => (forecast, forecast + lower, forecast + upper),
        Rule::Fixed => match within_tol {
            Some(tol) => (forecast, (forecast - tol).max(0.0), forecast + tol),
            None => (forecast, forecast, forecast),
        },
    });
    // Zero-baseline safeguard: precipitation/snowfall cannot go negative, so disable `under`
    // whenever the lower cut is at or below 0.0 (both under Fixed tolerance and calibrated lines).
    let under_impossible = metric.is_precip_or_snow()
        && match (forecast, rule, within_tol) {
            (Some(f), Some(Rule::Line { lower, .. }), _) => f + lower <= 0.0,
            (Some(f), Some(Rule::Fixed), Some(tol)) => f - tol <= 0.0,
            _ => false,
        };
    html! {
        div class="pick-row" data-pick-key=(name) {
            div class="pick-metric" {
                span class="pick-label" { (metric.label()) }
                @match forecast {
                    Some(value) => {
                        strong class=(format!("pick-forecast pixel {}", metric.color()))
                               title=[metric.hint(value)] {
                            (metric.short_value(value))
                        }
                    }
                    None => { span class="pick-forecast is-missing" { "no forecast yet" } }
                }
                @if showdown {
                    button type="button" class="captain-toggle"
                           data-captain-target=(station_id)
                           data-captain-metric=(metric.id())
                           aria-pressed="false"
                           disabled[bounds.is_none()]
                           title="Star this pick as your 2× Captain" {
                        "★ 2×"
                    }
                }
            }
            div class="pick-line" data-metric=(metric.id()) {
                div class="pick-options" role="radiogroup" aria-label=(format!("{} at {station_id}", metric.label())) {
                    @for (value, pick) in &options {
                        @let disabled = bounds.is_none() || (matches!(pick, ValueOptions::Under) && under_impossible);
                        label class=(format!("pick-option is-{value}"))
                              title=[if matches!(pick, ValueOptions::Under) && under_impossible {
                                  Some("Cannot finish below 0.00\"".to_owned())
                              } else {
                                  format::pick_hint(metric, forecast, rule, pick)
                              }] {
                            input type="radio" name=(name) value=(value) disabled[disabled]
                                  aria-label=(format::pick_target(metric, forecast, rule, pick));
                            span class="pick-choice" {
                                @if matches!(pick, ValueOptions::Par) && within_tol.is_some() {
                                    "In range"
                                } @else {
                                    (format::pick_word(pick, rule))
                                }
                            }
                        }
                    }
                }
                (thermometer(bounds, false))
            }
        }
    }
}

/// A Streak pick's row: the forecast's thermometer with its two sides beside it, the warm one
/// on top, each with the one number it needs. The warm side's number sits below the cool
/// side's, so a reading between them wins for both; the scale shows only the picked side's, so
/// the choice reads as one or the other. Every side on the page shares one radio group, as a
/// round takes one pick.
fn streak_row(
    station_id: &str,
    city: &str,
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
) -> Markup {
    let bounds = forecast.zip(rule).map(|(forecast, rule)| match rule {
        Rule::Line { lower, upper } => (forecast, forecast + lower, forecast + upper),
        Rule::Fixed => (forecast, forecast, forecast),
    });
    html! {
        div class="pick-row" data-pick-key=(format!("{station_id}_{}", metric.id())) {
            div class="pick-metric" {
                span class="pick-label" { (metric.label()) }
                @match forecast {
                    Some(value) => {
                        strong class=(format!("pick-forecast pixel {}", metric.color()))
                               title=[metric.hint(value)] {
                            (metric.short_value(value))
                        }
                    }
                    None => { span class="pick-forecast is-missing" { "no forecast yet" } }
                }
            }
            div class="pick-line is-streak" data-metric=(metric.id()) {
                div class="pick-options" role="group" aria-label=(format!("{} in {city}", metric.label())) {
                    // Bottom up, as the column is drawn: the cool side, then the warm.
                    @for warm in [false, true] {
                        @let wins = format::streak_target(metric, forecast, rule, warm);
                        @let side = format::streak_word(metric, warm);
                        @let needs = bounds.map(|(_, low, high)| match warm {
                            true => format!("≥ {low:.1}{}", metric.short_unit()),
                            false => format!("≤ {high:.1}{}", metric.short_unit()),
                        });
                        label class=(format!("pick-option is-{}", if warm { "warm" } else { "cool" }))
                              title=[wins.as_ref().map(|wins| format!("{side} wins at {wins}"))] {
                            input type="radio" name="streak-pick"
                                  value=(if warm { "not_under" } else { "not_over" })
                                  data-target=(station_id) data-metric=(metric.id())
                                  data-label=[wins.as_ref().map(|wins| format!("{city} {} · {side} · wins at {wins}", metric.label()))]
                                  data-city=(city) data-needs=[wins.as_ref()]
                                  aria-label=(format!("{city} {}: {side}{}", metric.label(), wins.as_ref().map(|wins| format!(", wins at {wins}")).unwrap_or_default()))
                                  disabled[rule.is_none()];
                            span class="pick-choice" {
                                (side)
                                @if let Some(needs) = needs { small { (needs) } }
                            }
                        }
                    }
                }
                (thermometer(bounds, true))
            }
        }
    }
}

/// A pick's height (entry_form.css): each forecast is a thermometer with its three picks stacked
/// beside the tube, Over on top.
const GLASS_ZONE: f64 = 44.0;

/// A forecast's thermometer: empty until a pick fills it from the bulb up through the pick's part
/// (entry_form.css), with the forecast marked beside it and the bounds on the scale. For Streak
/// each bound is a side's number, shown once that side is picked. SVG units are CSS pixels, so
/// it lines up with the picks.
fn thermometer(bounds: Option<(f64, f64, f64)>, streak: bool) -> Markup {
    use crate::fragments::leaderboard::strip_position;
    const TUBE: f64 = 31.0;
    let top_of_bulb = 3.0 * GLASS_ZONE;
    let bulb = top_of_bulb + 18.0;
    let marks = bounds.map(|(forecast, low, high)| {
        let level = top_of_bulb * (1.0 - strip_position(forecast, low, high) / 100.0);
        // Bare numbers, as on a thermometer, since the column's head names the unit. Both
        // take a decimal when either needs one, so they line up.
        let decimals = usize::from([low, high].iter().any(|v| (v - v.round()).abs() >= 0.05));
        let bounds = if high > low {
            vec![
                (GLASS_ZONE, format!("{high:.decimals$}"), "not_over"),
                (2.0 * GLASS_ZONE, format!("{low:.decimals$}"), "not_under"),
            ]
        } else {
            vec![(1.5 * GLASS_ZONE, format!("{:.0}", forecast.round()), "")]
        };
        (level, bounds)
    });
    // Where each pick's fill runs, top to bottom. The tube fills from the bulb up through a
    // side's part; a Streak side lights the two parts it wins on.
    let fills: &[(&str, f64, f64)] = if streak {
        &[
            ("not_under", 0.0, 2.0 * GLASS_ZONE),
            ("not_over", GLASS_ZONE, bulb),
        ]
    } else {
        &[
            ("over", 0.0, bulb),
            ("par", GLASS_ZONE, bulb),
            ("under", 2.0 * GLASS_ZONE, bulb),
        ]
    };
    html! {
        svg class="pick-glass" aria-hidden="true" {
            rect class="glass-tube" x=(TUBE - 8.0) y="-4" width="16" height=(bulb + 4.0) rx="8" {}
            circle class="glass-tube" cx=(TUBE) cy=(bulb) r="14" {}
            @if marks.is_some() {
                @for (value, top, bottom) in fills {
                    rect class=(format!("glass-fill glass-fill-{value}")) x=(TUBE - 4.0) y=(top)
                         width="8" height=(bottom - top) rx="4" {}
                }
            }
            circle class="glass-bulb" cx=(TUBE) cy=(bulb) r="10" {}
            circle class="glass-shine" cx=(TUBE - 4.0) cy=(bulb - 4.0) r="3" {}
            @for y in (1..12).map(|step| f64::from(step) * GLASS_ZONE / 4.0).filter(|y| y % GLASS_ZONE != 0.0) {
                line class="glass-tick" x1=(TUBE - 12.0) x2=(TUBE - 9.0) y1=(y) y2=(y) {}
            }
            @if let Some((level, bounds)) = &marks {
                @for (y, value, side) in bounds {
                    @let bound = html! {
                        line class="glass-bound-line" x1=(TUBE - 13.0) x2=(TUBE + 8.0) y1=(y) y2=(y) {}
                        text class="glass-bound" x=(TUBE - 15.0) y=(y + 3.0) { (value) }
                    };
                    @if streak {
                        g class=(format!("glass-side-{side}")) { (bound) }
                    } @else {
                        (bound)
                    }
                }
                path class="glass-mark" d=(format!("M{} {level:.1}l6 -4v8z", TUBE + 9.0)) {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unpaid_entry_says_when_its_invoice_expires_and_that_pay_pays_it() {
        let now = time::macros::datetime!(2026-10-06 12:00 UTC);
        let ticket = UnpaidTicket {
            ticket_id: uuid::Uuid::from_u128(7),
            competition_id: uuid::Uuid::from_u128(1),
            invoice_expires_at: Some(now + time::Duration::minutes(42)),
        };
        let html = unpaid_notice("c1", Some(&ticket), now).into_string();
        assert!(html.contains(r#"id="entryUnpaid""#));
        assert!(html.contains(&format!(r#"data-ticket-id="{}""#, ticket.ticket_id)));
        assert!(html.contains("You have an unpaid entry; its invoice expires in 42 min."));
        assert!(html.contains("Continue below to pay the existing invoice."));
        // Reloaded on log-in and log-out, signed (htmx_auth.js), without touching the picks.
        assert!(html.contains(r#"hx-get="/competitions/c1/entry-form/unpaid""#));
        assert!(html.contains(r#"hx-trigger="fw:login from:body, fw:logout from:body""#));
        assert!(!html.contains("checkbox"), "no extra consent");

        let waiting = UnpaidTicket {
            invoice_expires_at: None,
            ..ticket
        };
        let html = unpaid_notice("c1", Some(&waiting), now).into_string();
        assert!(html.contains("You have an unpaid entry. Continue below"));

        let none = unpaid_notice("c1", None, now).into_string();
        assert!(
            none.contains(r#"id="entryUnpaid""#),
            "kept for the log-in reload"
        );
        assert!(!none.contains("data-ticket-id") && !none.contains("unpaid entry"));
    }

    #[test]
    fn the_entry_form_carries_the_unpaid_entry_beside_pay() {
        let ticket = UnpaidTicket {
            ticket_id: uuid::Uuid::from_u128(7),
            competition_id: uuid::Uuid::from_u128(1),
            invoice_expires_at: None,
        };
        let html = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Ready {
                stations: vec![station()],
                pins: vec![],
                heat: vec![],
            },
            Some(&terms(true)),
            &PayoutDestination::Address("thor@lnurl.5day4cast.com".into()),
            NetworkFee::Estimate(50),
            Some(&ticket),
            PaidNotice::default(),
        )
        .into_string();
        let notice = html.find("You have an unpaid entry").unwrap();
        assert!(notice < html.find(r#"id="submitEntry""#).unwrap());
        assert!(!form(PayoutDestination::NoAddress).contains("unpaid entry"));
    }

    #[test]
    fn a_paid_ticket_says_to_make_picks_and_pay_enters_without_paying() {
        let now = time::macros::datetime!(2026-10-06 12:00 UTC);
        let mut ticket = PaidTicket {
            ticket_id: uuid::Uuid::from_u128(7),
            competition_id: uuid::Uuid::from_u128(1),
            entry_id: uuid::Uuid::from_u128(8),
            ephemeral_pubkey: Some("02aa".into()),
            finish_by: now + time::Duration::minutes(42),
        };
        let html = paid_notice(
            "c1",
            PaidNotice {
                ticket: Some(&ticket),
                ..PaidNotice::default()
            },
            now,
        )
        .into_string();
        assert!(html.contains(r#"id="entryPaid""#));
        assert!(html.contains(&format!(r#"data-ticket-id="{}""#, ticket.ticket_id)));
        assert!(html.contains(&format!(r#"data-entry-id="{}""#, ticket.entry_id)));
        assert!(html.contains(r#"data-entry-key="02aa""#));
        assert!(html.contains("Paid — finish your entry. 42 min left."));
        // Reloaded on log-in and log-out, signed (htmx_auth.js), without touching the picks.
        assert!(html.contains(r#"hx-get="/competitions/c1/entry-form/paid""#));
        assert!(html.contains(r#"hx-trigger="fw:login from:body, fw:logout from:body""#));
        let none = paid_notice("c1", PaidNotice::default(), now).into_string();
        assert!(
            none.contains(r#"id="entryPaid""#),
            "kept for the log-in reload"
        );
        assert!(!none.contains("data-ticket-id") && !none.contains("Paid —"));

        // The form says how long is left from the time it is rendered.
        ticket.finish_by = time::OffsetDateTime::now_utc() + time::Duration::minutes(42);
        let form = |paid: Option<&PaidTicket>, fee: NetworkFee| {
            entry_form(
                &view("c1", Phase::Upcoming, 60),
                &Forecasts::Ready {
                    stations: vec![station()],
                    pins: vec![],
                    heat: vec![],
                },
                Some(&terms(true)),
                &PayoutDestination::Address("thor@lnurl.5day4cast.com".into()),
                fee,
                None,
                PaidNotice {
                    ticket: paid,
                    ..PaidNotice::default()
                },
            )
            .into_string()
        };
        let html = form(Some(&ticket), NetworkFee::Estimate(50));
        let notice = html.find("Paid — finish your entry").unwrap();
        let button = html.find(r#"id="submitEntry""#).unwrap();
        assert!(notice < button);
        assert!(html[notice..button].contains(" min left."));
        assert!(
            html[button..].contains(">Enter</button>"),
            "nothing more to pay"
        );
        assert!(
            html.contains(r#"data-pay-label="Lock in "#),
            "the label to go back to"
        );
        // Paused entries take no new money; a paid ticket is still entered.
        let paused = form(Some(&ticket), NetworkFee::Paused(600));
        let button = paused.find(r#"id="submitEntry""#).unwrap();
        assert!(
            !paused[button..paused[button..].find('>').unwrap() + button].contains(" disabled")
        );
        assert!(paused[button..].contains(">Enter</button>"));
        let unpaid = form(None, NetworkFee::Estimate(50));
        assert!(!unpaid.contains("Paid — finish"));
        assert!(unpaid.contains(" sats</button>"));
    }

    /// A player whose paid ticket lapsed is told so once, however many lapsed, beside the usual
    /// Pay, which starts a new entry: the notice carries no ticket for Pay to enter.
    #[test]
    fn a_lapsed_paid_ticket_is_mentioned_once_and_pay_starts_a_new_entry() {
        let now = time::macros::datetime!(2026-10-06 12:00 UTC);
        let lapsed = PaidNotice {
            lapsed: true,
            ..PaidNotice::default()
        };
        let html = paid_notice("c1", lapsed, now).into_string();
        assert_eq!(html.matches(LAPSED_ENTRY).count(), 1);
        assert!(
            html.contains("Your earlier entry wasn't finished in time; its fee is being refunded")
        );
        assert!(!html.contains("data-ticket-id") && !html.contains("Paid —"));
        // Reloaded on log-in and log-out with the rest of the notice.
        assert!(html.contains(r#"hx-get="/competitions/c1/entry-form/paid""#));

        let form = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Ready {
                stations: vec![station()],
                pins: vec![],
                heat: vec![],
            },
            Some(&terms(true)),
            &PayoutDestination::Address("thor@lnurl.5day4cast.com".into()),
            NetworkFee::Estimate(50),
            None,
            lapsed,
        )
        .into_string();
        let notice = form.find(LAPSED_ENTRY).unwrap();
        let button = form.find(r#"id="submitEntry""#).unwrap();
        assert!(notice < button);
        assert_eq!(form.matches(LAPSED_ENTRY).count(), 1);
        assert!(
            form[button..].contains(" sats</button>"),
            "Pay pays for a new entry"
        );
        assert!(!form.contains(r#"type="checkbox""#), "no extra consent");

        // Beside a paid ticket still to enter, both are said, and Pay enters that ticket.
        let ticket = PaidTicket {
            ticket_id: uuid::Uuid::from_u128(7),
            competition_id: uuid::Uuid::from_u128(1),
            entry_id: uuid::Uuid::from_u128(8),
            ephemeral_pubkey: None,
            finish_by: now + time::Duration::minutes(42),
        };
        let both = paid_notice(
            "c1",
            PaidNotice {
                ticket: Some(&ticket),
                lapsed: true,
                ..PaidNotice::default()
            },
            now,
        )
        .into_string();
        assert!(both.contains(&format!(r#"data-ticket-id="{}""#, ticket.ticket_id)));
        assert!(both.contains("42 min left."));
        assert_eq!(both.matches(LAPSED_ENTRY).count(), 1);
        assert!(both.find("Paid —").unwrap() < both.find(LAPSED_ENTRY).unwrap());
    }

    /// In a single competition a lapsed paid ticket still counts as the player's entry: the form
    /// says so once and shows no Pay, and its notice tells `entry_form.js` to keep it hidden. A
    /// paid ticket still to enter keeps Enter.
    #[test]
    fn a_lapsed_entry_that_still_counts_hides_pay() {
        let now = time::macros::datetime!(2026-10-06 12:00 UTC);
        let refused = PaidNotice {
            lapsed: true,
            pay_refused: true,
            ..PaidNotice::default()
        };
        let notice = paid_notice("c1", refused, now).into_string();
        assert!(notice.contains(r#"data-pay-refused="true""#));
        assert_eq!(notice.matches(LAPSED_ENTRY).count(), 1);

        let html = form_with(refused);
        assert_eq!(html.matches(LAPSED_ENTRY).count(), 1);
        assert!(
            html.contains(
                r#"id="submitEntry" class="button is-primary is-medium is-fullwidth is-hidden""#
            ),
            "{html}"
        );
        // Where the lapsed ticket does not count, Pay starts a new entry.
        let open = form_with(PaidNotice {
            lapsed: true,
            ..PaidNotice::default()
        });
        assert!(
            open.contains(r#"id="submitEntry" class="button is-primary is-medium is-fullwidth""#)
        );
        // With no picks made yet, Pay looks unavailable.
        assert!(open.contains(r#"is-fullwidth" aria-disabled="true""#));
        assert!(!open.contains("data-pay-refused"));

        let ticket = PaidTicket {
            ticket_id: uuid::Uuid::from_u128(7),
            competition_id: uuid::Uuid::from_u128(1),
            entry_id: uuid::Uuid::from_u128(8),
            ephemeral_pubkey: None,
            finish_by: time::OffsetDateTime::now_utc() + time::Duration::minutes(42),
        };
        let enter = form_with(PaidNotice {
            ticket: Some(&ticket),
            ..refused
        });
        assert!(
            enter.contains(r#"id="submitEntry" class="button is-primary is-medium is-fullwidth""#)
        );
        assert!(enter.contains(">Enter</button>"));
        assert!(!enter.contains("data-pay-refused"));
    }

    #[test]
    fn a_ticket_polls_until_it_is_paid_or_fails() {
        let url = "/competitions/c1/tickets/t1/status";
        let waiting =
            ticket_status(url, TicketProgress::from(&TicketStatus::Reserved)).into_string();
        assert!(waiting.contains(
            r#"hx-get="/competitions/c1/tickets/t1/status" hx-trigger="every 2s" hx-sync="drop""#
        ));
        assert_eq!(TicketProgress::Waiting.event("t1"), None);

        let paid = TicketProgress::from(&TicketStatus::Settled);
        assert!(!ticket_status(url, paid).into_string().contains("hx-get"));
        let event: serde_json::Value = serde_json::from_str(&paid.event("t1").unwrap()).unwrap();
        assert_eq!(event["fw:ticket-paid"]["ticket_id"], "t1");

        let expired = TicketProgress::from(&TicketStatus::Expired);
        let html = ticket_status(url, expired).into_string();
        assert!(!html.contains("hx-get") && html.contains("expired"));
        let event: serde_json::Value = serde_json::from_str(&expired.event("t1").unwrap()).unwrap();
        assert_eq!(event["fw:ticket-failed"]["ticket_id"], "t1");
        assert!(event["fw:ticket-failed"]["message"]
            .as_str()
            .unwrap()
            .contains("expired"));
    }
    use crate::pages::competitions::tests::view;
    use coordinator_core::{competition::WindowShape, leaderboard::Phase};

    fn terms(arkade: bool) -> PayoutTermsQuote {
        PayoutTermsQuote {
            enabled: true,
            relative_locktime_block_delta: 2880,
            max_fee_rate_sat_vb: 100,
            arkade,
        }
    }

    fn station() -> StationForecast {
        StationForecast {
            station_id: "KPWM".into(),
            station_name: Some("Portland International, ME".into()),
            satellite_loop: Some("/satellite/ne".into()),
            forecasts: vec![
                (Metric::TempHigh, Some(69.0), Some(Rule::Fixed)),
                (Metric::TempLow, Some(41.0), Some(Rule::Fixed)),
                (Metric::WindSpeed, Some(7.0), Some(Rule::Fixed)),
            ],
        }
    }

    fn form(destination: PayoutDestination) -> String {
        entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Ready {
                stations: vec![station()],
                pins: vec![],
                heat: vec![],
            },
            Some(&terms(true)),
            &destination,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string()
    }

    /// A logged-in player's form, saying `paid` of their paid tickets without an entry.
    fn form_with(paid: PaidNotice<'_>) -> String {
        entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Ready {
                stations: vec![station()],
                pins: vec![],
                heat: vec![],
            },
            Some(&terms(true)),
            &PayoutDestination::Address("thor@lnurl.5day4cast.com".into()),
            NetworkFee::Estimate(50),
            None,
            paid,
        )
        .into_string()
    }

    #[test]
    fn streak_shows_a_round_one_picker_instead_of_single_game_inputs() {
        let mut competition = view("weekly", Phase::Upcoming, 60);
        competition.scoring_rules = ScoringRules::Streak;
        competition.number_of_values_per_entry = 1;
        competition.end = competition.start + time::Duration::weeks(12);
        let render = |fee| {
            entry_form(
                &competition,
                &Forecasts::Ready {
                    stations: vec![],
                    pins: vec![],
                    heat: vec![],
                },
                Some(&terms(true)),
                &PayoutDestination::Address("player@example.org".into()),
                fee,
                None,
                PaidNotice::default(),
            )
            .into_string()
        };
        let html = render(NetworkFee::Estimate(50));
        assert!(html.contains(r#"data-scoring-rules="streak""#));
        assert!(html.contains("12 weeks"));
        assert!(html.contains("data-streak-join"));
        assert!(html.contains("Make your Round 1 pick"));
        assert!(html.contains("pay once for the whole season"));
        assert!(
            html.contains(r#"<div id="entryForecasts" hx-get="/competitions/weekly/entry-forecasts" hx-trigger="load""#),
            "the round's forecasts load after the form: {html}"
        );
        assert!(!html.contains("without making a pick"));
        for wrong in [
            "pickCount",
            "pickMeter",
            "pickSummary",
            "Make your picks",
            "Lock in",
            r#"class="pick-row""#,
            r#"type="radio""#,
        ] {
            assert!(!html.contains(wrong), "{wrong}");
        }
        let button = html
            .split_once(r#"id="submitEntry""#)
            .unwrap()
            .1
            .split_once("</button>")
            .unwrap()
            .0;
        assert!(button.contains(r#"aria-disabled="false""#));
        assert!(!button.contains(" disabled"));
        assert!(button.ends_with(">Join Survivor Pool · 5,300 sats"));
        assert!(
            html.contains(r#"data-weekly="Survivor Pool""#)
                && html.contains("Weekly Survivor Pool")
        );
        assert!(render(NetworkFee::SettleOnly).contains(r#"disabled aria-disabled="true""#));
    }

    /// A Streak round's forecasts are one radio group: each forecast's warm and cool side, worded
    /// for its metric, with what each needs against today's forecast.
    #[test]
    fn a_streak_round_offers_two_sides_of_each_forecast_as_one_pick() {
        let mut station = station();
        let line = Rule::Line {
            lower: -2.3,
            upper: 1.5,
        };
        station.forecasts = vec![
            (Metric::TempHigh, Some(47.0), Some(line)),
            (Metric::TempLow, None, Some(line)),
            (Metric::WindSpeed, Some(10.0), None),
        ];
        let round = StreakRound {
            number: 3,
            start: time::macros::datetime!(2026-12-20 02:50 UTC),
            end: time::macros::datetime!(2026-12-21 02:50 UTC),
        };
        let html = forecast_choices(
            "c1",
            &Forecasts::Ready {
                stations: vec![station],
                pins: vec![],
                heat: vec![],
            },
            PickKind::Streak(Some(round)),
            0,
        )
        .into_string();
        assert!(html.contains(r#"data-streak-round="3""#));
        assert!(html.contains("Round 3 picks lock") && html.contains("Round 3 plays"));
        assert!(
            html.contains(r#"data-needs="44.7°F or more""#),
            "the entry panel's number"
        );
        assert_eq!(
            html.matches(r#"name="streak-pick""#).count(),
            6,
            "one group for the page"
        );
        assert!(html.contains(r#"value="not_under" data-target="KPWM" data-metric="temp_high""#));
        assert!(
            html.contains("High · Warmer · wins at 44.7°F or more"),
            "{html}"
        );
        assert!(html.contains("High · Cooler · wins at 48.5°F or less"));
        assert!(
            html.contains("Low · Warmer · wins at no more than 2.3°F under the forecast"),
            "without a forecast, against the one it will be judged on"
        );
        assert!(html.contains(">Warmer<small>≥ 44.7°</small>"), "{html}");
        assert!(html.contains(">Cooler<small>≤ 48.5°</small>"));
        assert!(
            html.contains(r#"<g class="glass-side-not_under"><line class="glass-bound-line""#)
                && html.contains(r#"<g class="glass-side-not_over">"#),
            "each side's number shows on the scale only once it is picked"
        );
        assert!(html.contains(">Windier<") && html.contains(">Calmer<"));
        assert_eq!(
            html.matches(" disabled>").count(),
            2,
            "wind has no line yet"
        );
        assert!(html.contains("glass-fill-not_under") && html.contains("glass-fill-not_over"));
        assert!(!html.contains("captain-toggle") && !html.contains(r#"value="par""#));

        let over = forecast_choices(
            "c1",
            &Forecasts::Ready {
                stations: vec![],
                pins: vec![],
                heat: vec![],
            },
            PickKind::Streak(None),
            0,
        )
        .into_string();
        assert!(over.contains("No round is open for picks."));
    }

    #[test]
    fn entry_form_shows_the_ticket_price_the_browser_approves() {
        let html = form(PayoutDestination::LoggedOut);
        assert!(html.contains(r#"data-ticket-price="5250""#));
        assert!(html.contains(r#"data-network-fee="50""#));
        assert!(html.contains(r#"<span id="ticketTotal">5,300 sats</span>"#));
        assert!(html.contains("Lock in 9 picks · 5,300 sats"));
        // At the start of its line, so its bubble grows rightwards and stays on a phone.
        assert!(html.contains(r#"<dt>Locks in<span class="tip tip-start""#));
    }

    #[test]
    fn entry_form_shows_only_the_total_and_does_not_understate_an_unknown_fee() {
        let html = form(PayoutDestination::LoggedOut);
        assert!(html.contains(r#"<dt>Entry fee</dt><dd><span id="ticketTotal">5,300 sats</span>"#));
        assert!(!html.contains("price-details") && !html.contains("Pot contribution"));
        let unavailable = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Pending(Pending::Loading),
            Some(&terms(true)),
            &PayoutDestination::LoggedOut,
            NetworkFee::Unavailable,
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(unavailable.contains(r#"<span id="ticketTotal">Unavailable right now</span>"#));
        assert!(!unavailable.contains("data-network-fee"));
        assert!(unavailable.contains("Lock in picks"));
    }

    /// What winning pays sits beside the price: first place's prize.
    #[test]
    fn entry_form_shows_what_first_place_wins() {
        let html = form(PayoutDestination::LoggedOut);
        assert!(
            html.contains(r#"<dt>1st wins</dt><dd>15,000 sats<span class="fact-note prize-note">Ties go to the earliest entry</span></dd>"#),
            "{html}"
        );
        let mut two = view("c1", Phase::Upcoming, 60);
        two.paid_places = 2;
        let html = entry_form(
            &two,
            &Forecasts::Pending(Pending::Loading),
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains("10,500 sats") && html.contains("1st 70% · 2nd 30%"));
        assert!(!html.contains("winner takes all"));
    }

    /// The default competition: one pool of 20 seats paying two places from ten players.
    #[test]
    fn a_one_pool_queue_shows_its_seats_and_how_the_prizes_split() {
        let mut competition = crate::pages::competitions::tests::queued("q", 3);
        competition.paid_places = 2;
        if let crate::pages::competitions::Queue::Queued(queue) = &mut competition.queue {
            queue.max_players = 20;
            queue.max_entries = Some(20);
        }
        let html = entry_form(
            &competition,
            &Forecasts::Pending(Pending::Loading),
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains("3 of 20 seats filled · 17 left"), "{html}");
        assert!(html.contains("1st 70% · 2nd 30%"));
        assert!(html.contains("Under 10 players: winner takes all"));
        assert!(html.contains("Ties go to the earliest entry"));
        assert!(html.contains("Up to 20 players, all in one pool"));
        // Three players so far: first place takes their whole pot.
        assert!(html.contains("<dd>15,000 sats"));
    }

    /// A form whose competition filled while it loaded says the competition is full, as its
    /// badge does; one whose entries closed for any other reason says so.
    #[test]
    fn a_full_competition_says_it_is_full_not_that_entries_closed() {
        use crate::pages::competitions::{
            phase_badge,
            tests::{queued, twenty_seats},
            Queue,
        };
        let says = |competition: &CompetitionView| {
            let html = entries_closed(competition).into_string();
            let leaderboard = format!(r#"href="/competitions/{}/leaderboard""#, competition.id);
            assert!(html.contains(&leaderboard), "{html}");
            let badge = phase_badge(competition).into_string();
            let full = html.contains("This competition is full.");
            assert_eq!(full, badge.contains(">Full</span>"), "{html} {badge}");
            assert_ne!(full, html.contains("Entries have closed."), "{html}");
            full
        };

        // Every seat of a single competition taken.
        let mut single = view("c1", Phase::Upcoming, 60);
        single.total_entries = single.total_allowed_entries;
        single.can_enter = false;
        assert!(says(&single));

        // 19 paid and the last seat held for an unpaid invoice: full until the hold lapses.
        let mut held = twenty_seats(19);
        if let Queue::Queued(queue) = &mut held.queue {
            queue.held = Some(20);
        }
        held.can_enter = false;
        assert!(says(&held));

        // A queue without a seat count that takes no more entries has closed them.
        let mut capped = queued("q", 200);
        capped.can_enter = false;
        assert!(!says(&capped));

        // Once its window opens, no competition is full: its entries have closed.
        let mut started = view("c1", Phase::Live, -10);
        started.total_entries = started.total_allowed_entries;
        started.can_enter = false;
        assert!(!says(&started));
    }

    /// A competition taking fewer picks than it has rows says how many of them, and counts down.
    #[test]
    fn the_form_says_how_many_of_the_rows_to_pick() {
        let mut competition = view("c1", Phase::Upcoming, 60);
        competition.locations = vec!["KPWM".into(), "KBOS".into(), "KJFK".into(), "KORD".into()];
        competition.number_of_values_per_entry = 3;
        let some = entry_form(
            &competition,
            &Forecasts::Pending(Pending::Loading),
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(
            some.contains(r#"<span class="pick-count" id="pickCount">0 of 3</span>"#),
            "{some}"
        );
        assert!(some.contains(r#"data-max-values="3" data-pick-rows="12""#));

        competition.number_of_values_per_entry = 12;
        let all = entry_form(
            &competition,
            &Forecasts::Pending(Pending::Loading),
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(all.contains(r#"<span class="pick-count" id="pickCount">0 of 12</span>"#));
    }

    #[test]
    fn only_a_competition_allowing_several_entries_per_player_says_so() {
        assert!(!form(PayoutDestination::LoggedOut).contains("Per player"));
        let mut competition = view("c1", Phase::Upcoming, 60);
        competition.max_entries_per_player = 3;
        let html = entry_form(
            &competition,
            &Forecasts::Pending(Pending::Loading),
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains("up to 3 entries"));
    }

    /// The deadline is a fact of its own, and how scoring works is a link to the help page
    /// rather than a paragraph on the form.
    #[test]
    fn entry_form_shows_the_deadline_and_links_the_rules() {
        let html = form(PayoutDestination::LoggedOut);
        assert!(html.contains("Locks in"));
        // Localized, it names the reader's zone: the one time on the form.
        assert_eq!(html.matches("data-zone").count(), 1);
        assert!(
            !html.contains("Window"),
            "the deadline is the one time the form needs"
        );
        assert!(html.contains(r#"href="/help#scoring""#));
        assert!(!html.contains("scores 20 points"));
        assert!(!html.contains("Pick as many readings"));
    }

    /// While entries are paused the form says so before any picks are made, and cannot be
    /// submitted.
    #[test]
    fn entry_form_says_when_entries_are_paused() {
        let html = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Pending(Pending::Loading),
            Some(&terms(true)),
            &PayoutDestination::LoggedOut,
            NetworkFee::Paused(600),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains(ENTRIES_PAUSED));
        assert!(html.contains(
            r#"id="submitEntry" class="button is-primary is-medium is-fullwidth" disabled"#
        ));
        assert!(html.contains("Entries paused"));
        assert!(!html.contains("and enter"));
    }

    /// In settle-only mode the form shows the plain banner at the top, no other notice, and
    /// cannot be submitted.
    #[test]
    fn entry_form_shows_the_banner_while_entries_are_paused_for_settlement() {
        let html = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Pending(Pending::Loading),
            Some(&terms(true)),
            &PayoutDestination::LoggedOut,
            NetworkFee::SettleOnly,
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains(r#"id="entriesPausedBanner""#));
        assert!(html.contains("Entries are paused."));
        assert!(!html.contains(r#"id="entriesPaused" "#));
        assert!(!html.contains(ENTRIES_PAUSED));
        assert!(html.contains(
            r#"id="submitEntry" class="button is-primary is-medium is-fullwidth" disabled"#
        ));
        assert!(!html.contains("and enter"));
    }

    /// While the Arkade server is failing batch steps the form says so in one sentence, in place
    /// of the fee pause, and cannot be submitted.
    #[test]
    fn entry_form_says_when_entries_wait_for_arkade() {
        let html = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &Forecasts::Pending(Pending::Loading),
            Some(&terms(true)),
            &PayoutDestination::LoggedOut,
            NetworkFee::ArkadeUnavailable(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains(
            "Entries are paused while the Arkade network recovers; try again in a little while."
        ));
        assert!(!html.contains(ENTRIES_PAUSED));
        assert!(html.contains(
            r#"id="submitEntry" class="button is-primary is-medium is-fullwidth" disabled"#
        ));
        assert!(html.contains("Entries paused"));
        assert!(!html.contains("and enter"));
    }

    #[test]
    fn picks_show_airport_names_and_the_oracle_forecast() {
        let html = form(PayoutDestination::LoggedOut);
        assert!(html.contains("Portland International, ME"));
        assert!(!html.contains("Station KPWM"));
        assert!(html.contains(r#"<span class="station-code">KPWM</span><span class="tip tip-end""#));
        assert!(html.contains("69°F") && html.contains("41°F") && html.contains("7 knots"));
        assert!(!html.contains("12.5") && !html.contains("75°F") && !html.contains("58°F"));
        assert!(html.contains(r#"name="KPWM_temp_high" value="over""#));
    }

    /// The map's caption for a city reads its low, then its high.
    #[test]
    fn the_map_reads_each_city_s_low_then_high() {
        let pins = [crate::shared_map::StationPin {
            station_id: "KPWM".into(),
            label: "PWM".into(),
            name: "Portland".into(),
            state: "ME".into(),
            svg_x: 0.0,
            svg_y: 0.0,
        }];
        let marks = map_marks(&[station()], &pins);
        assert_eq!(
            marks[0].values,
            [(Metric::TempLow, 41.0), (Metric::TempHigh, 69.0)]
        );
    }

    /// The Satellite button beside the city opens its region's loop, which the page names but
    /// does not download until then. A station outside NOAA's regions has no button.
    #[test]
    fn a_city_s_satellite_loop_downloads_only_when_opened() {
        use crate::css_check::{rule, value};
        let html = form(PayoutDestination::LoggedOut);
        let city = html
            .find(r#"<span class="station-city">Portland, ME</span>"#)
            .unwrap();
        let button = html.find(r#"aria-controls="loop-KPWM""#).unwrap();
        assert!(city < button && button < html.find(r#"class="station-rows""#).unwrap());
        assert!(html.contains(r#"<figure class="station-loop" id="loop-KPWM" hidden>"#));
        assert!(
            html.contains(r#"data-src="/satellite/ne/geocolor""#)
                && html.contains(r#"preload="none""#)
        );
        assert!(!html.contains(r#" src="/satellite"#));
        assert_eq!(value(rule(CSS, ".station-loop[hidden]"), "display"), "none");

        let mut station = station();
        station.satellite_loop = None;
        let none = forecast_choices(
            "c1",
            &Forecasts::Ready {
                stations: vec![station],
                pins: vec![],
                heat: vec![],
            },
            PickKind::Sides,
            0,
        )
        .into_string();
        assert!(!none.contains("loop-KPWM"));
    }

    /// The Forecast button beside the city opens its hourly forecast, which loads only then. A
    /// station off the map has no button.
    #[test]
    fn a_city_s_hourly_forecast_loads_only_when_opened() {
        let choices = |pins| {
            let stations = vec![station()];
            forecast_choices(
                "c1",
                &Forecasts::Ready {
                    stations,
                    pins,
                    heat: vec![],
                },
                PickKind::Sides,
                0,
            )
            .into_string()
        };
        let html = choices(vec![StationPin {
            station_id: "KPWM".into(),
            label: "PWM".into(),
            name: "Portland, ME".into(),
            state: "ME".into(),
            svg_x: 0.0,
            svg_y: 0.0,
        }]);
        let button = html.find(r#"aria-controls="forecast-KPWM""#).unwrap();
        assert!(html[button..].find("Forecast</button>").unwrap() < 400);
        assert!(html.contains(
            r#"<figure class="station-loop station-forecast" id="forecast-KPWM" hidden>"#
        ));
        assert!(html.contains(
            r#"hx-get="/competitions/c1/stations/KPWM/hourly" hx-trigger="fw:open once""#
        ));
        assert!(!choices(vec![]).contains("station-forecast"));
    }

    /// Every city has History, which also loads only when opened. Satellite and Forecast join it
    /// where there is something to show.
    #[test]
    fn a_city_s_strip_has_the_buttons_it_has_something_for() {
        use crate::css_check::{rule, value};
        let strip = |satellite: bool, pins: Vec<StationPin>| {
            let mut station = station();
            if !satellite {
                station.satellite_loop = None;
            }
            let stations = vec![station];
            let html = forecast_choices(
                "c1",
                &Forecasts::Ready {
                    stations,
                    pins,
                    heat: vec![],
                },
                PickKind::Sides,
                0,
            )
            .into_string();
            assert!(html.contains(
                r#"hx-get="/competitions/c1/stations/KPWM/history" hx-trigger="fw:open once""#
            ));
            html.matches(r#"class="station-loop-toggle""#).count()
        };
        let pin = StationPin {
            station_id: "KPWM".into(),
            label: "PWM".into(),
            name: "Portland, ME".into(),
            state: "ME".into(),
            svg_x: 0.0,
            svg_y: 0.0,
        };
        assert_eq!(strip(true, vec![pin.clone()]), 3);
        assert_eq!(strip(true, vec![]), 2);
        assert_eq!(strip(false, vec![pin]), 2);
        assert_eq!(strip(false, vec![]), 1);
        assert_eq!(
            value(rule(CSS, ".station-strip"), "grid-auto-flow"),
            "column"
        );
        assert_eq!(
            value(rule(CSS, ".station-loop-toggle"), "min-height"),
            "46px"
        );
    }

    #[test]
    fn entering_is_the_consent_with_one_line_about_refunds() {
        let html = form(PayoutDestination::Address("freya@lnurl.example".into()));
        assert!(!html.contains(r#"type="checkbox""#));
        assert!(!html.contains("I authorize"));
        assert!(
            html.contains("Winnings and refunds go to <strong>freya@lnurl.example</strong></p>")
        );
        assert_eq!(html.matches("refund").count(), 1, "one line about refunds");
    }

    /// A queue's form shows how many entered and the pool size, and carries what the wallet
    /// checks the entry's terms against. Entering is still the only consent.
    #[test]
    fn a_queue_form_shows_entries_and_pools_and_carries_them_for_the_wallet() {
        use crate::pages::competitions::tests::queued;
        let html = entry_form(
            &queued("q", 40),
            &Forecasts::Ready {
                stations: vec![station()],
                pins: vec![],
                heat: vec![],
            },
            Some(&terms(true)),
            &PayoutDestination::Address("freya@lnurl.example".into()),
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains("40 entered"));
        // How pools work is a tooltip, not a line on the form.
        assert!(
            html.contains(r#"data-tip="Players are split into pools of up to 25 at the start.""#)
        );
        // Forty entries make two pools of twenty: each winner takes 100,000 sats.
        assert!(html.contains("<dd>100,000 sats<"), "{html}");
        assert!(html.contains("pool&#39;s winner") || html.contains("pool's winner"));
        assert!(!html.contains(" of 3"));
        assert!(html.contains(r#"data-kind="queued""#));
        assert!(html.contains(r#"data-pool-min-players="2""#));
        assert!(html.contains(r#"data-pool-max-players="25""#));
        assert!(html.contains(r#"data-entry-fee="5000""#));
        assert!(html.contains("How your entry is held and paid"));
        assert!(!html.contains(r#"type="checkbox""#));
        assert_eq!(html.matches("refund").count(), 1, "one line about refunds");

        let single = form(PayoutDestination::LoggedOut);
        assert!(!single.contains("data-kind") && !single.contains("data-pool-"));
    }

    #[test]
    fn a_logged_out_visitor_is_asked_to_log_in_and_nothing_more() {
        let line =
            payout_line("c1", Some(&terms(false)), &PayoutDestination::LoggedOut).into_string();
        assert!(line.contains("Log in to complete your entry."));
        assert!(!line.contains("returns to your wallet"));
    }

    #[test]
    fn payment_terms_live_on_the_linked_help_page() {
        let html = form(PayoutDestination::NoAddress);
        assert!(!html.contains("entry-advanced"));
        assert!(!html.contains("2880 blocks"));
        assert!(html.contains("/help?open=advanced&amp;competition=c1#advanced"));
        let help = crate::pages::help::help_page_with_terms(
            true,
            Some((&view("c1", Phase::Upcoming, 60), Some(&terms(true)))),
        )
        .into_string();
        assert!(help.contains("2880 blocks"));
        assert!(help.contains("about 20 days"));
        assert!(help.contains("capped at 100 sat/vB"));
        assert!(help.contains("Winner shares by rank: 100%"));
        assert!(html.contains(">add one</a>"));
    }

    /// With a Par band the buttons are the ranges, low to high, and still say which pick each is.
    /// Each bound is written once, under the seam it marks, and the forecast's tick sits where
    /// the leaderboard's strip puts it.
    #[test]
    fn lines_competitions_mark_the_bounds_on_the_pick_line() {
        let mut competition = view("c1", Phase::Upcoming, 60);
        competition.scoring_rules = ScoringRules::Lines;
        let mut station = station();
        station.forecasts = vec![
            (
                Metric::TempHigh,
                Some(69.0),
                Some(Rule::Line {
                    lower: -1.6,
                    upper: 1.2,
                }),
            ),
            (Metric::WindSpeed, Some(7.0), None),
        ];
        let html = entry_form(
            &competition,
            &Forecasts::Ready {
                stations: vec![station],
                pins: vec![],
                heat: vec![],
            },
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        let under = html
            .find(r#"aria-label="Under 67.4°F""#)
            .expect("under button");
        let par = html
            .find(r#"aria-label="67.4–70.2°F""#)
            .expect("par button");
        let over = html
            .find(r#"aria-label="Over 70.2°F""#)
            .expect("over button");
        assert!(under < par && par < over);
        assert!(html.contains(r#"<span class="pick-choice">In range</span>"#));
        assert!(html.contains(r#"<div class="pick-line" data-metric="temp_high">"#));
        // Each bound once, on the thermometer's scale, and the forecast marked beside the tube.
        assert!(html.contains(r#"<text class="glass-bound" x="16" y="47">70.2</text>"#));
        assert!(html.contains(r#"<text class="glass-bound" x="16" y="91">67.4</text>"#));
        assert_eq!(html.matches(">67.4<").count(), 1, "each bound once");
        assert!(
            html.contains(r#"class="glass-mark" d="M40 62.9l6 -4v8z""#),
            "{html}"
        );
        assert!(!html.contains("pick-par") && !html.contains("lately"));
        // No forecast threshold is invented while the scoring range is unknown.
        assert!(html.contains(r#"value="over" disabled aria-label="Over —""#));
        assert_eq!(
            html.matches("glass-mark").count(),
            1,
            "no marks without a range"
        );

        // Under fixed rules the middle pick is the forecast itself, written beside it.
        let fixed = form(PayoutDestination::LoggedOut);
        assert!(fixed.contains(r#"<span class="pick-choice">Exactly</span>"#));
        assert!(fixed.contains(r#"<text class="glass-bound" x="16" y="69">69</text>"#));
        assert!(fixed.contains(r#"class="glass-mark" d="M40 66.0l6 -4v8z""#));
    }

    #[test]
    fn the_thermometer_lines_up_its_bounds_and_fills_up_through_the_pick() {
        let glass = thermometer(Some((77.0, 73.4, 76.0)), false).into_string();
        assert!(glass.contains(r#"y="47">76.0</text>"#), "{glass}");
        assert!(glass.contains(r#"y="91">73.4</text>"#));
        // Over fills the whole tube; Under only its bottom part.
        assert!(glass
            .contains(r#"class="glass-fill glass-fill-over" x="27" y="0" width="8" height="150""#));
        assert!(glass.contains(
            r#"class="glass-fill glass-fill-under" x="27" y="88" width="8" height="62""#
        ));

        let unpickable = thermometer(None, false).into_string();
        assert!(!unpickable.contains("glass-fill"));
    }

    #[test]
    fn a_day_competition_offers_highs_and_wind_only() {
        let mut competition = view("c1", Phase::Upcoming, 60);
        competition.window_shape = Some(WindowShape::Day);
        let mut station = station();
        station.forecasts = vec![
            (Metric::TempHigh, Some(69.0), Some(Rule::Fixed)),
            (Metric::WindSpeed, Some(7.0), Some(Rule::Fixed)),
        ];
        let html = entry_form(
            &competition,
            &Forecasts::Ready {
                stations: vec![station],
                pins: vec![],
                heat: vec![],
            },
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains("KPWM_temp_high") && html.contains("KPWM_wind_speed"));
        assert!(!html.contains("KPWM_temp_low"));
    }

    #[test]
    fn a_missing_forecast_disables_its_picks() {
        let mut station = station();
        station.forecasts = vec![
            (Metric::TempHigh, Some(70.0), Some(Rule::Fixed)),
            (Metric::WindSpeed, None, Some(Rule::Fixed)),
        ];
        let forecasts = Forecasts::Ready {
            stations: vec![station],
            pins: vec![],
            heat: vec![],
        };
        let html = entry_form(
            &view("c1", Phase::Upcoming, 60),
            &forecasts,
            None,
            &PayoutDestination::LoggedOut,
            NetworkFee::Estimate(50),
            None,
            PaidNotice::default(),
        )
        .into_string();
        assert!(html.contains("no forecast yet"));
        assert!(html.contains("disabled"));
    }

    #[test]
    fn forecasts_on_their_way_load_on_their_own_without_touching_the_form() {
        let loading = forecast_choices(
            "c1",
            &Forecasts::Pending(Pending::Loading),
            PickKind::Sides,
            0,
        )
        .into_string();
        assert!(loading.contains("Still loading forecasts"));
        assert!(loading.contains(r#"id="entryForecasts""#));
        assert!(loading.contains("/competitions/c1/entry-forecasts?again=1"));
        assert!(!loading.contains("type=\"radio\""));
        assert!(!loading.contains("entryPayoutDestination"));
        let failed = forecast_choices(
            "c1",
            &Forecasts::Pending(Pending::Unavailable),
            PickKind::Sides,
            0,
        )
        .into_string();
        assert!(failed.contains("unavailable right now"));
        assert!(failed.contains(">Retry</button>"));
        assert!(!failed.contains("hx-trigger"));
    }

    const CSS: &str = include_str!("entry_form.css");

    /// Map pins are white, stand apart from the hover colour, and show on the map's land and its
    /// lit states (3:1, WCAG's bar for graphics).
    #[test]
    fn the_map_pins_show_on_the_land() {
        use crate::css_check::{contrast, rgba, rule, value};
        let hover = value(rule(CSS, ".station-pins a:focus .station-pin"), "fill");
        let fill = value(rule(CSS, ".station-pin"), "fill");
        let apart = contrast(rgba(fill).0, rgba(hover).0);
        assert!(apart >= 3.0, "{fill} is like {hover}");
        for land in ["--station-map-land", "--station-map-lit"] {
            let land = value(rule(CSS, ".station-map"), land);
            let ratio = contrast(rgba(fill).0, rgba(land).0);
            assert!(ratio >= 3.0, "{fill} on {land} is {ratio:.2}:1");
        }
    }

    /// On a phone the facts wrap, so a "?" can sit anywhere on the line; its bubble hangs from
    /// the list's left edge and is no wider than the list, so it stays on the screen.
    #[test]
    fn a_fact_s_bubble_hangs_from_the_list_on_a_phone() {
        use crate::css_check::{rule, value};
        assert_eq!(value(rule(CSS, ".entry-facts"), "position"), "relative");
        assert_eq!(value(rule(CSS, ".entry-facts .tip"), "position"), "static");
        let bubble = rule(CSS, ".entry-facts .tip::after");
        assert_eq!(value(bubble, "left"), "0");
        assert_eq!(value(bubble, "max-width"), "100%");
        assert_eq!(value(bubble, "transform"), "none");
        // The "?" is no longer what the tap area hangs from, so it is 44 px itself.
        assert!(CSS.contains("  .entry-facts .tip {\n    width: 44px;\n    height: 44px;"));
    }

    /// A fact's 44 px "?" takes its own room above, below and after it: hanging into the next
    /// fact, that fact covered 13 px of it. It is square, since a tap follows rounded corners
    /// and the term took them.
    #[test]
    fn the_facts_taps_are_44_px_and_not_covered() {
        use crate::css_check::{rule, value};
        let touch = &CSS[CSS
            .find("@media screen and (max-width: 768px) and (pointer: coarse)")
            .unwrap()..];
        let tip = rule(touch, ".entry-facts .tip");
        assert_eq!(value(tip, "margin"), "0");
        assert_eq!(
            value(tip, "margin-left"),
            "calc(0.3rem + (1.05rem - 44px) / 2)"
        );
        assert_eq!(value(tip, "border-radius"), "0");
    }

    /// A pin and its label are one link, whose tap on a touch screen is a square around the
    /// pin of at least 46 px: 1 map unit scaled up as far as 46 px over the narrowest map each
    /// width draws (398 px at most, 58 px under the screen's width). Elsewhere it takes no taps.
    #[test]
    fn a_pin_takes_a_46_px_tap_on_a_touch_screen() {
        use crate::css_check::{rule, value};
        use crate::shared_map::{station_map, MapMark, StationPin};
        let pin = StationPin {
            station_id: "KORD".into(),
            label: "ORD".into(),
            name: "Chicago/O'Hare International, IL".into(),
            state: "IL".into(),
            svg_x: 382.5,
            svg_y: 110.0,
        };
        let map = station_map(
            &[MapMark {
                pin: &pin,
                values: vec![],
            }],
            &[],
            "Forecast",
            true,
        )
        .into_string();
        let link = &map[map.find("<a ").unwrap()..map.find("</a>").unwrap()];
        assert!(link.contains(
            r#"<rect class="station-pin-hit" x="382.0" y="109.5" width="1" height="1"></rect>"#
        ));
        assert!(link.contains(r#"class="station-pin-label""#));
        let idle = rule(CSS, ".station-pin-hit");
        assert_eq!(value(idle, "pointer-events"), "none");
        // Scaled up, a 1 unit outline would add half the square again on each side.
        assert_eq!(value(idle, "stroke-width"), "0");
        assert_eq!(value(idle, "transform-box"), "fill-box");
        assert_eq!(value(idle, "transform-origin"), "center");
        let coarse = &CSS[CSS.find("@media (pointer: coarse)").unwrap()..];
        assert_eq!(
            value(rule(coarse, ".station-pin-hit"), "pointer-events"),
            "all"
        );
        // (media query, narrowest screen it covers, scale)
        for (media, screen, scale) in [
            ("@media (pointer: coarse)", 456.0, 70.0),
            (
                "@media screen and (max-width: 455px) and (pointer: coarse)",
                360.0,
                92.0,
            ),
            (
                "@media screen and (max-width: 359px) and (pointer: coarse)",
                320.0,
                106.0,
            ),
        ] {
            let block = &CSS[CSS.find(media).unwrap()..];
            assert_eq!(
                value(rule(block, ".station-pin-hit"), "transform"),
                format!("scale({scale})")
            );
            let map_width = f64::min(screen - 58.0, 398.0);
            let tap = scale * map_width / 599.96;
            assert!(tap >= 46.0, "{media}: {tap:.1} px");
        }
    }

    /// On mobile-sized screens the ticket payment modal hides the QR code and reveals a dedicated
    /// Copy invoice button alongside the wallet links; wider screens keep the clickable QR code
    /// and hide the duplicate button.
    #[test]
    fn payment_qr_hides_on_mobile_screens_in_favour_of_copy_button() {
        use crate::css_check::{rule, value};
        assert_eq!(
            value(
                rule(CSS, "#ticketPaymentModal .payment-copy-button"),
                "display"
            ),
            "none"
        );
        let payment_mobile = &CSS[CSS
            .find("#ticketPaymentModal .payment-copy-button")
            .unwrap()..];
        let mobile = &payment_mobile[payment_mobile
            .find("@media screen and (max-width: 768px)")
            .unwrap()..];
        assert_eq!(
            value(rule(mobile, "#ticketPaymentModal #qrContainer"), "display"),
            "none"
        );
        assert_eq!(
            value(
                rule(mobile, "#ticketPaymentModal .payment-copy-button"),
                "display"
            ),
            "inline-flex"
        );
    }
}
