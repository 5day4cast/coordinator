//! The home page: what the game is, the competition to enter now, and every
//! competition grouped by where it stands.

use std::collections::{HashMap, HashSet};

use maud::{html, Markup};
use time::OffsetDateTime;

use crate::domain::{
    get_percentage_weights,
    leaderboard::{Metric, Phase},
    winner_payout_sats, Competition, RefundProgress, WindowShape,
};
use crate::infra::oracle::ScoringRules;
use crate::templates::{
    components::music_toggle,
    format::{self, sats, TimeStyle},
    fragments::entry_form::{map_marks, seats, StationForecast},
    shared_map::{station_map, StationPin},
};

mod queue;
pub use queue::{PoolLink, PoolOf, Queue, QueueView};

/// Finished competitions shown per page.
pub const PAGE_SIZE: usize = 10;

/// View data for a competition
#[derive(Debug, Clone)]
pub struct CompetitionView {
    pub id: String,
    pub phase: Phase,
    pub start: OffsetDateTime,
    pub end: OffsetDateTime,
    /// When the oracle is due to sign the result.
    pub signing: OffsetDateTime,
    /// When the contract expires without a signed result and shares the pot back; `None` for
    /// a competition read without its oracle event, as the lists read them.
    pub expiry: Option<OffsetDateTime>,
    pub entry_fee: u64,
    /// What the entrant pays before the network fee: the entry fee plus the coordinator fee.
    pub ticket_price: u64,
    /// The network fee a ticket issued now would add, for a competition taking entries; `None`
    /// until the page adds it, or while there is no estimate.
    pub network_fee: Option<u64>,
    /// The coordinator fee as a percentage of the entry fee: `5%`, `2.5%`.
    pub service_fee_percent: String,
    pub total_pool: u64,
    pub total_entries: u64,
    pub total_allowed_entries: u64,
    pub paid_places: u64,
    pub can_enter: bool,
    pub number_of_values_per_entry: usize,
    /// How many entries one player may make.
    pub max_entries_per_player: u32,
    /// Shown in place of its cities; none for competitions from before names.
    pub name: Option<String>,
    pub locations: Vec<String>,
    /// How the oracle scores the picks.
    pub scoring_rules: ScoringRules,
    /// The metrics each station offers picks on, from the window's shape.
    pub metrics: Vec<Metric>,
    /// Full day, day or night; `None` for windows from before the oracle attested only these.
    pub window_shape: Option<WindowShape>,
    /// Its Arkade escrows and how many have been refunded; none until the page adds them.
    pub refunds: RefundProgress,
    /// The oracle attested the contract's all-entry, no-score outcome.
    /// This identifies the allocation; it does not confirm that payments were sent.
    pub pot_refunded: bool,
    /// Pot-return allocation in contract player order, from the attested or expiry outcome.
    /// Older contracts can have unequal shares. None means the amounts cannot be verified.
    pub refund_shares: Option<Vec<u64>>,
    /// A queue split into pools at the start, one of its pools, or a single competition.
    pub queue: Queue,
    /// Reached by its link only: the public lists leave it out.
    pub unlisted: bool,
    /// The contract's funding output, once broadcast, and its explorer link; none until
    /// [`Self::add_funding`], which the lists leave out.
    pub funding: Option<FundingView>,
}

/// A contract's funding output as its page shows it: on-chain, so public.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FundingView {
    /// `txid:vout`.
    pub outpoint: String,
    pub url: Option<String>,
}

/// Where the entry fees of a competition that didn't run stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refunds {
    /// No entry fee was paid, so nothing is owed.
    Nothing,
    /// Escrowed fees can't be returned before their escrows' refund locktime.
    Locked(OffsetDateTime),
    Pending,
    Done,
    /// Refunds are over, but some fees weren't returned: an operator wrote off their escrows'
    /// refunds, or their Lightning payments were settled.
    Partly,
}

impl CompetitionView {
    /// The view of `competition`. One read without its contract, as the lists read them,
    /// says nothing about a returned pot until [`Self::add_contract`] is given the whole
    /// competition.
    pub fn new(competition: &Competition, now: OffsetDateTime) -> Self {
        let event = &competition.event_submission;
        let phase = Phase::of(competition, now);
        let queue = Queue::of(competition);
        let can_enter = phase == Phase::Upcoming
            && match &queue {
                Queue::Single => competition.total_entries < event.total_allowed_entries as u64,
                Queue::Queued(queue) => {
                    queue.pools.is_empty()
                        && queue
                            .max_entries
                            .is_none_or(|max| queue.taken(competition.total_entries) < max)
                }
                // A pool's players come from its competition's queue.
                Queue::Pool(_) => false,
            };
        let mut view = Self {
            id: competition.id.to_string(),
            phase,
            start: event.start_observation_date,
            end: event.end_observation_date,
            signing: event.signing_date,
            expiry: competition
                .event_announcement
                .as_ref()
                .and_then(|announcement| announcement.expiry)
                // Below this, a locktime is a block height, not a time.
                .filter(|expiry| *expiry >= 500_000_000)
                .and_then(|expiry| OffsetDateTime::from_unix_timestamp(i64::from(expiry)).ok()),
            entry_fee: event.entry_fee as u64,
            ticket_price: competition.calculate_invoice_amount(),
            network_fee: None,
            service_fee_percent: event.coordinator_fee.to_string(),
            total_pool: event.total_competition_pool as u64,
            total_entries: competition.total_entries,
            total_allowed_entries: event.total_allowed_entries as u64,
            paid_places: event.number_of_places_win as u64,
            can_enter,
            number_of_values_per_entry: event.number_of_values_per_entry,
            max_entries_per_player: event.max_entries_per_player,
            name: competition.name.clone(),
            locations: event.locations.clone(),
            scoring_rules: event.scoring_rules(),
            metrics: event.metrics(),
            window_shape: event
                .scoring_fields
                .as_ref()
                .and_then(|_| event.window_shape()),
            refunds: RefundProgress::default(),
            pot_refunded: false,
            refund_shares: None,
            queue,
            unlisted: !competition.is_listed(),
            funding: None,
        };
        view.add_contract(competition);
        view
    }

    /// The output that funded the contract, once its funding was broadcast, linked to
    /// `explorer` when there is one.
    pub fn add_funding(&mut self, competition: &Competition, explorer: &str) {
        self.funding = competition
            .funding_outpoint
            .filter(|_| competition.funding_broadcasted_at.is_some())
            .map(|outpoint| FundingView {
                outpoint: outpoint.to_string(),
                url: format::tx_url(explorer, &outpoint.txid.to_string()),
            });
    }

    /// Whether the pot went back to every entry, and in what shares, from the competition's
    /// contract and outcome.
    pub fn add_contract(&mut self, competition: &Competition) {
        self.pot_refunded = self.phase == Phase::Scored && competition.refunds_every_entry();
        self.refund_shares = (self.pot_refunded || self.phase == Phase::Expired)
            .then(|| refund_shares(competition, self.phase))
            .flatten();
    }

    /// `3 of 25`, or `40 entered` for a queue, which has no seat count. A queue that plays as
    /// one pool has seats: `3 of 20 seats filled · 17 left` until it starts, `3 of 20` after.
    /// Seats filled count what the entry cap counts, paid tickets and unexpired invoice holds,
    /// so a queue whose last seats are held shows `0 left` until a hold lapses. Otherwise it
    /// counts the entries the page lists; a fee paid for an entry that never arrived is in the
    /// refund note.
    pub fn entries(&self) -> String {
        match &self.queue {
            Queue::Queued(queue) => match queue.seats() {
                Some(seats) if self.phase == Phase::Upcoming && queue.pools.is_empty() => {
                    let filled = queue.taken(self.total_entries).min(seats);
                    format!("{filled} of {seats} seats filled · {} left", seats - filled)
                }
                Some(seats) => format!("{} of {seats}", self.entry_count(queue)),
                None => format!("{} entered", self.entry_count(queue)),
            },
            _ => format!("{} of {}", self.total_entries, self.total_allowed_entries),
        }
    }

    /// Seats filled and seats in all, for the bar under [`Self::entries`]; `None` for a queue
    /// with no seat count.
    pub fn seat_fill(&self) -> Option<(u64, u64)> {
        match &self.queue {
            Queue::Queued(queue) => queue.seats().map(|seats| {
                let filled = if self.phase == Phase::Upcoming && queue.pools.is_empty() {
                    queue.taken(self.total_entries)
                } else {
                    self.entry_count(queue)
                };
                (filled.min(seats), seats)
            }),
            _ => Some((
                self.total_entries.min(self.total_allowed_entries),
                self.total_allowed_entries,
            )),
        }
    }

    /// Whether anyone took part. For one that didn't run, every paid entry fee counts, as its
    /// refunds count them, even one whose entry never arrived.
    pub fn entered(&self) -> u64 {
        match self.phase {
            Phase::Unfilled | Phase::Cancelled | Phase::Failed => {
                self.total_entries.max(self.refunds.paid())
            }
            _ => self.total_entries,
        }
    }

    /// A queue that plays as one pool and whose seats are all paid for or held.
    pub fn is_full(&self) -> bool {
        self.queue.queued().is_some_and(|queue| {
            queue
                .seats()
                .is_some_and(|seats| queue.taken(self.total_entries) >= seats)
        })
    }

    /// Before its start, nobody can enter because every seat is taken: a single competition's,
    /// a one-pool queue's (paid for or held for an unpaid invoice) or a pool's, whose players
    /// come from its queue. Its badge says "Full". A queue without a seat count is never full:
    /// once it takes no more entries, its entries have closed.
    pub fn full_before_start(&self) -> bool {
        self.phase == Phase::Upcoming
            && !self.can_enter
            && (self.queue.queued().is_none() || self.is_full())
    }

    /// A queue's paid entries, those already moved to its pools included.
    fn entry_count(&self, queue: &QueueView) -> u64 {
        queue.entries.unwrap_or(self.total_entries)
    }

    /// Whether the result is late: the window has closed, and the oracle's signing time has
    /// passed without a result.
    pub fn result_is_late(&self, now: OffsetDateTime) -> bool {
        self.phase == Phase::AwaitingResult && now >= self.signing
    }

    /// The smallest and the largest pot among a queue's pools, and how many pools there are.
    fn pool_pots(&self, queue: &QueueView) -> (u64, u64, u64) {
        let (smallest, largest, pools) = pool_sizes(queue, self.entry_count(queue));
        (self.pot_of(smallest), self.pot_of(largest), pools)
    }

    /// What a pool of `players` puts in its pot.
    fn pot_of(&self, players: u64) -> u64 {
        self.entry_fee.saturating_mul(players)
    }

    /// The places a pool of `players` pays: a queue's pools below ten players pay one.
    fn places_for(&self, players: u64) -> u64 {
        match &self.queue {
            Queue::Queued(_) => u64::from(coordinator_escrow::queued::pool_places(
                self.paid_places as u32,
                players as usize,
            )),
            _ => self.paid_places,
        }
    }

    /// What first place takes from a queue's pool of `players`.
    fn first_prize(&self, players: u64) -> u64 {
        let share = get_percentage_weights(self.places_for(players) as usize)[0];
        self.pot_of(players) * share / 100
    }

    /// The pot. A queue's is what its entries put in each pool, which its winner takes: a
    /// range when its pools are not all the same size.
    pub fn pot(&self) -> String {
        match &self.queue {
            Queue::Queued(queue) => {
                let (smallest, largest, pools) = self.pool_pots(queue);
                let pot = sats_range(smallest, largest);
                if pools > 1 {
                    format!("{pot} per pool")
                } else {
                    pot
                }
            }
            _ => sats(self.total_pool),
        }
    }

    /// [`Self::pot`] as a number, to sort by: a queue's smallest pool's.
    pub fn pot_sats(&self) -> u64 {
        match &self.queue {
            Queue::Queued(queue) => self.pool_pots(queue).0,
            _ => self.total_pool,
        }
    }

    /// What entering costs now, all in: the ticket price and, when known, the network fee. Players
    /// see it as the "Entry fee"; `entry_fee` itself is only the pot's share of it.
    pub fn price(&self) -> u64 {
        self.ticket_price + self.network_fee.unwrap_or(0)
    }

    /// What first place wins: the top prize, or for a queue the pot a pool pays its winner with
    /// the entries so far, and never less than a smallest pool's. `None` when nothing is won
    /// by rank (the competition didn't run, or returned its pot).
    pub fn top_prize(&self) -> Option<u64> {
        self.prize_range().map(|(smallest, _)| smallest)
    }

    /// [`Self::top_prize`], with the largest pool's pot too for a queue whose pools differ.
    fn prize_range(&self) -> Option<(u64, u64)> {
        if !self.has_ranked_prizes() {
            return None;
        }
        match &self.queue {
            Queue::Queued(queue) => {
                let (smallest, largest, _) = pool_sizes(queue, self.entry_count(queue));
                let least = queue.min_players.unwrap_or(2);
                // A pool of ten that pays two places gives first place less than one of nine.
                let (a, b) = (
                    self.first_prize(smallest.max(least)),
                    self.first_prize(largest.max(least)),
                );
                Some((a.min(b), a.max(b)))
            }
            _ => self.prizes().first().map(|(_, amount)| (*amount, *amount)),
        }
    }

    /// How the paid places share the pot, `1st 70% · 2nd 30%`, when more than one is paid.
    pub fn prize_split(&self) -> Option<String> {
        let largest = match &self.queue {
            Queue::Queued(queue) => queue.max_players,
            _ => self.total_allowed_entries,
        };
        let places = self.places_for(largest);
        (places > 1 && self.has_ranked_prizes()).then(|| {
            get_percentage_weights(places as usize)
                .into_iter()
                .enumerate()
                .map(|(place, percent)| format!("{} {percent}%", format::ordinal(place + 1)))
                .collect::<Vec<_>>()
                .join(" · ")
        })
    }

    /// For a queue whose larger pools pay more than one place, what its smaller ones pay; for
    /// one pool paying one place, that its winner takes the pot.
    pub fn prize_rule(&self) -> Option<String> {
        let queue = self.queue.queued()?;
        if !queue.pools.is_empty() {
            return None;
        }
        match self.prize_split() {
            Some(_) => Some(format!(
                "Under {} players: winner takes all",
                coordinator_escrow::queued::MULTI_PLACE_MIN_PLAYERS
            )),
            None if queue.seats().is_some() && self.has_ranked_prizes() => {
                Some("Winner takes all".to_owned())
            }
            None => None,
        }
    }

    /// What first place wins, as the pages show it: a range for a queue whose pools differ.
    pub fn win(&self) -> String {
        self.prize_range().map_or_else(
            || "—".to_owned(),
            |(smallest, largest)| sats_range(smallest, largest),
        )
    }

    /// Each paid place's share in percent and in sats, first place first.
    pub fn prizes(&self) -> Vec<(u64, u64)> {
        get_percentage_weights(self.paid_places as usize)
            .into_iter()
            .map(|percent| (percent, self.total_pool * percent / 100))
            .collect()
    }

    /// Ranked prizes apply to active competitions and scored winner outcomes.
    pub fn has_ranked_prizes(&self) -> bool {
        !self.pot_refunded
            && !matches!(
                self.phase,
                Phase::Unfilled | Phase::Cancelled | Phase::Failed | Phase::Expired
            )
    }

    /// A competition whose window started before it filled: cancelled, or
    /// about to be, with every entry fee returned. For a queue: too few entries for a pool.
    pub fn did_not_fill(&self) -> bool {
        match &self.queue {
            Queue::Queued(queue) if !queue.pools.is_empty() => false,
            Queue::Queued(queue) => {
                self.phase == Phase::Unfilled
                    || (self.phase == Phase::Cancelled
                        && queue
                            .min_players
                            .is_none_or(|min| self.entry_count(queue) < min))
            }
            _ => {
                self.phase == Phase::Unfilled
                    || (self.phase == Phase::Cancelled
                        && self.total_entries < self.total_allowed_entries)
            }
        }
    }

    /// Whether entry fees are owed back: it didn't fill, or it was cancelled for any reason,
    /// such as a failed kickoff check, or it failed, with fees paid.
    pub fn owes_refunds(&self) -> bool {
        self.did_not_fill()
            || (matches!(self.phase, Phase::Cancelled | Phase::Failed) && self.refunds.paid() > 0)
    }

    /// Where the entry fees of a competition that didn't fill stand at `now`. Escrowed fees
    /// are returned once their escrows' refund locktime passes, shortly after the start;
    /// held Lightning payments are released when the competition is cancelled.
    pub fn refunds(&self, now: OffsetDateTime) -> Refunds {
        let RefundProgress {
            escrowed,
            refunded,
            written_off,
            held,
            released,
            settled,
            opens_at,
        } = self.refunds;
        // A written-off escrow is no longer owed: refunds are over once the rest are.
        if escrowed > 0 || written_off > 0 {
            match opens_at {
                _ if refunded >= escrowed && written_off > 0 => Refunds::Partly,
                _ if refunded >= escrowed => Refunds::Done,
                Some(at) if at > now && refunded == 0 => Refunds::Locked(at),
                _ => Refunds::Pending,
            }
        } else if self.paid_nothing() {
            Refunds::Nothing
        } else if held > 0 && released >= held {
            Refunds::Done
        } else if held > 0 && released + settled >= held {
            // A settled payment can't be released: the rest were, and that is all.
            Refunds::Partly
        } else if held > 0 || self.phase == Phase::Unfilled {
            Refunds::Pending
        } else {
            Refunds::Done
        }
    }

    /// Nobody paid an entry fee: no escrow was funded and there are no entries.
    fn paid_nothing(&self) -> bool {
        self.refunds.paid() == 0 && self.total_entries == 0
    }

    /// Its cities in its stations' order, from `names` by station, leaving out any the oracle
    /// hasn't named.
    pub fn cities<'a>(&self, names: &'a HashMap<String, String>) -> Vec<&'a str> {
        self.locations
            .iter()
            .filter_map(|station| names.get(station).map(String::as_str))
            .collect()
    }

    pub fn duration_label(&self) -> String {
        let length = self.end - self.start;
        let weeks = length.whole_weeks();
        if self.scoring_rules.is_streak() && weeks > 0 && length == time::Duration::weeks(weeks) {
            return format!("{weeks} {}", if weeks == 1 { "week" } else { "weeks" });
        }
        format::competition_duration(self.start, self.end)
    }

    /// Its entry form while it takes entries, otherwise its leaderboard. A queue that became
    /// one pool goes straight to that pool's, which has the scores.
    pub fn url(&self) -> String {
        if self.can_enter {
            return format!("/competitions/{}/entry-form", self.id);
        }
        match self.queue.queued().map(|queue| queue.pools.as_slice()) {
            Some([pool]) => pool.url(),
            _ => format!("/competitions/{}/leaderboard", self.id),
        }
    }
}

/// The fewest and the most players among a queue's pools, and how many pools there are: the
/// pools it formed, or the ones its `entries` so far would make. Pools split the entries evenly,
/// so they differ by one player when the entries don't divide exactly.
fn pool_sizes(queue: &QueueView, entries: u64) -> (u64, u64, u64) {
    let sizes: Vec<u64> = queue.pools.iter().filter_map(|pool| pool.size).collect();
    if !sizes.is_empty() && sizes.len() == queue.pools.len() {
        let (min, max) = sizes.iter().fold((u64::MAX, 0), |(min, max), size| {
            (min.min(*size), max.max(*size))
        });
        return (min, max, sizes.len() as u64);
    }
    let pools = entries.div_ceil(queue.max_players.max(1)).max(1);
    (entries / pools, entries.div_ceil(pools), pools)
}

/// `65,000–70,000 sats`, or one amount when both ends are the same.
fn sats_range(smallest: u64, largest: u64) -> String {
    if smallest == largest {
        sats(smallest)
    } else {
        format!("{}–{}", format::thousands(smallest), sats(largest))
    }
}

fn refund_shares(competition: &Competition, phase: Phase) -> Option<Vec<u64>> {
    let params = competition.contract_parameters.as_ref()?;
    let outcome = if phase == Phase::Expired {
        dlctix::Outcome::Expiry
    } else {
        competition.get_current_outcome().ok()?
    };
    if params.players.is_empty() {
        return None;
    }
    params
        .players
        .iter()
        .map(|player| winner_payout_sats(params, &outcome, &player.pubkey).ok())
        .collect()
}

/// The badge for a competition's phase. Open, while a player can still enter, is the loudest;
/// finished competitions stay quiet, and say only whether they ran: how the pot or the
/// entry fees went back is in the title, the refund line and the leaderboard. A queue
/// split into pools says so: its pools carry on as competitions of their own.
pub fn phase_badge(competition: &CompetitionView) -> Markup {
    let split = competition
        .queue
        .queued()
        .is_some_and(|queue| !queue.pools.is_empty());
    badge(competition, split)
}

/// The badge in the list, where a split queue stands for its pools and shows
/// their phase (see [`listed`]).
fn list_badge(competition: &CompetitionView) -> Markup {
    badge(competition, false)
}

fn badge(competition: &CompetitionView, split: bool) -> Markup {
    let queue = competition.queue.queued();
    let (class, label) = match competition.phase {
        _ if split => ("badge badge-quiet", "Split into pools"),
        Phase::Upcoming if competition.full_before_start() => ("badge badge-open", "Full"),
        Phase::Upcoming if !competition.can_enter => ("badge badge-open", "Entries closed"),
        Phase::Upcoming => ("badge badge-open badge-enterable", "Open"),
        Phase::Live => ("badge badge-live", "Live"),
        Phase::AwaitingResult => ("badge badge-waiting", "Awaiting results"),
        Phase::Scored | Phase::Expired => ("badge badge-quiet", "Final"),
        // Cancelled by the operator, not for want of entries.
        Phase::Cancelled if !competition.did_not_fill() => ("badge badge-quiet", "Cancelled"),
        Phase::Unfilled | Phase::Cancelled | Phase::Failed => ("badge badge-quiet", "Didn't run"),
    };
    let title = match competition.phase {
        _ if split => None,
        _ if competition.did_not_fill() => {
            Some(match (queue.is_some(), competition.paid_nothing()) {
                (true, true) => "Too few players entered to make a pool; no entry fees were paid",
                (true, false) => {
                    "Too few players entered to make a pool; every entry fee is returned"
                }
                (false, true) => "Not enough entries by the start; no entry fees were paid",
                (false, false) => "Not enough entries by the start; every entry fee is returned",
            })
        }
        Phase::Failed => Some("It stopped before it ran, so nothing is scored"),
        Phase::Scored if competition.pot_refunded => {
            Some("No entry scored, so the pot is shared back among the entries")
        }
        Phase::Expired => Some(
            "The oracle never signed a result in time, so the pot is shared back among the entries",
        ),
        _ => None,
    };
    html! { span class=(class) title=[title] { (label) } }
}

/// Under a competition that didn't run: where its entry fees stand. Escrow refunds open at
/// their locktime, so until then it says when; nothing when no fee was paid.
pub fn refund_line(competition: &CompetitionView, now: OffsetDateTime) -> Option<Markup> {
    if !competition.owes_refunds() {
        return None;
    }
    Some(match competition.refunds(now) {
        Refunds::Nothing => return None,
        Refunds::Locked(at) => html! { "Refunds open " (format::time(at, TimeStyle::DateTime)) },
        Refunds::Pending => html! { "Refunding…" },
        Refunds::Done => html! { "Refunded" },
        Refunds::Partly => html! { "Not all refunded" },
    })
}

/// Which list the page shows: the competitions not yet started, the live ones, or those
/// awaiting results and the finished.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    Open,
    #[default]
    Live,
    Finished,
}

impl Tab {
    /// Its `?show=` value; the Live tab is the page's own address.
    pub fn param(self) -> Option<&'static str> {
        match self {
            Tab::Open => Some("open"),
            Tab::Live => None,
            Tab::Finished => Some("finished"),
        }
    }

    pub fn from_param(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Tab::Open),
            "live" => Some(Tab::Live),
            "finished" => Some(Tab::Finished),
            _ => None,
        }
    }
}

/// The longest search kept.
const SEARCH_LENGTH: usize = 64;

/// What the list shows: which tab, which page of finished competitions, whether cancelled
/// ones are included, and what the tab is searched for.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    pub tab: Tab,
    pub page: usize,
    pub show_cancelled: bool,
    /// The start of a competition's id, or a station's code or name; `None` for every one.
    pub search: Option<String>,
    /// The stations whose names match the search, from the oracle's stations when the
    /// handler has them.
    pub stations: HashSet<String>,
}

impl ListOptions {
    /// A search for `text`, trimmed and cut to a sensible length; `None` when it is empty.
    pub fn search_for(text: &str) -> Option<String> {
        let text: String = text.trim().chars().take(SEARCH_LENGTH).collect();
        (!text.is_empty()).then_some(text)
    }

    fn link(tab: Tab, page: usize, show_cancelled: bool, search: Option<&str>) -> String {
        let mut parts = Vec::new();
        if let Some(tab) = tab.param() {
            parts.push(format!("show={tab}"));
        }
        if let Some(search) = search {
            parts.push(format!("q={}", query_encode(search)));
        }
        if page > 0 {
            parts.push(format!("page={page}"));
        }
        if show_cancelled {
            parts.push("cancelled=1".to_owned());
        }
        if parts.is_empty() {
            "/competitions".to_owned()
        } else {
            format!("/competitions?{}", parts.join("&"))
        }
    }

    pub fn url(&self) -> String {
        Self::link(
            self.tab,
            self.page,
            self.show_cancelled,
            self.search.as_deref(),
        )
    }

    /// This list's `page`.
    fn page_url(&self, page: usize) -> String {
        Self::link(self.tab, page, self.show_cancelled, self.search.as_deref())
    }

    /// `tab`'s first page, unsearched, keeping whether cancelled ones are shown.
    fn tab_url(&self, tab: Tab) -> String {
        Self::link(tab, 0, self.show_cancelled, None)
    }

    /// Whether `competition` is one the search asks for: its id or one of its pools' ids
    /// starts with it, or one of its stations has it in its code or name.
    fn matches(&self, competition: &CompetitionView) -> bool {
        let Some(search) = self.search.as_deref().map(str::to_lowercase) else {
            return true;
        };
        let search = search.as_str();
        let pools = competition
            .queue
            .queued()
            .map(|queue| queue.pools.as_slice())
            .unwrap_or_default();
        competition.id.to_lowercase().starts_with(search)
            || pools
                .iter()
                .any(|pool| pool.id.to_lowercase().starts_with(search))
            || competition.locations.iter().any(|station| {
                station.to_lowercase().contains(search) || self.stations.contains(station)
            })
    }
}

/// `text` as a query string value.
fn query_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            b' ' => "+".to_owned(),
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

/// A link that replaces the list in place and records the new address.
fn list_link(url: String, label: Markup) -> Markup {
    html! {
        a href=(url) hx-get=(url) hx-target="#competitions-page" hx-select="#competitions-page"
          hx-swap="outerHTML" hx-push-url="true" { (label) }
    }
}

/// What the list shows for `options`: the Open tab's competitions not yet started, the Live
/// tab's running ones, or the Finished tab's awaiting results and a page of the finished.
struct Sections<'a> {
    /// Soonest start first.
    open: Vec<&'a CompetitionView>,
    /// Soonest start first.
    live: Vec<&'a CompetitionView>,
    waiting: Vec<&'a CompetitionView>,
    /// This page of the finished ones, newest first.
    finished: Vec<&'a CompetitionView>,
    /// How many are open, live and finished in all, whatever the page shows.
    open_count: usize,
    live_count: usize,
    finished_count: usize,
    page: usize,
    pages: usize,
    /// How many cancelled competitions there are, shown or not.
    cancelled: usize,
    /// The competition to act on now, above every tab: the soonest to enter, or with none open
    /// the next live one to end.
    featured: Option<&'a CompetitionView>,
    /// The other format, already in the list on the Open tab.
    companion: Option<&'a CompetitionView>,
}

impl<'a> Sections<'a> {
    /// `competitions` as [`listed`] gives them.
    fn of(competitions: &'a [CompetitionView], options: &ListOptions) -> Self {
        let mut open = by_phase(competitions, &[Phase::Upcoming]);
        let mut live = by_phase(competitions, &[Phase::Live]);
        let mut waiting = by_phase(competitions, &[Phase::AwaitingResult]);
        let finished_phases: &[Phase] = if options.show_cancelled {
            &[
                Phase::Unfilled,
                Phase::Scored,
                Phase::Expired,
                Phase::Failed,
                Phase::Cancelled,
            ]
        } else {
            &[
                Phase::Unfilled,
                Phase::Scored,
                Phase::Expired,
                Phase::Failed,
            ]
        };
        let mut finished = by_phase(competitions, finished_phases);
        let cancelled = by_phase(competitions, &[Phase::Cancelled]).len();
        // Soonest first: the next one to enter, the next to end, the next result due.
        open.sort_by_key(|competition| competition.start);
        live.sort_by_key(|competition| competition.start);
        waiting.sort_by_key(|competition| competition.start);
        finished.sort_by_key(|competition| std::cmp::Reverse(competition.end));
        let open_count = open.len();
        let live_count = live.len();
        let finished_count = finished.len();
        let featured = open
            .iter()
            .find(|competition| competition.can_enter)
            .or_else(|| live.first())
            .copied();

        let companion = featured
            .filter(|first| first.can_enter && options.tab != Tab::Open)
            .and_then(|first| {
                open.iter().copied().find(|other| {
                    other.can_enter
                        && other.scoring_rules.is_streak() != first.scoring_rules.is_streak()
                })
            });
        let (mut page, mut pages) = (0, 1);
        match options.tab {
            Tab::Open => {
                open.retain(|competition| options.matches(competition));
                live.clear();
                waiting.clear();
                finished.clear();
            }
            Tab::Live => {
                live.retain(|competition| options.matches(competition));
                open.clear();
                waiting.clear();
                finished.clear();
            }
            Tab::Finished => {
                waiting.retain(|competition| options.matches(competition));
                finished.retain(|competition| options.matches(competition));
                pages = finished.len().div_ceil(PAGE_SIZE).max(1);
                page = options.page.min(pages - 1);
                finished = finished
                    .into_iter()
                    .skip(page * PAGE_SIZE)
                    .take(PAGE_SIZE)
                    .collect();
                // Those awaiting results lead the first page.
                if page > 0 {
                    waiting.clear();
                }
                open.clear();
                live.clear();
            }
        }
        Self {
            open,
            live,
            waiting,
            finished,
            open_count,
            live_count,
            finished_count,
            page,
            pages,
            cancelled,
            featured,
            companion,
        }
    }

    /// The featured competition, then the tab's lists without it.
    fn shown(&self) -> impl Iterator<Item = &'a CompetitionView> + '_ {
        let listed = self
            .open
            .iter()
            .chain(&self.live)
            .chain(&self.waiting)
            .chain(&self.finished)
            .copied();
        self.featured
            .into_iter()
            .chain(self.companion)
            .chain(without(&listed.collect::<Vec<_>>(), self.featured))
    }
}

/// The featured competition, which the handler fetches weather for.
pub fn featured_id(competitions: &[CompetitionView], options: &ListOptions) -> Option<String> {
    let competitions = listed(competitions);
    Sections::of(&competitions, options)
        .featured
        .map(|competition| competition.id.clone())
}

/// The ids of the competitions the list shows for `options`: the ones a page needs refunds and
/// contracts for. A queue split into pools is shown by its own id.
pub fn shown_ids(competitions: &[CompetitionView], options: &ListOptions) -> Vec<String> {
    let competitions = listed(competitions);
    Sections::of(&competitions, options)
        .shown()
        .map(|competition| competition.id.clone())
        .collect()
}

/// Competitions page content: the intro with the competition to act on now, then the tab's list.
pub fn competitions_page(
    competitions: &[CompetitionView],
    options: &ListOptions,
    now: OffsetDateTime,
) -> Markup {
    lobby_page(competitions, options, &Lobby::default(), now)
}

/// What the lobby shows beyond the competitions themselves.
#[derive(Debug, Default)]
pub struct Lobby {
    /// Station id to its city, `Afton, WY`, from the oracle's stations when the handler has
    /// them.
    pub cities: HashMap<String, String>,
    /// The featured competition's forecasts and map pins, when they are ready.
    pub weather: Option<(Vec<StationForecast>, Vec<StationPin>)>,
    /// Whether there are songs for the music button to play.
    pub music: bool,
}

impl Lobby {
    fn cities(&self, competition: &CompetitionView) -> Vec<&str> {
        competition.cities(&self.cities)
    }
}

/// WeatherStar 4000+ (`vendor/ws4kp`) in widescreen kiosk mode with its Current Conditions and
/// Regional Forecast, touring the regions its `scripts/custom.js` lists (`tour=true`). Current
/// Conditions also feeds the crawl along the bottom, which stays blank without it. Every screen is
/// named on or off, since an unnamed one falls back to what the visitor's browser last saved.
/// With its alerts screen off, WeatherStar 8.2.3 throws a few errors as it starts; the forecast
/// plays regardless.
const WEATHERSTAR_TOUR: &str = concat!(
    "/weatherstar/?kiosk=true&tour=true&viewMode=wide-enhanced",
    "&regional-forecast=true&hazards=false&current-weather=true&latest-observations=false",
    "&hourly=false&hourly-graph=false&travel=false&local-forecast=false&extended-forecast=false",
    "&almanac=false&spc-outlook=false&climate=false&radar=false&future-radar=false",
    "&latLon=%7B%22lat%22%3A41.9%2C%22lon%22%3A-87.6%7D",
);

/// [`competitions_page`] with the cities and the featured competition's weather.
pub fn lobby_page(
    competitions: &[CompetitionView],
    options: &ListOptions,
    lobby: &Lobby,
    now: OffsetDateTime,
) -> Markup {
    let competitions = &listed(competitions);
    let sections = Sections::of(competitions, options);

    html! {
        // Outside the refreshed part, so the 30 second refresh never restarts its tour. Desktop
        // only: shared/page.js loads it where competitions.css shows it.
        iframe class="weatherstar" data-src=(WEATHERSTAR_TOUR) title="Regional forecast" tabindex="-1" {}
        @if lobby.music {
            div class="weatherstar-controls" { (music_toggle()) }
        }
        div id="competitions-page"
            hx-get=(options.url())
            hx-trigger="every 30s, fw:countdown-ended from:body"
            hx-select="#competitions-page"
            hx-swap="outerHTML" {
            (intro(sections.featured, lobby, now))
            @if let Some(other) = sections.companion {
                (list(&[other], lobby, now))
            }
            (full_list(&sections, options, lobby, now))
        }
    }
}

/// `list` less the `featured` competition.
fn without<'a>(
    list: &[&'a CompetitionView],
    featured: Option<&CompetitionView>,
) -> Vec<&'a CompetitionView> {
    list.iter()
        .copied()
        .filter(|competition| featured.is_none_or(|featured| featured.id != competition.id))
        .collect()
}

/// The tab's competitions, those `?q=` asks for, the finished a page at a time after those awaiting
/// results. The featured competition leads the page, so the list doesn't repeat it, and leaves it
/// out when it is the only one.
fn full_list(
    sections: &Sections,
    options: &ListOptions,
    lobby: &Lobby,
    now: OffsetDateTime,
) -> Markup {
    let (title, shown, empty) = match options.tab {
        Tab::Open => ("Open", &sections.open, "Nothing is open right now."),
        Tab::Live => ("Live", &sections.live, "Nothing is live right now."),
        Tab::Finished => ("Final", &sections.finished, "No final results yet."),
    };
    let rest = without(shown, sections.featured);
    html! {
        (tabs(sections, options))
        @if !sections.waiting.is_empty() {
            (group("Awaiting results", &sections.waiting, None, lobby, now))
        }
        @if shown.is_empty() || !rest.is_empty() {
            section class="competition-group" {
                div class="group-heading" {
                    h2 class="title is-5" { (title) }
                    @if options.tab == Tab::Finished {
                        (cancelled_toggle(sections, options))
                    }
                }
                @if shown.is_empty() {
                    p class="empty-state" {
                        @match &options.search {
                            Some(search) => { "Nothing matches “" (search) "”." }
                            None => { (empty) }
                        }
                    }
                } @else {
                    (list(&rest, lobby, now))
                }
                @if options.tab == Tab::Finished && sections.pages > 1 {
                    nav class="pager" aria-label="Finished competitions pages" {
                        @if sections.page > 0 {
                            (list_link(options.page_url(sections.page - 1), html! { "← Newer" }))
                        }
                        span { "Page " (sections.page + 1) " of " (sections.pages) }
                        @if sections.page + 1 < sections.pages {
                            (list_link(options.page_url(sections.page + 1), html! { "Older →" }))
                        }
                    }
                }
            }
        }
    }
}

/// The open, live and finished lists, the one shown marked current.
fn tabs(sections: &Sections, options: &ListOptions) -> Markup {
    let tab = |tab: Tab, label: Markup| {
        html! {
            li class=[(options.tab == tab).then_some("is-active")]
               aria-current=[(options.tab == tab).then_some("page")] {
                (list_link(options.tab_url(tab), label))
            }
        }
    };
    html! {
        nav class="tabs competition-tabs" aria-label="Competition lists" {
            ul {
                (tab(Tab::Open, html! { "Open " span class="tab-count" { (sections.open_count) } }))
                (tab(Tab::Live, html! { "Live " span class="tab-count" { (sections.live_count) } }))
                (tab(Tab::Finished, html! { "Final " span class="tab-count" { (sections.finished_count) } }))
            }
        }
    }
}

/// Show or hide the cancelled competitions, when there are any.
fn cancelled_toggle(sections: &Sections, options: &ListOptions) -> Markup {
    let show = !options.show_cancelled;
    let url = ListOptions::link(options.tab, 0, show, options.search.as_deref());
    html! {
        @if sections.cancelled > 0 {
            span class="cancelled-toggle" {
                (list_link(
                    url,
                    html! { (if show { "Show" } else { "Hide" }) " cancelled (" (sections.cancelled) ")" },
                ))
            }
        }
    }
}

/// The competitions the list shows. An unlisted competition is left out: it is reached by its
/// link. A queued competition stands for its pools, which its page links: a pool whose
/// competition is listed isn't, and a queue split into pools is listed where its least advanced
/// pool is, since it has no lifecycle of its own after the split.
pub(crate) fn listed(competitions: &[CompetitionView]) -> Vec<CompetitionView> {
    fn pools_of<'a>(
        competitions: &'a [CompetitionView],
        parent: &'a str,
    ) -> impl Iterator<Item = &'a CompetitionView> {
        competitions.iter().filter(move |competition| {
            matches!(&competition.queue, Queue::Pool(pool) if pool.parent_id == parent)
        })
    }
    let listed_parent = |competition: &CompetitionView| match &competition.queue {
        Queue::Pool(pool) => competitions
            .iter()
            .any(|parent| parent.id == pool.parent_id),
        _ => false,
    };
    competitions
        .iter()
        .filter(|competition| !competition.unlisted && !listed_parent(competition))
        .map(|competition| {
            let mut shown = competition.clone();
            if competition
                .queue
                .queued()
                .is_some_and(|queue| !queue.pools.is_empty())
            {
                if let Some(phase) = pools_of(competitions, &competition.id)
                    .map(|pool| pool.phase)
                    .min_by_key(|phase| progress(*phase))
                {
                    shown.phase = phase;
                }
            }
            shown
        })
        .collect()
}

/// How far along a competition in `phase` is, for listing a queue with its least advanced pool.
fn progress(phase: Phase) -> u8 {
    match phase {
        Phase::Upcoming => 0,
        Phase::Live => 1,
        Phase::AwaitingResult => 2,
        Phase::Scored => 3,
        Phase::Expired => 4,
        Phase::Unfilled => 5,
        Phase::Failed => 6,
        Phase::Cancelled => 7,
    }
}

fn by_phase<'a>(competitions: &'a [CompetitionView], phases: &[Phase]) -> Vec<&'a CompetitionView> {
    competitions
        .iter()
        .filter(|competition| phases.contains(&competition.phase))
        .collect()
}

/// How to play, and the competition to act on now.
fn intro(featured: Option<&CompetitionView>, lobby: &Lobby, now: OffsetDateTime) -> Markup {
    html! {
        section class="intro" {
            div class="intro-text" {
                h1 class="title intro-title" { "Daily Fantasy Weather" }
                p class="intro-link" {
                    a href="/help" hx-get="/help" hx-target="#main-content" hx-push-url="true" { "How to play →" }
                }
            }
            @if let Some(competition) = featured {
                (featured_card(competition, lobby, now))
            }
        }
    }
}

/// The competition to act on now, as a forecast panel: the next to lock, or with none open the
/// next live one to end. Its countdown is the headline, to the second (`format::clock`).
fn featured_card(competition: &CompetitionView, lobby: &Lobby, now: OffsetDateTime) -> Markup {
    let live = competition.phase == Phase::Live;
    let upcoming = competition.phase == Phase::Upcoming;
    let cities = lobby.cities(competition);
    let until = if live {
        competition.end
    } else {
        competition.start
    };
    html! {
        article class=(format!("featured-card is-{}", phase_class(competition.phase)))
                data-featured-id=(competition.id) {
            // The details and Make picks beside the map, so the lists below stay in view.
            div class="featured-body" {
                div class="featured-main" {
                    p class="featured-kicker" {
                        (list_badge(competition))
                        @if competition.scoring_rules.is_streak() { " Streak / Survivor" }
                        @if live { " Ends in" } @else if competition.scoring_rules.is_streak() { " · Entry closes in" } @else { " Picks lock in" }
                    }
                    p class="pixel featured-clock" data-countdown=(until.unix_timestamp()) data-clock {
                        (format::clock(until - now))
                    }
                    p class="featured-window" {
                        (format::zoned_time(competition.start, TimeStyle::Weekday)) " · "
                        (competition.duration_label()) " · "
                        @if competition.scoring_rules.is_streak() {
                            @if competition.can_enter { "Pick Round 1 now · Pay once" } @else { "1 pick per round" }
                        } @else {
                            (competition.number_of_values_per_entry) " picks"
                        }
                        @if let Some(queue) = competition.queue.queued().filter(|queue| queue.pools.len() > 1) {
                            " · " (queue.pools.len()) " pools"
                        }
                    }
                    @if let Some(name) = &competition.name {
                        p class="featured-cities" { (name) }
                    } @else if !cities.is_empty() {
                        p class="featured-cities" { (cities.join(" · ")) }
                    }
                    dl class="featured-facts" {
                        @if competition.top_prize().is_some() {
                            div {
                                dt { "Prize pool" }
                                dd { (competition.pot()) }
                                @if let Some(note) = prize_note(competition) { small class="prize-note" { (note) } }
                            }
                        }
                        @if competition.can_enter {
                            div { dt { "Entry" } dd { (sats(competition.price())) } }
                        }
                        div {
                            dt { @if upcoming { "Seats" } @else { "Players" } }
                            @match competition.seat_fill() {
                                Some((filled, seats)) => {
                                    dd { (filled) "/" (seats) }
                                    @if upcoming { small { (seats - filled) " left" } }
                                }
                                None => { dd class="featured-entered" { (competition.entries()) } }
                            }
                        }
                    }
                    a class="button is-primary is-fullwidth is-medium"
                      href=(competition.url()) hx-get=(competition.url())
                      hx-target="#main-content" hx-push-url="true" {
                        @if competition.can_enter { (entry_action(competition)) }
                        @else if competition.scoring_rules.is_streak() { "View season" }
                        @else { "Watch live" }
                    }
                }
                @if let Some((stations, pins)) = lobby.weather.as_ref().filter(|(_, pins)| !pins.is_empty()) {
                    div class="featured-map" { (station_map(&map_marks(stations, pins), "Forecast", false)) }
                }
            }
        }
    }
}

/// The one line under a prize pool: how it splits, or that the winner takes it all.
fn prize_note(competition: &CompetitionView) -> Option<String> {
    competition
        .prize_split()
        .or_else(|| competition.prize_rule())
}

/// One group of competitions under its heading, with a link to all of them when the group
/// shows only some.
fn group(
    title: &str,
    competitions: &[&CompetitionView],
    more: Option<Markup>,
    lobby: &Lobby,
    now: OffsetDateTime,
) -> Markup {
    html! {
        section class="competition-group" {
            div class="group-heading" {
                h2 class="title is-5" { (title) }
                @if let Some(more) = more {
                    span class="group-more" { (more) }
                }
            }
            (list(competitions, lobby, now))
        }
    }
}

/// The competitions as cards; open ones can be sorted.
fn list(competitions: &[&CompetitionView], lobby: &Lobby, now: OffsetDateTime) -> Markup {
    let sortable = competitions
        .iter()
        .any(|competition| competition.phase == Phase::Upcoming);
    html! {
        div class="competition-list" data-sortable[sortable] {
            @if sortable && competitions.len() > 1 {
                div class="competition-sorts" role="group" aria-label="Sort these contests" {
                    span class="competition-sorts-label" { "Sort" }
                    (sort_heading("Starts", "start"))
                    (sort_heading("Entry fee", "fee"))
                    (sort_heading("Prize pool", "prize"))
                }
            }
            @for competition in competitions {
                (contest_card(competition, &lobby.cities(competition), now))
            }
        }
    }
}

fn sort_heading(label: &str, key: &str) -> Markup {
    html! {
        button type="button" class="competition-sort" data-sort=(key)
            aria-label=(format!("Sort by {label}")) {
            (label) " " span class="sort-direction" aria-hidden="true" { "↕" }
        }
    }
}

/// One competition as a card, without its cities; the whole card links to its entry form or
/// leaderboard.
pub fn competition_row(competition: &CompetitionView, now: OffsetDateTime) -> Markup {
    contest_card(competition, &[], now)
}

fn entry_action(competition: &CompetitionView) -> &'static str {
    if competition.scoring_rules.is_streak() {
        "Join Streak"
    } else {
        "Make picks"
    }
}

/// One competition as a ticket: when it starts, how long it runs, its cities and seats, with a
/// stub for its prize pool and what it costs. The whole card links to its entry form or
/// leaderboard.
fn contest_card(competition: &CompetitionView, cities: &[&str], now: OffsetDateTime) -> Markup {
    let action = if competition.can_enter {
        entry_action(competition)
    } else if competition.phase == Phase::Cancelled {
        "Details"
    } else if competition.scoring_rules.is_streak() {
        "View season"
    } else if competition.phase == Phase::Live {
        "Watch live"
    } else {
        "Leaderboard"
    };
    // A screen reader's summary of the facts the card lays out.
    let mut facts = Vec::new();
    if competition.can_enter {
        facts.push(format!("Entry fee {}", sats(competition.price())));
    }
    if competition.top_prize().is_some() {
        facts.push(match competition.prize_split() {
            Some(split) => format!("Prize pool {} ({split})", competition.pot()),
            None => format!("Prize pool {}", competition.pot()),
        });
    }
    facts.push(competition.duration_label());
    facts.push(match competition.queue {
        Queue::Queued(_) => competition.entries(),
        _ => format!("{} entries", competition.entries()),
    });
    let facts = facts.join(" · ");
    html! {
        a class=(format!("competition-row contest-card is-{}", phase_class(competition.phase)))
          data-competition-id=(competition.id) data-facts=(facts)
          data-start=(competition.start.unix_timestamp()) data-fee=(competition.price())
          data-prize=[competition.top_prize().map(|_| competition.pot_sats())]
          href=(competition.url()) hx-get=(competition.url())
          hx-target="#main-content" hx-push-url="true" {
            span class="ticket-main" {
                span class="card-head" {
                    span class="cell-status" {
                        (list_badge(competition))
                        @if competition.scoring_rules.is_streak() {
                            span class="cell-note" { "Streak / Survivor" @if competition.can_enter { " · Pick now, pay once" } }
                        }
                    }
                    span class="cell-window" {
                        span class="card-title" { (format::zoned_time(competition.start, format::TimeStyle::Weekday)) }
                        @match competition.phase {
                            Phase::Upcoming => {
                                span class="cell-note" { @if competition.scoring_rules.is_streak() { "entry closes in " } @else { "locks in " } span data-countdown=(competition.start.unix_timestamp()) { (format::duration(competition.start - now)) } }
                            }
                            Phase::Live => {
                                span class="cell-note" { @if competition.scoring_rules.is_streak() { "season ends in up to " } @else { "observations end in " } span data-countdown=(competition.end.unix_timestamp()) { (format::duration(competition.end - now)) } }
                            }
                            Phase::AwaitingResult if competition.result_is_late(now) => { span class="cell-note" { "results are late" } }
                            Phase::Expired => { span class="cell-note" { "no result · pot shared back" } }
                            Phase::Scored if competition.pot_refunded => { span class="cell-note" { "no winner · pot shared back" } }
                            _ => {}
                        }
                        @if let Some(refunds) = refund_line(competition, now) {
                            span class="cell-note refund-line" { (refunds) }
                        }
                        @match &competition.queue {
                            Queue::Queued(queue) if queue.pools.is_empty() && queue.seats().is_none() => {
                                span class="cell-note" { "pools of up to " (queue.max_players) }
                            }
                            Queue::Queued(queue) if queue.pools.is_empty() => {}
                            Queue::Queued(queue) if queue.pools.len() == 1 => { span class="cell-note" { "1 pool" } }
                            Queue::Queued(queue) => { span class="cell-note" { (queue.pools.len()) " pools" } }
                            Queue::Pool(pool) => { span class="cell-note" { (pool.label()) } }
                            Queue::Single => {}
                        }
                    }
                    span class="card-duration cell-duration" {
                        small { "Duration" }
                        b { (competition.duration_label()) }
                    }
                }
                @if let Some(name) = &competition.name {
                    span class="card-cities" { (name) }
                } @else if !cities.is_empty() {
                    span class="card-cities" { (cities.join(" · ")) }
                }
                span class="cell-entries" {
                    small { @if competition.phase == Phase::Upcoming { "Seats" } @else { "Players" } }
                    (seats(competition))
                    @if competition.phase == Phase::Upcoming {
                        span class="cell-note player-entries" data-player-entries=(competition.id)
                          data-entry-limit=(competition.max_entries_per_player) {
                            (competition.max_entries_per_player) " max per player"
                        }
                    }
                }
            }
            span class="ticket-stub" {
                @if competition.top_prize().is_some() {
                    span class="card-figure cell-win" {
                        small { "Prize pool" }
                        b { (competition.pot()) }
                        @if let Some(note) = prize_note(competition) { span class="cell-note prize-note" { (note) } }
                    }
                }
                @if competition.can_enter {
                    span class="card-figure cell-fee" { small { "Entry" } b { (sats(competition.price())) } }
                }
                span class="cell-action" { (action) " →" }
            }
        }
    }
}

/// The class a card or an entry's row takes for its phase, which sets its stripes.
pub(crate) fn phase_class(phase: Phase) -> &'static str {
    match phase {
        Phase::Upcoming => "open",
        Phase::Live => "live",
        Phase::AwaitingResult => "waiting",
        _ => "done",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use time::macros::datetime;

    pub(crate) const NOW: OffsetDateTime = datetime!(2026-09-24 12:00 UTC);

    pub(crate) fn view(id: &str, phase: Phase, start_offset_minutes: i64) -> CompetitionView {
        let start = NOW + time::Duration::minutes(start_offset_minutes);
        CompetitionView {
            id: id.to_owned(),
            phase,
            start,
            end: start + time::Duration::minutes(10),
            signing: start + time::Duration::minutes(15),
            expiry: None,
            entry_fee: 5000,
            ticket_price: 5250,
            network_fee: None,
            service_fee_percent: "5%".into(),
            total_pool: 15000,
            total_entries: 1,
            total_allowed_entries: 3,
            paid_places: 1,
            can_enter: phase == Phase::Upcoming,
            number_of_values_per_entry: 9,
            max_entries_per_player: 1,
            name: None,
            locations: vec!["KPWM".into()],
            scoring_rules: ScoringRules::Fixed,
            metrics: Metric::ALL.to_vec(),
            window_shape: None,
            refunds: RefundProgress::default(),
            pot_refunded: false,
            refund_shares: None,
            queue: Queue::Single,
            unlisted: false,
            funding: None,
        }
    }

    pub(crate) const POOL: &str = "01a0c226-0000-7000-8000-000000000001";

    /// A queue taking entries, with `entries` so far.
    pub(crate) fn queued(id: &str, entries: u64) -> CompetitionView {
        let mut queue = view(id, Phase::Upcoming, 60);
        queue.total_entries = entries;
        queue.queue = Queue::Queued(QueueView {
            min_players: Some(2),
            max_players: 25,
            entries: Some(entries),
            max_entries: None,
            held: None,
            pools: vec![],
        });
        queue
    }

    fn position(html: &str, needle: &str) -> usize {
        html.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing"))
    }

    /// The competitions `html` lists, in order.
    fn row_ids(html: &str) -> Vec<String> {
        html.match_indices(r#"data-competition-id=""#)
            .map(|(at, found)| {
                let rest = &html[at + found.len()..];
                rest[..rest.find('"').unwrap()].to_owned()
            })
            .collect()
    }

    #[test]
    fn lobby_offers_both_formats_once_regardless_of_which_locks_first() {
        for offset in [30, 90] {
            let mut streak = queued("weekly", 1);
            streak.start = NOW + time::Duration::minutes(offset);
            streak.scoring_rules = ScoringRules::Streak;
            let games = [queued("regular", 1), streak];
            for tab in [Tab::Open, Tab::Live, Tab::Finished] {
                let options = ListOptions {
                    tab,
                    ..Default::default()
                };
                let page = competitions_page(&games, &options, NOW).into_string();
                assert_eq!(page.matches("Streak / Survivor").count(), 1);
                assert_eq!(page.matches("Join Streak").count(), 1);
                assert_eq!(page.matches("Make picks").count(), 1);
                assert!(page.contains("/competitions/weekly/entry-form"));
                assert!(page.contains("/competitions/regular/entry-form"));
                let mut ids = shown_ids(&games, &options);
                ids.sort();
                assert_eq!(ids, ["regular", "weekly"]);
            }
        }
    }

    /// Each tab lists its own; the Final tab puts those awaiting results first and the newest
    /// finished next.
    #[test]
    fn each_tab_lists_its_own_with_the_newest_finished_first() {
        let competitions = vec![
            view("finished-old", Phase::Scored, -300),
            view("open", Phase::Upcoming, 60),
            view("finished-new", Phase::Scored, -100),
            view("waiting", Phase::AwaitingResult, -30),
            view("live", Phase::Live, -5),
            view("live-later", Phase::Live, -2),
        ];
        let page = |tab| {
            competitions_page(
                &competitions,
                &ListOptions {
                    tab,
                    ..Default::default()
                },
                NOW,
            )
            .into_string()
        };
        // The page opens on the Live tab, under the one to enter.
        let live = competitions_page(&competitions, &ListOptions::default(), NOW).into_string();
        assert!(
            live.contains(r#"<li class="is-active" aria-current="page"><a href="/competitions""#)
        );
        assert!(
            position(&live, r#"href="/competitions/open/entry-form""#)
                < position(&live, "competition-tabs")
        );
        assert_eq!(row_ids(&live), ["live", "live-later"]);
        // Every tab features it; as the Open tab's only competition, it isn't listed again.
        let open = page(Tab::Open);
        assert!(open.contains(r#"href="/competitions/open/entry-form""#));
        assert!(row_ids(&open).is_empty() && !open.contains(">Open</h2>"));
        let finished = page(Tab::Finished);
        assert_eq!(
            row_ids(&finished),
            ["waiting", "finished-new", "finished-old"]
        );
        assert!(position(&finished, ">Awaiting results</h2>") < position(&finished, ">Final</h2>"));
    }

    /// Open competitions come soonest first, including full competitions, and the
    /// soonest is featured; live ones and those awaiting results come by start, the earliest
    /// first.
    #[test]
    fn open_and_live_competitions_come_soonest_first() {
        let mut full = view("full", Phase::Upcoming, 30);
        full.can_enter = false;
        let competitions = vec![
            view("open-later", Phase::Upcoming, 300),
            full,
            view("open-soon", Phase::Upcoming, 60),
            view("open-middle", Phase::Upcoming, 120),
            view("live-late", Phase::Live, -2),
            view("live-early", Phase::Live, -8),
            view("waiting-late", Phase::AwaitingResult, -12),
            view("waiting-early", Phase::AwaitingResult, -60),
        ];
        let page = |tab| {
            competitions_page(
                &competitions,
                &ListOptions {
                    tab,
                    ..Default::default()
                },
                NOW,
            )
            .into_string()
        };
        let open = page(Tab::Open);
        assert_eq!(row_ids(&open), ["full", "open-middle", "open-later"]);
        // The soonest to enter is featured above the list instead of in it.
        assert_eq!(
            open.matches(r#"data-competition-id="open-soon""#).count(),
            0
        );
        assert!(open.contains(r#"href="/competitions/open-soon/entry-form""#));
        assert!(open.contains(r#"<h2 class="title is-5">Open</h2>"#));
        assert_eq!(row_ids(&page(Tab::Live)), ["live-early", "live-late"]);
        assert_eq!(
            row_ids(&page(Tab::Finished)),
            ["waiting-early", "waiting-late"]
        );
    }

    /// The Live and Final tabs list them all, the finished a page at a time.
    #[test]
    fn the_live_and_final_tabs_list_them_all() {
        let mut competitions: Vec<_> = (0..6)
            .map(|index| view(&format!("live-{index}"), Phase::Live, -9 + index))
            .collect();
        competitions.extend(
            (0..5).map(|index| view(&format!("done-{index}"), Phase::Scored, -1000 + index * 20)),
        );
        let live = competitions_page(&competitions, &ListOptions::default(), NOW).into_string();
        // The first live one is featured instead of listed.
        assert!(live.contains("Ends in"));
        assert_eq!(
            row_ids(&live),
            ["live-1", "live-2", "live-3", "live-4", "live-5"]
        );
        assert!(!live.contains("done-"));
        assert!(!live.contains("Page 1 of"));
        assert!(live.contains(r#"href="/competitions?show=finished""#));
        assert!(live.contains(r#"aria-current="page""#));
        let finished = competitions_page(
            &competitions,
            &ListOptions {
                tab: Tab::Finished,
                ..Default::default()
            },
            NOW,
        )
        .into_string();
        assert_eq!(
            row_ids(&finished),
            ["done-4", "done-3", "done-2", "done-1", "done-0"]
        );
        // The page refreshes itself as the tab it shows.
        assert!(finished.contains(r#"hx-get="/competitions?show=finished""#));
    }

    /// The Live and Finished tabs are searched by the start of an id, a station's code, or the
    /// stations the handler found by name.
    #[test]
    fn the_tabs_are_searched_by_id_or_station() {
        let mut portland = view("0199aaaa-done", Phase::Scored, -100);
        portland.locations = vec!["KPWM".into()];
        let mut boston = view("0199bbbb-done", Phase::Scored, -200);
        boston.locations = vec!["KBOS".into()];
        let competitions = [portland, boston];
        let search = |text: &str, stations: &[&str]| {
            let options = ListOptions {
                tab: Tab::Finished,
                search: ListOptions::search_for(text),
                stations: stations.iter().map(|station| station.to_string()).collect(),
                ..Default::default()
            };
            row_ids(&competitions_page(&competitions, &options, NOW).into_string())
        };
        assert_eq!(search("0199AAAA", &[]), ["0199aaaa-done"]);
        assert_eq!(search("kbos", &[]), ["0199bbbb-done"]);
        assert_eq!(search("Portland, ME", &["KPWM"]), ["0199aaaa-done"]);
        assert_eq!(search("  ", &[]).len(), 2);
        assert!(search("denver", &[]).is_empty());

        let options = ListOptions {
            tab: Tab::Finished,
            search: ListOptions::search_for("Portland, ME"),
            ..Default::default()
        };
        let html = competitions_page(&competitions, &options, NOW).into_string();
        assert!(html.contains("Nothing matches “Portland, ME”."));
        // The page refreshes with the search.
        assert!(html.contains(r#"hx-get="/competitions?show=finished&amp;q=Portland%2C+ME""#));
    }

    #[test]
    fn the_open_competition_is_featured_with_a_countdown_and_enter() {
        let html = competitions_page(
            &[view("open", Phase::Upcoming, 133)],
            &ListOptions::default(),
            NOW,
        )
        .into_string();
        // The countdown is the card's headline, to the second, under the flashing Open badge.
        assert!(
            html.contains(r#"badge-enterable">Open</span> Picks lock in</p>"#),
            "{html}"
        );
        assert!(html.contains(r#"data-clock>02:13:00</p>"#), "{html}");
        assert!(html.contains(r#"href="/competitions/open/entry-form""#));
        assert!(html.contains(">Daily Fantasy Weather</h1>"));
        assert!(html.contains(r#"href="/help""#));
        // What it costs, all in, and what first place wins; the network fee is in the entry fee
        // once known.
        assert!(html.contains("<dt>Entry</dt><dd>5,250 sats</dd>"));
        assert!(!html.contains(">Price<"));
        let pot = view("open", Phase::Upcoming, 133).pot();
        assert!(html.contains(&format!("<dt>Prize pool</dt><dd>{pot}</dd>")));
        assert!(!html.contains("Paid places") && !html.contains(">Pot<"));
        let mut priced = view("open", Phase::Upcoming, 133);
        priced.network_fee = Some(437);
        let row = competition_row(&priced, NOW).into_string();
        assert!(row.contains(r#"<small>Entry</small><b>5,687 sats</b>"#));
        assert!(row.contains(&format!(
            "Entry fee 5,687 sats · Prize pool {} · 10 min · 1 of 3 entries",
            priced.pot()
        )));
    }

    #[test]
    fn cancelled_competitions_are_hidden_until_asked_for() {
        let competitions = vec![
            view("done", Phase::Scored, -100),
            view("unfilled", Phase::Cancelled, -200),
        ];
        let finished = ListOptions {
            tab: Tab::Finished,
            ..Default::default()
        };
        let hidden = competitions_page(&competitions, &finished, NOW).into_string();
        assert!(!hidden.contains("unfilled"));
        assert!(hidden.contains("Show cancelled (1)"));
        assert!(hidden.contains(r#"href="/competitions?show=finished&amp;cancelled=1""#));

        let shown = competitions_page(
            &competitions,
            &ListOptions {
                show_cancelled: true,
                ..finished
            },
            NOW,
        )
        .into_string();
        assert!(shown.contains("unfilled"));
        assert!(
            shown.contains("Didn&#39;t run") || shown.contains("Didn't run"),
            "an unfilled competition says so"
        );
        assert!(!shown.contains("badge-failed"));
        assert!(shown.contains("Hide cancelled (1)"));
    }

    fn text(markup: Markup) -> String {
        markup.into_string().replace("&#39;", "'")
    }

    /// The window started before it filled: not live, and not hidden with
    /// the cancelled ones while its refunds are on their way.
    #[test]
    fn an_unfilled_competition_says_its_refund_is_pending() {
        let unfilled = view("unfilled", Phase::Unfilled, -5);
        let html = text(competitions_page(
            std::slice::from_ref(&unfilled),
            &ListOptions {
                tab: Tab::Finished,
                ..Default::default()
            },
            NOW,
        ));
        assert!(html.contains(">Didn't run</span>"));
        assert!(html.contains("Refunding…"));
        assert!(!html.contains("badge-live"));
        assert!(!html.contains("ends in"));
        assert!(unfilled.did_not_fill());
        assert!(!unfilled.can_enter);
    }

    /// Nothing about refunds with nothing paid in. Escrowed fees say when their refunds open
    /// while the escrows are locked, "Refunding…" once they are open, and "Refunded" once every
    /// escrowed fee is back.
    #[test]
    fn an_unfilled_competition_says_where_its_refunds_stand() {
        let badge = |view: &CompetitionView| text(phase_badge(view));
        let line = |view: &CompetitionView| refund_line(view, NOW).map(text);

        let mut empty = view("empty", Phase::Unfilled, -5);
        empty.total_entries = 0;
        assert!(badge(&empty).contains(">Didn't run</span>"));
        assert!(badge(&empty).contains("no entry fees were paid"));
        assert_eq!(line(&empty), None);

        // A fee paid into escrow without an entry is still owed back, once its escrow's
        // refund leaf opens.
        let opens_at = NOW + time::Duration::hours(20);
        let mut escrowed = empty.clone();
        escrowed.refunds = RefundProgress {
            escrowed: 1,
            refunded: 0,
            written_off: 0,
            opens_at: Some(opens_at),
            ..Default::default()
        };
        assert!(badge(&escrowed).contains("every entry fee is returned"));
        assert_eq!(escrowed.refunds(NOW), Refunds::Locked(opens_at));
        let locked = line(&escrowed).unwrap();
        assert!(locked.starts_with("Refunds open <time"), "{locked}");
        assert!(locked.contains(">Sep 25, 08:00 UTC</time>"), "{locked}");
        assert!(!locked.contains("pending"));

        // Open: under way, whatever the count.
        assert_eq!(
            escrowed.refunds(opens_at + time::Duration::minutes(1)),
            Refunds::Pending
        );
        escrowed.refunds.opens_at = Some(NOW - time::Duration::minutes(1));
        assert_eq!(line(&escrowed).as_deref(), Some("Refunding…"));

        let mut cancelled = view("cancelled", Phase::Cancelled, -600);
        cancelled.total_entries = 2;
        cancelled.refunds = RefundProgress {
            escrowed: 3,
            refunded: 2,
            written_off: 0,
            opens_at: Some(NOW + time::Duration::hours(1)),
            ..Default::default()
        };
        // Some are back already, so the rest are being refunded, not locked.
        assert_eq!(line(&cancelled).as_deref(), Some("Refunding…"));
        cancelled.refunds.refunded = 3;
        assert_eq!(line(&cancelled).as_deref(), Some("Refunded"));
        assert!(badge(&cancelled).contains(">Didn't run</span>"));

        // An escrow an operator wrote off is no longer owed, but wasn't returned either: over
        // once the rest are back, and not all refunded.
        cancelled.refunds.refunded = 1;
        cancelled.refunds.escrowed = 2;
        cancelled.refunds.written_off = 1;
        assert_eq!(line(&cancelled).as_deref(), Some("Refunding…"));
        cancelled.refunds.refunded = 2;
        assert_eq!(cancelled.refunds(NOW), Refunds::Partly);
        assert_eq!(line(&cancelled).as_deref(), Some("Not all refunded"));
        let mut written_off = empty.clone();
        written_off.refunds = RefundProgress {
            escrowed: 0,
            refunded: 0,
            written_off: 1,
            opens_at: None,
            ..Default::default()
        };
        assert_eq!(written_off.refunds(NOW), Refunds::Partly);
        assert_eq!(line(&written_off).as_deref(), Some("Not all refunded"));
        assert!(!badge(&written_off).contains("no entry fees were paid"));
        // Its entries are the ones that arrived; the refund line counts the fee.
        assert_eq!(written_off.entries(), "0 of 3");
        assert_eq!(written_off.entered(), 1);

        // A paid ticket whose entry never arrived is not a tenth entry beside "didn't fill".
        let mut short = view("short", Phase::Cancelled, -600);
        short.total_entries = 9;
        short.total_allowed_entries = 10;
        short.refunds = RefundProgress {
            escrowed: 10,
            ..Default::default()
        };
        assert_eq!(short.entries(), "9 of 10");
        assert!(short.did_not_fill());

        // Held Lightning payments are released when it is cancelled.
        let mut held = view("held", Phase::Cancelled, -600);
        held.total_entries = 2;
        assert_eq!(line(&held).as_deref(), Some("Refunded"));

        // The list shows the line under the window.
        let row = text(competition_row(&escrowed, NOW));
        assert!(row.contains(r#"<span class="cell-note refund-line">Refunding…</span>"#));
    }

    /// Finished competitions say only whether they ran; an operator's cancellation stays
    /// "Cancelled".
    #[test]
    fn finished_competitions_say_finished_or_did_not_run() {
        let badge = |view: &CompetitionView| text(phase_badge(view));
        let mut returned = view("returned", Phase::Scored, -60);
        returned.pot_refunded = true;
        for finished in [
            view("scored", Phase::Scored, -60),
            returned.clone(),
            view("expired", Phase::Expired, -60),
        ] {
            assert!(
                badge(&finished).contains(">Final</span>"),
                "{}",
                finished.id
            );
        }
        assert!(text(competition_row(&returned, NOW)).contains("no winner · pot shared back"));
        assert!(badge(&view("failed", Phase::Failed, -60)).contains(">Didn't run</span>"));
        let mut operator = view("operator", Phase::Cancelled, -60);
        operator.total_entries = 3;
        assert!(badge(&operator).contains(">Cancelled</span>"));
        assert_eq!(refund_line(&operator, NOW).map(text), None);
        // Its entry fees held by Lightning: refunded once every invoice is released, not all
        // refunded when one was settled instead.
        operator.refunds = RefundProgress {
            held: 2,
            released: 1,
            ..Default::default()
        };
        assert!(operator.owes_refunds());
        assert_eq!(
            refund_line(&operator, NOW).map(text).as_deref(),
            Some("Refunding…")
        );
        operator.refunds.released = 2;
        assert_eq!(
            refund_line(&operator, NOW).map(text).as_deref(),
            Some("Refunded")
        );
        operator.refunds.released = 1;
        operator.refunds.settled = 1;
        assert_eq!(
            refund_line(&operator, NOW).map(text).as_deref(),
            Some("Not all refunded")
        );
        assert!(badge(&operator).contains(">Cancelled</span>"));

        // Cancelled with every seat taken, as a failed kickoff check does: the escrowed fees
        // are owed back all the same.
        let mut full = view("full", Phase::Cancelled, -60);
        full.total_entries = full.total_allowed_entries;
        full.refunds = RefundProgress {
            escrowed: 5,
            refunded: 0,
            written_off: 0,
            opens_at: Some(NOW - time::Duration::minutes(1)),
            ..Default::default()
        };
        assert!(!full.did_not_fill());
        assert!(badge(&full).contains(">Cancelled</span>"));
        assert_eq!(
            refund_line(&full, NOW).map(text).as_deref(),
            Some("Refunding…")
        );
        assert!(text(competition_row(&full, NOW))
            .contains(r#"<span class="cell-note refund-line">Refunding…</span>"#));
        full.refunds.refunded = 5;
        assert_eq!(
            refund_line(&full, NOW).map(text).as_deref(),
            Some("Refunded")
        );
        // A failed competition with escrowed fees says the same.
        let mut failed = view("failed", Phase::Failed, -60);
        failed.refunds = RefundProgress {
            escrowed: 3,
            refunded: 0,
            written_off: 0,
            opens_at: None,
            ..Default::default()
        };
        assert!(failed.owes_refunds());
        assert!(
            refund_line(&failed, NOW).is_some(),
            "a failed competition with escrows shows its refunds"
        );
        for old in [
            "Pot return<",
            "Contract expired",
            "Didn't fill",
            "Too few entries",
            ">Failed<",
        ] {
            for competition in [&returned, &operator] {
                assert!(!badge(competition).contains(old));
            }
        }
    }

    /// An unlisted competition is reached by its link only: the list leaves it out, and it is
    /// never featured.
    #[test]
    fn unlisted_competitions_are_not_listed() {
        let mut hidden = view("hidden-open", Phase::Upcoming, 30);
        hidden.unlisted = true;
        let mut hidden_done = view("hidden-done", Phase::Scored, -100);
        hidden_done.unlisted = true;
        let competitions = [
            hidden,
            hidden_done,
            view("listed-open", Phase::Upcoming, 60),
        ];
        let open = ListOptions {
            tab: Tab::Open,
            ..Default::default()
        };
        let html = competitions_page(&competitions, &open, NOW).into_string();
        assert!(!html.contains("hidden-open"));
        assert!(html.contains(r#"href="/competitions/listed-open/entry-form""#));
        assert_eq!(
            shown_ids(&competitions, &open),
            vec!["listed-open".to_owned()]
        );
        let finished = ListOptions {
            tab: Tab::Finished,
            ..Default::default()
        };
        let html = competitions_page(&competitions, &finished, NOW).into_string();
        assert!(!html.contains("hidden-done"));
        assert!(html.contains("No final results yet."));
    }

    /// The rows the handler completes are exactly the rows the page shows.
    #[test]
    fn shown_ids_are_the_rows_the_page_shows() {
        let mut competitions: Vec<_> = (0..25)
            .map(|index| {
                view(
                    &format!("done-{index:02}"),
                    Phase::Scored,
                    -1000 + index * 20,
                )
            })
            .collect();
        competitions.push(view("open", Phase::Upcoming, 60));
        competitions.push(view("live", Phase::Live, -5));
        competitions.push(view("cancelled", Phase::Cancelled, -30));
        for tab in [Tab::Open, Tab::Live, Tab::Finished] {
            for page in 0..4 {
                for show_cancelled in [false, true] {
                    let options = ListOptions {
                        tab,
                        page,
                        show_cancelled,
                        ..Default::default()
                    };
                    let html = competitions_page(&competitions, &options, NOW).into_string();
                    // The featured competition leads the page instead of being a row.
                    let mut rendered = row_ids(&html);
                    rendered.extend(html.match_indices(r#"data-featured-id=""#).map(
                        |(at, found)| {
                            let rest = &html[at + found.len()..];
                            rest[..rest.find('"').unwrap()].to_owned()
                        },
                    ));
                    let mut shown = shown_ids(&competitions, &options);
                    rendered.sort();
                    shown.sort();
                    assert_eq!(
                        rendered, shown,
                        "{tab:?}, page {page}, cancelled {show_cancelled}"
                    );
                }
            }
        }
    }

    #[test]
    fn finished_competitions_page_ten_at_a_time() {
        let competitions: Vec<_> = (0..25)
            .map(|index| {
                view(
                    &format!("done-{index:02}"),
                    Phase::Scored,
                    -1000 + index * 20,
                )
            })
            .collect();
        let finished = ListOptions {
            tab: Tab::Finished,
            ..Default::default()
        };
        let first = competitions_page(&competitions, &finished, NOW).into_string();
        assert_eq!(first.matches("class=\"competition-row ").count(), 10);
        assert!(first.contains("done-24") && !first.contains("done-14"));
        assert!(first.contains("Page 1 of 3"));
        assert!(first.contains(r#"href="/competitions?show=finished&amp;page=1""#));

        let last = competitions_page(
            &competitions,
            &ListOptions {
                page: 2,
                ..finished
            },
            NOW,
        )
        .into_string();
        assert_eq!(last.matches("class=\"competition-row ").count(), 5);
        assert!(last.contains("done-00"));
        assert!(last.contains("← Newer"));
    }

    #[test]
    fn rows_are_links_so_the_whole_row_is_clickable() {
        let html = competition_row(&view("live", Phase::Live, -5), NOW).into_string();
        assert!(html.starts_with("<a class=\"competition-row "));
        assert!(html.contains(r#"href="/competitions/live/leaderboard""#));
        assert!(html.contains(r#"<small>Duration</small><b>10 min</b>"#));
        assert!(!html.contains("ends in"));
    }

    #[test]
    fn refunded_and_cancelled_rows_do_not_advertise_winner_prizes() {
        let mut refunded = view("refunded", Phase::Scored, -60);
        refunded.pot_refunded = true;
        for competition in [refunded, view("cancelled", Phase::Cancelled, -60)] {
            let html = competition_row(&competition, NOW).into_string();
            assert!(!html.contains("1st wins"));
            // Nothing to buy either.
            assert!(!html.contains("cell-fee"));
        }
    }

    /// A queue has no seat count: it shows how many entered, never "X of Y" or "Full", and how
    /// its entries are grouped.
    #[test]
    fn a_queue_shows_how_many_entered_and_its_pool_size() {
        let queue = queued("q", 40);
        let row = competition_row(&queue, NOW).into_string();
        assert!(row.contains("<small>Seats</small>40 entered"), "{row}");
        assert!(row.contains("pools of up to 25"));
        // Forty entries make two pools of twenty.
        assert!(row.contains(
            "Entry fee 5,250 sats · Prize pool 100,000 sats per pool · 10 min · 40 entered"
        ));
        assert_eq!(queue.pot(), "100,000 sats per pool");
        let six = queued("q", 6);
        assert_eq!(six.win(), "30,000 sats");
        // Before anyone enters, a pool's winner takes at least a smallest pool's pot.
        assert_eq!(queued("q", 0).win(), "10,000 sats");
        assert!(row.contains(r#"href="/competitions/q/entry-form""#));
        assert!(!row.contains(" of 3"));
        assert!(phase_badge(&queue).into_string().contains(">Open</span>"));

        let page = competitions_page(std::slice::from_ref(&queue), &ListOptions::default(), NOW)
            .into_string();
        assert!(!page.contains("1st place"));
        assert!(!page.contains("Full"));

        let mut closed = queued("q", 200);
        closed.can_enter = false;
        let badge = phase_badge(&closed).into_string();
        assert!(badge.contains("Entries closed") && !badge.contains("Full"));
    }

    /// Twenty-seven entries make pools of fourteen and thirteen: the pot and the prize are a
    /// range, never the smaller pool's alone.
    #[test]
    fn a_queue_with_uneven_pools_shows_the_range_of_their_pots() {
        let queue = queued("q", 27);
        assert_eq!(queue.pot(), "65,000–70,000 sats per pool");
        assert_eq!(queue.win(), "65,000–70,000 sats");
        assert_eq!(queue.top_prize(), Some(65_000));
        let row = competition_row(&queue, NOW).into_string();
        assert!(row.contains(r#"<small>Prize pool</small><b>65,000–70,000 sats per pool</b>"#));

        // Once formed, the pools' own sizes decide, whatever the entry count says.
        let mut split = queued("q", 30);
        split.phase = Phase::Scored;
        split.can_enter = false;
        if let Queue::Queued(queue) = &mut split.queue {
            queue.pools = [(0, 14), (1, 13)]
                .into_iter()
                .map(|(index, size)| PoolLink {
                    id: POOL.into(),
                    index: Some(index),
                    size: Some(size),
                })
                .collect();
        }
        assert_eq!(split.pot(), "65,000–70,000 sats per pool");
        assert_eq!(split.win(), "65,000–70,000 sats");

        // Pools of one size keep one figure.
        if let Queue::Queued(queue) = &mut split.queue {
            queue.pools[0].size = Some(13);
        }
        assert_eq!(split.pot(), "65,000 sats per pool");
        assert_eq!(split.win(), "65,000 sats");
    }

    /// A result past its signing time is said to be late in the list; one still due is not.
    #[test]
    fn a_result_past_its_signing_time_is_late() {
        // Ends ten minutes after its start; signing is due five minutes after that.
        let due_soon = view("w", Phase::AwaitingResult, -14);
        assert!(!due_soon.result_is_late(NOW));
        assert!(!competition_row(&due_soon, NOW)
            .into_string()
            .contains("results are late"));
        let late = view("w", Phase::AwaitingResult, -60);
        assert!(late.result_is_late(NOW));
        assert!(competition_row(&late, NOW)
            .into_string()
            .contains(r#"<span class="cell-note">results are late</span>"#));
        assert!(!view("w", Phase::Scored, -60).result_is_late(NOW));
    }

    #[test]
    fn a_queue_split_into_pools_says_so_and_each_pool_says_which() {
        const PARENT: &str = "01a0c225-f3c4-71f3-9f62-4b74859cfc25";
        const OTHER_POOL: &str = "01a0c226-0000-7000-8000-000000000002";
        let mut split = queued(PARENT, 30);
        split.phase = Phase::AwaitingResult;
        split.can_enter = false;
        split.queue = Queue::Queued(QueueView {
            min_players: Some(2),
            max_players: 25,
            entries: Some(30),
            max_entries: None,
            held: None,
            pools: vec![
                PoolLink {
                    id: POOL.into(),
                    index: Some(0),
                    size: Some(15),
                },
                PoolLink {
                    id: OTHER_POOL.into(),
                    index: Some(1),
                    size: Some(15),
                },
            ],
        });
        assert!(phase_badge(&split)
            .into_string()
            .contains(">Split into pools</span>"));
        assert!(!split.did_not_fill());
        // The list shows the phase the queue is listed with, not the split.
        let row = competition_row(&split, NOW).into_string();
        assert!(row.contains(r#"<span class="cell-note">2 pools</span>"#));
        assert!(row.contains(">Awaiting results</span>"));
        assert!(!row.contains("Split into pools"));
        let mut one_pool = split.clone();
        if let Queue::Queued(queue) = &mut one_pool.queue {
            queue.pools.truncate(1);
        }
        assert!(competition_row(&one_pool, NOW)
            .into_string()
            .contains(r#"<span class="cell-note">1 pool</span>"#));

        let pool = |id: &str, index, phase| {
            let mut pool = view(id, phase, -5);
            pool.queue = Queue::Pool(PoolOf {
                parent_id: PARENT.into(),
                index: Some(index),
            });
            pool
        };
        let row = competition_row(&pool(OTHER_POOL, 1, Phase::Live), NOW).into_string();
        assert!(row.contains(r#"<span class="cell-note">Pool 2</span>"#));
        assert!(row.contains(
            r#"<meter min="0" max="3" value="1"></meter><span class="seat-text">1 of 3</span>"#
        ));

        // The list shows the queue once, with its least advanced pool, and not its pools.
        let all = [
            split.clone(),
            pool(POOL, 0, Phase::Scored),
            pool(OTHER_POOL, 1, Phase::Live),
        ];
        let shown = listed(&all);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].phase, Phase::Live);
        let page = competitions_page(&all, &ListOptions::default(), NOW).into_string();
        assert!(!page.contains("Awaiting results"));
        assert!(!page.contains("Split into pools"));
        assert!(page.contains(">Live</span>"));
        assert!(!page.contains("Pool 1") && !page.contains("Pool 2"));
        assert!(page.contains("2 pools"));

        // A pool whose queue isn't listed is listed itself.
        let orphan = [pool(POOL, 0, Phase::Scored)];
        assert_eq!(listed(&orphan).len(), 1);
    }

    #[test]
    fn a_queue_too_small_for_a_pool_is_refunded() {
        let mut small = queued("q", 1);
        small.phase = Phase::Unfilled;
        small.can_enter = false;
        small.refunds = RefundProgress {
            escrowed: 1,
            refunded: 0,
            written_off: 0,
            opens_at: None,
            ..Default::default()
        };
        assert!(small.did_not_fill());
        let badge = text(phase_badge(&small));
        assert!(badge.contains(">Didn't run</span>"));
        assert!(badge.contains("Too few players entered to make a pool"));
        assert_eq!(
            refund_line(&small, NOW).map(text).as_deref(),
            Some("Refunding…")
        );
        small.phase = Phase::Cancelled;
        if let Queue::Queued(queue) = &mut small.queue {
            queue.entries = Some(5);
        }
        assert!(!small.did_not_fill(), "a queue big enough was cancelled");
    }

    #[test]
    fn refund_amounts_use_the_attested_contract_and_preserve_historical_shares() {
        use crate::domain::CreateEvent;
        use dlctix::{
            bitcoin::{Amount, FeeRate},
            hashlock,
            secp::Scalar,
            ContractParameters, EventLockingConditions, MarketMaker, Outcome, PayoutWeights,
            Player,
        };
        let point = |byte: u8| Scalar::from_slice(&[byte; 32]).unwrap().base_point_mul();
        let attestation = Scalar::from_slice(&[20; 32]).unwrap();
        let event = EventLockingConditions {
            locking_points: vec![attestation.base_point_mul().into()],
            expiry: None,
        };
        let mut competition = Competition::new(&CreateEvent {
            id: uuid::Uuid::now_v7(),
            signing_date: NOW,
            start_observation_date: NOW - time::Duration::hours(2),
            end_observation_date: NOW - time::Duration::hours(1),
            locations: vec!["KPWM".into()],
            number_of_values_per_entry: 1,
            number_of_places_win: 1,
            total_allowed_entries: 3,
            entry_fee: 1_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(10),
            // Intentionally different: the signed funding value controls the refund.
            total_competition_pool: 6_000,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        competition.total_entries = 3;
        competition.event_announcement = Some(event.clone());
        competition.attestation = Some(attestation.into());
        assert!(CompetitionView::new(&competition, NOW)
            .refund_shares
            .is_none());

        competition.contract_parameters = Some(ContractParameters {
            market_maker: MarketMaker { pubkey: point(5) },
            players: (1u8..=3)
                .map(|key| Player {
                    pubkey: point(key),
                    ticket_hash: hashlock::sha256(&[key + 10; 32]),
                    payout_hash: hashlock::sha256(&[key + 1; 32]),
                })
                .collect(),
            event,
            outcome_payouts: [(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 34), (1, 33), (2, 33)]),
            )]
            .into(),
            fee_rate: FeeRate::from_sat_per_vb_u32(1),
            funding_value: Amount::from_sat(3_000),
            relative_locktime_block_delta: 72,
            anchor: None,
            outcome_bound_splits: false,
        });
        let historical = CompetitionView::new(&competition, NOW);
        assert!(historical.pot_refunded);
        assert_eq!(historical.refund_shares, Some(vec![1_020, 990, 990]));

        competition
            .contract_parameters
            .as_mut()
            .unwrap()
            .outcome_payouts
            .insert(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
            );
        assert_eq!(
            CompetitionView::new(&competition, NOW).refund_shares,
            Some(vec![1_000; 3])
        );

        // Invalid player indexes cannot be displayed as a plausible allocation.
        competition
            .contract_parameters
            .as_mut()
            .unwrap()
            .outcome_payouts
            .insert(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 1), (1, 1), (9, 1)]),
            );
        assert!(CompetitionView::new(&competition, NOW)
            .refund_shares
            .is_none());
        competition.attestation = None;
        assert!(CompetitionView::new(&competition, NOW)
            .refund_shares
            .is_none());

        // Expiry has its own signed allocation, independent of the attested outcome.
        competition.expiry_broadcasted_at = Some(NOW);
        competition
            .contract_parameters
            .as_mut()
            .unwrap()
            .outcome_payouts
            .insert(
                Outcome::Expiry,
                PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
            );
        let expired = CompetitionView::new(&competition, NOW);
        assert_eq!(expired.phase, Phase::Expired);
        assert!(!expired.pot_refunded);
        assert_eq!(expired.refund_shares, Some(vec![1_000; 3]));
        assert!(phase_badge(&expired)
            .into_string()
            .contains(">Final</span>"));
    }

    /// The default competition: a queue of 20 seats that plays as one pool and pays 70% and 30%
    /// from ten players, its winner taking the pot below that.
    pub(crate) fn twenty_seats(entries: u64) -> CompetitionView {
        let mut competition = queued("q", entries);
        competition.paid_places = 2;
        if let Queue::Queued(queue) = &mut competition.queue {
            queue.max_players = 20;
            queue.max_entries = Some(20);
        }
        competition
    }

    #[test]
    fn a_one_pool_queue_shows_its_seats_and_how_its_prizes_split() {
        let open = twenty_seats(3);
        assert_eq!(open.entries(), "3 of 20 seats filled · 17 left");
        assert_eq!(twenty_seats(13).seat_fill(), Some((13, 20)));
        assert_eq!(open.prize_split().as_deref(), Some("1st 70% · 2nd 30%"));
        assert_eq!(
            open.prize_rule().as_deref(),
            Some("Under 10 players: winner takes all")
        );
        // Three players: first place takes their pot.
        assert_eq!(open.win(), "15,000 sats");
        let row = competition_row(&open, NOW).into_string();
        assert!(
            row.contains(r#"<meter min="0" max="20" value="3"></meter><span class="seat-text">3 of 20 seats filled · 17 left</span>"#),
            "{row}"
        );
        assert!(row.contains(r#"<span class="cell-note prize-note">1st 70% · 2nd 30%</span>"#));
        // The ticket keeps one line under the pot; the rule for small pools is on the entry form.
        assert!(!row.contains("Under 10 players"));
        assert!(row.contains(&format!("Prize pool {} (1st 70% · 2nd 30%)", open.pot())));
        // One pool: no pool size to explain.
        assert!(!row.contains("pools of up to"));

        // From ten players first place takes 70% of the pot.
        assert_eq!(twenty_seats(10).win(), "35,000 sats");
        assert_eq!(twenty_seats(20).win(), "70,000 sats");
        assert_eq!(twenty_seats(20).entries(), "20 of 20 seats filled · 0 left");
        let mut started = twenty_seats(12);
        started.phase = Phase::Live;
        started.can_enter = false;
        assert_eq!(started.entries(), "12 of 20");

        // A queue that pays one place shows no split.
        assert!(queued("q", 3).prize_split().is_none());
        assert!(queued("q", 3).prize_rule().is_none());

        // Twenty seats paying one place: its winner takes the pot, at any size.
        let mut one = twenty_seats(3);
        one.paid_places = 1;
        assert!(one.prize_split().is_none());
        assert_eq!(one.prize_rule().as_deref(), Some("Winner takes all"));
        let row = competition_row(&one, NOW).into_string();
        assert!(row.contains("Winner takes all"), "{row}");
        assert!(!row.contains("Under 10 players"));
    }

    /// Seats left count what the entry cap counts: paid tickets and unexpired invoice holds. A
    /// queue whose last seats are held, not yet paid, is full until a hold lapses.
    #[test]
    fn seats_left_count_held_tickets_like_the_entry_cap() {
        let with_held = |paid: u64, held: u64| {
            let mut competition = twenty_seats(paid);
            if let Queue::Queued(queue) = &mut competition.queue {
                queue.held = Some(held);
            }
            // As the page builds it from the API's fields.
            let queue = competition.queue.queued().unwrap();
            competition.can_enter = queue.taken(paid) < 20;
            competition
        };
        let some_held = with_held(15, 18);
        assert_eq!(some_held.entries(), "18 of 20 seats filled · 2 left");
        assert!(some_held.can_enter && !some_held.is_full());

        // 19 paid and the last seat held for an unpaid invoice: full, never "1 left".
        let last_held = with_held(19, 20);
        assert_eq!(last_held.entries(), "20 of 20 seats filled · 0 left");
        assert_eq!(last_held.seat_fill(), Some((20, 20)));
        assert!(last_held.is_full() && !last_held.can_enter);
        let badge = phase_badge(&last_held).into_string();
        assert!(badge.contains(">Full</span>"), "{badge}");
        let row = competition_row(&last_held, NOW).into_string();
        assert!(!row.contains("1 left") && row.contains("Leaderboard"));

        // An older page without the held count falls back to the paid entries.
        let mut paid_only = twenty_seats(19);
        if let Queue::Queued(queue) = &mut paid_only.queue {
            queue.held = None;
        }
        assert_eq!(paid_only.entries(), "19 of 20 seats filled · 1 left");
    }

    /// The API's `held` field reaches the page, and a full queue cannot be entered.
    #[test]
    fn a_queue_read_from_the_api_is_full_when_every_seat_is_held() {
        let fields = serde_json::json!({
            "kind": "queued",
            "pool_rules": { "min_players": 2, "max_players": 20 },
            "entries": 19,
            "held": 20,
            "max_entries": 20,
            "pools": [],
        });
        let Queue::Queued(queue) = Queue::from_fields(fields.as_object().unwrap()) else {
            panic!("a queue");
        };
        assert_eq!(
            (queue.held, queue.taken(0), queue.seats()),
            (Some(20), 20, Some(20))
        );
    }
}
