//! A competition's leaderboard: every paid entry, ranked, with each pick's progress.
//!
//! [`Leaderboards::get`] is the one call a page needs. It returns [`Leaderboard`], whose rows are
//! in payout order and carry everything to render:
//!
//! - the standing to show (rank, shared on ties), the full entry id, and the player;
//! - per pick: the forecast, the value observed so far, how many hours of the window that covers,
//!   the points it would score now, and a [`PickState`];
//! - `provisional` until the oracle has attested the result. Provisional scores and ranks say
//!   "if the window ended now"; the final ones are the oracle's attested scores, unchanged.
//!
//! Picks are withheld until the observation window opens, when entries have closed.
//!
//! The oracle's weather is read through a cache that refreshes in the background, a few minutes
//! apart while a window is open, so a page never waits on the oracle for long: a read that finds
//! nothing cached waits for the first fetch only as long as its caller allows, then shows what
//! it has, with [`Leaderboard::refreshing`] saying whether the weather is still on its way.

mod phase;
pub mod progress;

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures::FutureExt;
use log::{debug, error, warn};
use nostr::ToBech32;
use time::OffsetDateTime;
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

pub use coordinator_core::leaderboard::PickProgress;
pub use phase::{phase_of, Phase};
pub use progress::{side, Metric, PickState, Rule, Standing};

use crate::{Competition, CompetitionKind, Coordinator, EntryStatus, Error, UserEntry};
use coordinator_infra::{
    oracle::{EventRoundsResponse, OracleLine, ScoringRules, StreakRoundStatus, ValueOptions},
    oracle_weather::{
        EventReadings, OracleWeather, PastDay, Reading, Station, StationObservations,
    },
    refresh_cache::{Cached, RefreshCache, RETRY_AFTER},
};
use coordinator_social::users::UserInfo;

/// How long a page's own render waits for a competition's first weather fetch.
pub const FIRST_READ_WAIT: Duration = Duration::from_millis(250);
/// How long a fragment that loads after its page may wait for a first weather fetch. Cold
/// fetches can queue behind others for the oracle, so this is a few seconds.
pub const LOAD_WAIT: Duration = Duration::from_secs(3);
/// Refresh interval while a window is open or awaiting its score. Stations report hourly.
const LIVE_TTL: Duration = Duration::from_secs(3 * 60);
/// Before a window opens only the forecast changes, about hourly.
const UPCOMING_TTL: Duration = Duration::from_secs(10 * 60);
/// An attested competition's weather is final.
const SCORED_TTL: Duration = Duration::from_secs(60 * 60);
const STATIONS_TTL: Duration = Duration::from_secs(60 * 60);
/// A station's past results gain one day a day, a few hours after it ends.
const PAST_DAYS_TTL: Duration = Duration::from_secs(60 * 60);
/// How long forecasts computed ahead of the oracle are kept. New forecasts are issued through
/// the day, and the oracle computes its own readings for an event within the hour.
const EARLY_FORECASTS_TTL: time::Duration = time::Duration::HOUR;
/// How often the background task refreshes open competitions ahead of any page.
const WARM_EVERY: Duration = Duration::from_secs(2 * 60);
/// Competitions whose weather is fetched from the oracle at once.
const ORACLE_REQUESTS: usize = 2;
/// How long after its window a competition's weather is still refreshed ahead of pages.
const WARM_AFTER_END: time::Duration = time::Duration::days(1);
/// How long the highs that colour the maps are kept. Forecasts and observations both change
/// about hourly.
const HEAT_TTL: Duration = Duration::from_secs(60 * 60);
/// How far ahead the oracle surely has forecasts. NOAA's go about six days out, and the newest
/// day arrives at an hour we don't know.
const HEAT_FORECAST_REACH: time::Duration = time::Duration::days(5);
/// Stations spread over the lower 48, whose highs colour the maps' land.
const HEAT_STATIONS: [&str; 88] = [
    "KSEA", "KPDX", "KMFR", "KSFO", "KSAC", "KFAT", "KLAX", "KSAN", "KRNO", "KLAS", "KPHX", "KTUS",
    "KBOI", "KGEG", "KSLC", "KELY", "KMSO", "KGTF", "KBIL", "KCPR", "KGJT", "KABQ", "KELP", "KFLG",
    "KDEN", "KCYS", "KBIS", "KFAR", "KRAP", "KPIR", "KOMA", "KLBF", "KICT", "KMKC", "KOKC", "KAMA",
    "KLBB", "KMAF", "KDFW", "KSAT", "KIAH", "KCRP", "KBRO", "KMSP", "KDLH", "KINL", "KDSM", "KSTL",
    "KORD", "KGRB", "KSAW", "KDTW", "KIND", "KCMH", "KCLE", "KSDF", "KMKL", "KLIT", "KSHV", "KMSY",
    "KJAN", "KBHM", "KBNA", "KATL", "KTLH", "KJAX", "KTPA", "KMIA", "KCHS", "KCLT", "KRDU", "KRIC",
    "KDCA", "KPIT", "KBUF", "KALB", "KJFK", "KBOS", "KPWM", "KCAR", "KBTV", "KEKO", "KWMC", "KBFF",
    "KSGF", "KTOP", "KLND", "KHLN",
];

/// The oracle's weather for one competition.
#[derive(Debug, Clone)]
pub struct CompetitionWeather {
    pub event: EventReadings,
    /// Observations over the window so far, or `None` when that request failed.
    pub observations: Option<Vec<StationObservations>>,
    /// Forecasts computed the oracle's way while it has no readings of its own for the event:
    /// until the coordinator creates the oracle's event, and up to an hour after. For a Streak
    /// season, those of the round in [`Self::round`].
    early_forecasts: EarlyForecastsState,
    /// The Streak round players pick from now, while the season has one.
    pub round: Option<PickRound>,
}

/// The Streak round whose picks are open, or while none is, the next to settle: Round 1 before
/// the season starts, or the round being observed. Its picks are scored against its own frozen
/// lines, on the one day it observes.
#[derive(Debug, Clone)]
pub struct PickRound {
    pub number: u32,
    pub start: OffsetDateTime,
    pub end: OffsetDateTime,
    lines: Vec<OracleLine>,
}

impl PickRound {
    pub fn of(season: &EventRoundsResponse) -> Option<Self> {
        let round = season
            .rounds
            .iter()
            .find(|round| round.status == StreakRoundStatus::Open)
            .or_else(|| {
                season
                    .rounds
                    .iter()
                    .find(|round| round.status != StreakRoundStatus::Settled)
            })?;
        Some(Self {
            number: round.round_number,
            start: round.start_observation_date,
            end: round.end_observation_date,
            lines: round.lines.clone(),
        })
    }
}

#[derive(Debug, Clone)]
enum EarlyForecastsState {
    /// Not applicable to this competition: a Streak season with no round left to pick.
    NotApplicable,
    /// Computing forecasts ahead of the oracle has failed so far (or is unneeded once event
    /// readings are present).
    Unavailable,
    /// Forecasts computed ahead of the oracle.
    Ready(EarlyForecasts),
}

#[derive(Debug, Clone)]
struct EarlyForecasts {
    readings: Vec<Reading>,
    computed_at: OffsetDateTime,
    /// The start of the window they are for, which a Streak season moves on each round.
    start: OffsetDateTime,
}

impl EarlyForecasts {
    /// Whether to compute them again. Before the window opens they change as forecasts are
    /// issued; once it opens the oracle's baseline stops changing, so they are computed once
    /// more to catch the forecasts issued since.
    fn due(&self, start: OffsetDateTime, now: OffsetDateTime) -> bool {
        self.start != start
            || (self.computed_at < start && now >= start)
            || now - self.computed_at >= EARLY_FORECASTS_TTL
    }
}

#[cfg(any(test, feature = "test-support"))]
impl CompetitionWeather {
    /// What the oracle holds for an event, with no observations beside it.
    pub fn of_event(event: EventReadings) -> Self {
        Self {
            event,
            observations: None,
            early_forecasts: EarlyForecastsState::Unavailable,
            round: None,
        }
    }
}

impl CompetitionWeather {
    /// The forecast the oracle compares `metric` at `station` with.
    pub fn forecast(&self, station: &str, metric: Metric) -> Option<f64> {
        // Once present, the oracle's reading is authoritative, including a missing baseline.
        // Replacing a missing final baseline with an early forecast would invent scored hits.
        // A Streak event's readings are the last observed round's, not the round being picked.
        if self.round.is_none() {
            if let Some(reading) = self.event.reading(station, metric.id()) {
                return reading.baseline;
            }
        }
        let EarlyForecastsState::Ready(early) = &self.early_forecasts else {
            return None;
        };
        early
            .readings
            .iter()
            .find(|reading| reading.target == station && reading.metric == metric.id())
            .and_then(|reading| reading.baseline)
    }

    /// What a pick on `metric` at `station` is scored against: the fixed rule, the event's band
    /// once the oracle has the event, or for Streak the band of the round being picked.
    pub fn rule(&self, rules: ScoringRules, station: &str, metric: Metric) -> Option<Rule> {
        match rules {
            ScoringRules::Fixed => Some(Rule::Fixed),
            ScoringRules::Lines | ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => {
                if metric.is_categorical() {
                    Some(Rule::Fixed)
                } else {
                    self.event
                        .line(station, metric.id())
                        .map(|line| Rule::Line {
                            lower: line.lower,
                            upper: line.upper,
                        })
                }
            }
            ScoringRules::Streak => self
                .round
                .as_ref()?
                .lines
                .iter()
                .find(|line| line.target == station && line.metric == metric.id())
                .map(|line| Rule::Line {
                    lower: line.lower,
                    upper: line.upper,
                }),
        }
    }

    /// Whether the forecasts are missing because computing them failed, rather than because
    /// none have been issued or the competition takes no upfront forecasts. They are fetched
    /// again within [`RETRY_AFTER`].
    pub fn forecasts_unavailable(&self) -> bool {
        (self.event.readings.is_empty() || self.round.is_some())
            && matches!(self.early_forecasts, EarlyForecastsState::Unavailable)
    }

    /// The value observed so far: the oracle's own reading once it has attested, otherwise the
    /// latest observations, or the oracle's last reading when those are unavailable.
    pub fn observed(&self, station: &str, metric: Metric) -> Option<f64> {
        let oracle = self
            .event
            .reading(station, metric.id())
            .and_then(|reading| reading.observed);
        if self.event.is_final() {
            return oracle;
        }
        match &self.observations {
            Some(observations) => observations
                .iter()
                .find(|observation| observation.station_id == station)
                .and_then(|observation| observation.value(metric.id()))
                .or(oracle),
            None => oracle,
        }
    }

    fn station(&self, station: &str) -> Option<&StationObservations> {
        self.observations
            .as_ref()?
            .iter()
            .find(|observation| observation.station_id == station)
    }
}

#[derive(Debug, Clone)]
pub struct Leaderboard {
    /// The competition's [`Phase::of`], except that it is `Scored` exactly when the rows hold
    /// the oracle's attested scores: a closed window counts as `Scored` as soon as the cached
    /// result is final, and as `AwaitingResult` until the cache has caught up with an
    /// attestation the coordinator already has.
    pub phase: Phase,
    /// Scores and ranks say "if the window ended now" until the oracle's attested result is in.
    pub provisional: bool,
    /// In payout order: highest score first, ties by entry id as the oracle breaks them.
    pub rows: Vec<LeaderboardRow>,
    /// When the oracle's weather was fetched; `None` until a first fetch succeeds.
    pub weather_fetched_at: Option<OffsetDateTime>,
    /// A weather fetch is running. Without weather yet, it is still loading; without weather
    /// and not refreshing, the last fetch failed and the next one is at most [`RETRY_AFTER`]
    /// away.
    pub refreshing: bool,
    /// The latest observation report at any of the competition's stations.
    pub observed_until: Option<OffsetDateTime>,
    /// The oracle could not verify the window's data, so it could not settle the event.
    pub settlement_blocked: bool,
}

#[derive(Debug, Clone)]
pub struct LeaderboardRow {
    /// The coordinator's entry id.
    pub entry_id: Uuid,
    pub player: Player,
    /// The oracle's final standing once attested, otherwise "if the window ended now".
    pub standing: Standing,
    /// Empty until the window opens.
    pub picks: Vec<PickProgress>,
}

#[derive(Debug, Clone)]
pub struct Player {
    /// The player's leaderboard name, or the start of the public key for a player without one.
    pub name: String,
    /// Nostr public key, hex.
    pub pubkey: String,
    /// The avatar's id (`vendor/avatars`), if the player picked one.
    pub avatar: Option<String>,
}

/// Builds leaderboards, and serves the oracle's weather to pages without making them wait.
pub struct Leaderboards {
    coordinator: Arc<Coordinator>,
    users: Arc<UserInfo>,
    weather: WeatherCache,
}

impl Leaderboards {
    pub fn new(
        coordinator: Arc<Coordinator>,
        users: Arc<UserInfo>,
        oracle_url: &str,
    ) -> anyhow::Result<Self> {
        let weather = WeatherCache::with_coordinator(oracle_url, Arc::clone(&coordinator))?;
        Ok(Self {
            coordinator,
            users,
            weather,
        })
    }

    /// The leaderboard of `competition`, as of the latest weather fetched. With no weather
    /// cached yet, this waits up to `wait` for the first fetch.
    pub async fn get(
        &self,
        competition: &Competition,
        wait: Duration,
    ) -> Result<Leaderboard, Error> {
        let (entries, weather) = tokio::join!(
            self.coordinator
                .competition_store
                .get_competition_entries(competition.id, vec![EntryStatus::Paid]),
            self.weather.weather(competition, wait),
        );
        let entries = entries?;
        let players = self.players(&entries).await;
        Ok(build(
            competition,
            &entries,
            &weather,
            &players,
            OffsetDateTime::now_utc(),
        ))
    }

    /// `entry`'s picks before the window opens, against the forecasts so far: what the
    /// leaderboard withholds from everyone, for the player who made them.
    pub async fn own_picks(
        &self,
        competition: &Competition,
        entry: &UserEntry,
        wait: Duration,
    ) -> Vec<PickProgress> {
        let weather = self.weather.weather(competition, wait).await;
        let event = &competition.event_submission;
        let (start, end) = (event.start_observation_date, event.end_observation_date);
        entry_picks(
            entry,
            event.scoring_rules(),
            weather.value(),
            Window::Open,
            start,
            end,
            (end - start).as_seconds_f64() / 3600.0,
        )
    }

    /// The oracle's weather for `competition`, possibly a few minutes old. With nothing cached
    /// yet, or only weather whose forecasts failed and are being fetched again, this waits up
    /// to `wait` for that fetch.
    pub async fn weather(
        &self,
        competition: &Competition,
        wait: Duration,
    ) -> Cached<CompetitionWeather> {
        self.weather.weather(competition, wait).await
    }

    /// Start fetching `competition`'s weather now, if it is due, without waiting for it.
    pub fn warm(&self, competition: &Competition) {
        self.weather.warm(competition);
    }

    /// Every station the oracle knows, refreshed hourly. With nothing cached yet, this waits up
    /// to `wait` for the first fetch.
    pub async fn stations(&self, wait: Duration) -> Cached<Vec<Station>> {
        self.weather.stations(wait).await
    }

    /// `station_id`'s forecasts and observations over its last 30 days, refreshed hourly. With
    /// nothing cached yet, this waits up to `wait` for the first fetch.
    pub async fn past_days(&self, station_id: String, wait: Duration) -> Cached<Vec<PastDay>> {
        self.weather.past_days(station_id, wait).await
    }

    /// The forecast high over `window` at stations across the country, by station, which
    /// colours the forecast maps. A window past the forecasts' reach takes an earlier day's
    /// highs (see [`within_forecast_reach`]), so the map is never plain while it waits.
    /// Refreshed hourly; with nothing cached yet, this waits up to `wait` for the first fetch.
    pub async fn forecast_highs(
        &self,
        window: (OffsetDateTime, OffsetDateTime),
        wait: Duration,
    ) -> Cached<Vec<(String, f64)>> {
        let window = within_forecast_reach(window, OffsetDateTime::now_utc());
        self.weather.highs(window, false, wait).await
    }

    /// The high observed so far over `window` at the same stations, which colours the
    /// leaderboard's map.
    pub async fn observed_highs(
        &self,
        window: (OffsetDateTime, OffsetDateTime),
        wait: Duration,
    ) -> Cached<Vec<(String, f64)>> {
        self.weather.highs(window, true, wait).await
    }

    async fn players(&self, entries: &[UserEntry]) -> HashMap<String, Player> {
        let mut players = HashMap::new();
        for entry in entries {
            if players.contains_key(&entry.pubkey) {
                continue;
            }
            // The name the player chose to show, else their username: this site's
            // public handle, which the watch party's chat shows too, so one name
            // identifies a player in both places. A Nostr-extension account has
            // neither and shows as the start of its key.
            let (name, avatar) = match nostr::PublicKey::from_hex(&entry.pubkey) {
                Ok(pubkey) => {
                    let npub = pubkey.to_bech32().unwrap_or_else(|never| match never {});
                    self.users
                        .name_and_avatar_by_pubkey(&npub)
                        .await
                        .unwrap_or_default()
                }
                Err(_) => (None, None),
            };
            players.insert(
                entry.pubkey.clone(),
                Player {
                    name: name.unwrap_or_else(|| entry.pubkey.chars().take(8).collect()),
                    pubkey: entry.pubkey.clone(),
                    avatar,
                },
            );
        }
        players
    }

    /// Keep open competitions' weather fresh ahead of any page, until `cancel`.
    pub fn spawn_refresher(self: &Arc<Self>, tracker: &TaskTracker, cancel: CancellationToken) {
        let leaderboards = Arc::clone(self);
        tracker.spawn(async move {
            let mut interval = tokio::time::interval(WARM_EVERY);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        // Pages still refresh what they read; don't let one bad tick stop this.
                        let tick = std::panic::AssertUnwindSafe(
                            leaderboards.refresh_open_competitions(),
                        );
                        if tick.catch_unwind().await.is_err() {
                            error!("Refreshing competitions' weather panicked");
                        }
                    }
                }
            }
        });
    }

    async fn refresh_open_competitions(&self) {
        self.weather.warm_stations();
        let competitions = match self.coordinator.list_competitions().await {
            Ok(competitions) => competitions,
            Err(e) => {
                debug!("Cannot list competitions to refresh their weather: {e}");
                return;
            }
        };
        let now = OffsetDateTime::now_utc();
        let mut by_id: HashMap<Uuid, &Competition> = HashMap::with_capacity(competitions.len());
        let mut forms_unavailable = 0;
        for competition in &competitions {
            by_id.insert(competition.id, competition);
            // Upcoming ones too: the entry form shows their forecasts.
            let phase = phase_of(competition, now);
            let current = match phase {
                Phase::Upcoming | Phase::Live => true,
                // Scored too, so the attested result reaches the cache without a page asking.
                // Once it has, it is refreshed hourly at most.
                Phase::AwaitingResult | Phase::Scored => {
                    now < competition.event_submission.end_observation_date + WARM_AFTER_END
                }
                _ => false,
            };
            if !current {
                continue;
            }
            if phase == Phase::Upcoming && takes_entries(competition) {
                // A zero wait reads what is cached, and starts the refresh that is due.
                let weather = self.weather(competition, Duration::ZERO).await;
                if entry_form_unavailable(competition, &weather) == Some(true) {
                    forms_unavailable += 1;
                }
            } else {
                self.warm(competition);
            }
        }
        coordinator_metrics::ENTRY_FORM_UNAVAILABLE.set(forms_unavailable);
        // Gradually backfill local oracle snapshots for older settled/expired competitions.
        if let Ok(missing) = self
            .coordinator
            .competitions_needing_oracle_snapshot(4)
            .await
        {
            for id in missing {
                if let Some(competition) = by_id.get(&id) {
                    self.warm(competition);
                }
            }
        }
    }
}

/// `window` moved back by whole days until it starts within the forecasts' reach of `now`.
fn within_forecast_reach(
    (start, end): (OffsetDateTime, OffsetDateTime),
    now: OffsetDateTime,
) -> (OffsetDateTime, OffsetDateTime) {
    let late = start - (now + HEAT_FORECAST_REACH);
    if !late.is_positive() {
        return (start, end);
    }
    let back = time::Duration::days(late.whole_days() + 1);
    (start - back, end - back)
}

/// Whether the entry form of `competition`, before its window, is still offered: a pool's
/// players come from its queue, and a full competition takes no more.
fn takes_entries(competition: &Competition) -> bool {
    match competition.kind {
        CompetitionKind::Pool => false,
        CompetitionKind::Single => !competition.has_full_entries(),
        CompetitionKind::Queued => true,
    }
}

/// Whether the entry form of `competition` cannot be completed for want of forecasts: the last
/// fetch of its weather failed, or fewer of its lines have a forecast to pick against than an
/// entry needs picks. `None` while the first fetch is still on its way.
///
/// Streak competitions take no upfront picks at entry time (weekly picks open round by round
/// after kickoff), so their entry form never waits on season-wide forecasts.
pub fn entry_form_unavailable(
    competition: &Competition,
    weather: &Cached<CompetitionWeather>,
) -> Option<bool> {
    if competition.event_submission.scoring_rules().is_streak() {
        return Some(false);
    }
    let Some(weather) = weather.value() else {
        return (!weather.refreshing).then_some(true);
    };
    let event = &competition.event_submission;
    let lines = event
        .locations
        .iter()
        .flat_map(|station| {
            event
                .metrics()
                .into_iter()
                .map(move |metric| (station, metric))
        })
        .filter(|(station, metric)| weather.forecast(station, *metric).is_some())
        .count();
    Some(weather.forecasts_unavailable() || lines < event.number_of_values_per_entry)
}

/// A window's start and end, and whether its highs are observed rather than forecast.
type HeatKey = (OffsetDateTime, OffsetDateTime, bool);

/// The oracle's weather for each competition, and its stations, refreshed in the background.
struct WeatherCache {
    oracle: OracleWeather,
    coordinator: Option<Arc<Coordinator>>,
    weather: Arc<RefreshCache<Uuid, CompetitionWeather>>,
    stations: Arc<RefreshCache<(), Vec<Station>>>,
    past_days: Arc<RefreshCache<String, Vec<PastDay>>>,
    heat: Arc<RefreshCache<HeatKey, Vec<(String, f64)>>>,
    /// Oracle weather requests in flight at once.
    oracle_requests: Arc<Semaphore>,
}

type WeatherFetch =
    std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<CompetitionWeather>> + Send>>;

impl WeatherCache {
    #[cfg(test)]
    fn new(oracle_url: &str) -> anyhow::Result<Self> {
        Ok(Self {
            oracle: OracleWeather::new(oracle_url)?,
            coordinator: None,
            weather: Arc::new(RefreshCache::new()),
            stations: Arc::new(RefreshCache::new()),
            past_days: Arc::new(RefreshCache::new()),
            heat: Arc::new(RefreshCache::new()),
            oracle_requests: Arc::new(Semaphore::new(ORACLE_REQUESTS)),
        })
    }

    fn with_coordinator(oracle_url: &str, coordinator: Arc<Coordinator>) -> anyhow::Result<Self> {
        Ok(Self {
            oracle: OracleWeather::new(oracle_url)?,
            coordinator: Some(coordinator),
            weather: Arc::new(RefreshCache::new()),
            stations: Arc::new(RefreshCache::new()),
            past_days: Arc::new(RefreshCache::new()),
            heat: Arc::new(RefreshCache::new()),
            oracle_requests: Arc::new(Semaphore::new(ORACLE_REQUESTS)),
        })
    }

    /// Weather whose forecasts failed is refreshed within [`RETRY_AFTER`], and a reader that
    /// finds only that waits for the retry like a reader that finds nothing, so a page's retry
    /// can show the forecasts it fetched.
    async fn weather(
        &self,
        competition: &Competition,
        wait: Duration,
    ) -> Cached<CompetitionWeather> {
        let (ttl, fetch) = self.weather_fetch(competition);
        self.weather
            .get_usable(
                competition.id,
                ttl,
                wait,
                |weather| !weather.forecasts_unavailable(),
                fetch,
            )
            .await
    }

    fn warm(&self, competition: &Competition) {
        let (ttl, fetch) = self.weather_fetch(competition);
        self.weather.refresh(competition.id, ttl, fetch);
    }

    async fn stations(&self, wait: Duration) -> Cached<Vec<Station>> {
        let oracle = self.oracle.clone();
        self.stations
            .get((), STATIONS_TTL, wait, move || async move {
                oracle.stations().await
            })
            .await
    }

    async fn past_days(&self, station_id: String, wait: Duration) -> Cached<Vec<PastDay>> {
        let oracle = self.oracle.clone();
        let station = station_id.clone();
        self.past_days
            .get(station_id, PAST_DAYS_TTL, wait, move || async move {
                oracle.past_days(&station).await
            })
            .await
    }

    async fn highs(
        &self,
        (start, end): (OffsetDateTime, OffsetDateTime),
        observed: bool,
        wait: Duration,
    ) -> Cached<Vec<(String, f64)>> {
        let oracle = self.oracle.clone();
        let requests = Arc::clone(&self.oracle_requests);
        self.heat
            .get((start, end, observed), HEAT_TTL, wait, move || async move {
                // Seconds of DuckDB for the oracle, so it waits its turn like a competition's.
                let _permit = requests.acquire_owned().await?;
                let stations = HEAT_STATIONS.map(String::from);
                Ok::<_, anyhow::Error>(if observed {
                    // The oracle scores observations from the start to just before the end.
                    oracle
                        .observations(&stations, start, end - time::Duration::NANOSECOND)
                        .await?
                        .into_iter()
                        .filter_map(|station| Some((station.station_id, station.temp_high?)))
                        .collect()
                } else {
                    oracle
                        .forecast_baselines(&stations, start, end, OffsetDateTime::now_utc())
                        .await?
                        .into_iter()
                        .filter(|reading| reading.metric == Metric::TempHigh.id())
                        .filter_map(|reading| Some((reading.target, reading.baseline?)))
                        .collect()
                })
            })
            .await
    }

    fn warm_stations(&self) {
        let oracle = self.oracle.clone();
        self.stations.refresh(
            (),
            STATIONS_TTL,
            move || async move { oracle.stations().await },
        );
    }

    /// How long `competition`'s cached weather stays fresh, and how to fetch it again.
    fn weather_fetch(
        &self,
        competition: &Competition,
    ) -> (Duration, impl FnOnce() -> WeatherFetch + Send + 'static) {
        let now = OffsetDateTime::now_utc();
        let start = competition.event_submission.start_observation_date;
        let end = competition.event_submission.end_observation_date;
        let is_streak = competition.event_submission.scoring_rules().is_streak();
        let ttl = match self.weather.peek(&competition.id) {
            Some(cached) if cached.value.event.is_final() => SCORED_TTL,
            // A failure is not data: try again soon rather than show "unavailable" for long.
            Some(cached) if cached.value.forecasts_unavailable() => RETRY_AFTER,
            _ if now < start => UPCOMING_TTL,
            _ => LIVE_TTL,
        };
        let oracle = self.oracle.clone();
        let coordinator = self.coordinator.clone();
        let requests = Arc::clone(&self.oracle_requests);
        let cache = Arc::clone(&self.weather);
        let id = competition.id;
        let signing_date = competition.event_submission.signing_date;
        let stations = competition.event_submission.locations.clone();
        let metrics: Vec<&'static str> = competition
            .event_submission
            .metrics()
            .into_iter()
            .map(Metric::id)
            .collect();
        let fetch = move || -> WeatherFetch {
            Box::pin(async move {
                // The oracle answers these from DuckDB; leave it room for its own pages.
                let _permit = requests.acquire_owned().await?;
                let now = OffsetDateTime::now_utc();
                let observed = async {
                    // Streak seasons span multiple weekly rounds (often longer than the oracle's
                    // 31-day query cap) and are tracked per round via `/streak`, not season-wide
                    // observations.
                    if is_streak || now < start {
                        return Some(vec![]);
                    }
                    // The oracle scores observations from the start to just before the end.
                    match oracle
                        .observations(&stations, start, end - time::Duration::NANOSECOND)
                        .await
                    {
                        Ok(observations) => Some(observations),
                        Err(e) => {
                            warn!("Observations for competition {id}: {e:#}");
                            None
                        }
                    }
                };
                let (event, observations) = tokio::join!(oracle.event_readings(id), observed);
                let event = event?;
                if let Some(coordinator) = &coordinator {
                    if let Err(err) = coordinator
                        .record_oracle_snapshot(
                            id,
                            signing_date,
                            end,
                            stations.clone(),
                            metrics.clone(),
                            event.clone(),
                            now,
                        )
                        .await
                    {
                        warn!("Oracle snapshot for competition {id}: {err}");
                    }
                }
                let cached = cache.peek(&id);
                // A successful event read must not erase more recent weather when only the
                // observations endpoint fails. Its report time continues to expose its age.
                let observations = observations.or_else(|| {
                    cached
                        .as_ref()
                        .and_then(|cached| cached.value.observations.clone())
                });
                // A Streak season is picked one round at a time, on that round's own day and
                // frozen lines. The round last read stands in while the oracle can't be reached.
                let season = match (&coordinator, is_streak) {
                    (Some(coordinator), true) => Some(coordinator.get_streak_rounds(id).await),
                    _ => None,
                };
                let rounds_failed = matches!(season, Some(Err(_)));
                let round = match season {
                    Some(Ok(season)) => PickRound::of(&season),
                    Some(Err(e)) => {
                        warn!("Streak rounds for competition {id}: {e}");
                        cached
                            .as_ref()
                            .and_then(|cached| cached.value.round.clone())
                    }
                    None => None,
                };
                // Until the oracle stores readings for the event, compute its forecasts the way
                // it will. A Streak season's are its round's: the event's readings are the last
                // observed round's, and a whole season is longer than the oracle answers for.
                // The query takes seconds, so keep the result a while, empty or not.
                let window = match &round {
                    Some(round) => Some((round.start, round.end)),
                    None if is_streak || !event.readings.is_empty() => None,
                    None => Some((start, end)),
                };
                let early_forecasts = match window {
                    None if rounds_failed => EarlyForecastsState::Unavailable,
                    None if is_streak => EarlyForecastsState::NotApplicable,
                    None => EarlyForecastsState::Unavailable,
                    Some((from, to)) => {
                        let kept = cached.and_then(|cached| match &cached.value.early_forecasts {
                            EarlyForecastsState::Ready(early) if early.start == from => {
                                Some(early.clone())
                            }
                            _ => None,
                        });
                        match kept {
                            Some(kept) if !kept.due(from, now) => EarlyForecastsState::Ready(kept),
                            kept => match oracle.forecast_baselines(&stations, from, to, now).await
                            {
                                Ok(readings) => EarlyForecastsState::Ready(EarlyForecasts {
                                    readings,
                                    computed_at: now,
                                    start: from,
                                }),
                                Err(e) => {
                                    warn!("Forecasts for competition {id}: {e:#}");
                                    kept.map_or(
                                        EarlyForecastsState::Unavailable,
                                        EarlyForecastsState::Ready,
                                    )
                                }
                            },
                        }
                    }
                };
                Ok::<_, anyhow::Error>(CompetitionWeather {
                    event,
                    observations,
                    early_forecasts,
                    round,
                })
            })
        };
        (ttl, fetch)
    }
}

/// The leaderboard from what is stored and what the oracle said. Pure, for tests.
pub fn build(
    competition: &Competition,
    entries: &[UserEntry],
    weather: &Cached<CompetitionWeather>,
    players: &HashMap<String, Player>,
    now: OffsetDateTime,
) -> Leaderboard {
    let start = competition.event_submission.start_observation_date;
    let end = competition.event_submission.end_observation_date;
    let hours_total = (end - start).as_seconds_f64() / 3600.0;
    let rules = competition.event_submission.scoring_rules();
    let weather_value = weather.value();
    let scored = weather_value.is_some_and(|weather| weather.event.is_final());
    // The phase says what the rows show: Scored only with the oracle's attested scores.
    let phase = match phase_of(competition, now) {
        Phase::AwaitingResult if scored => Phase::Scored,
        // The coordinator has the attestation, but the cached weather predates it.
        Phase::Scored if !scored => Phase::AwaitingResult,
        phase => phase,
    };
    let window = if scored {
        Window::Scored
    } else if now >= end {
        Window::Closed
    } else {
        Window::Open
    };

    let mut entries: Vec<&UserEntry> = entries.iter().collect();
    entries.sort_by_key(|entry| entry.entry_submission.id);

    let mut picks: Vec<Vec<PickProgress>> = entries
        .iter()
        .map(|entry| {
            if now < start {
                return vec![];
            }
            entry_picks(entry, rules, weather_value, window, start, end, hours_total)
        })
        .collect();

    let scores: Vec<u64> = match weather_value.filter(|_| scored) {
        Some(weather) => entries
            .iter()
            .map(|entry| {
                weather
                    .event
                    .scores
                    .get(&entry.entry_submission.id)
                    .copied()
                    .unwrap_or(0)
            })
            .collect(),
        None if rules == ScoringRules::ShowdownAdjusted
            && !weather_value.is_some_and(|weather| {
                let metrics = competition.event_submission.metrics();
                competition
                    .event_submission
                    .locations
                    .iter()
                    .filter(|station| {
                        metrics.iter().all(|&metric| {
                            weather
                                .forecast(station, metric)
                                .is_some_and(f64::is_finite)
                                && weather
                                    .observed(station, metric)
                                    .is_some_and(f64::is_finite)
                        })
                    })
                    .count()
                    >= 4
            }) =>
        {
            vec![0; entries.len()]
        }
        None => picks
            .iter()
            .map(|picks| {
                let earned: u64 = picks.iter().map(|pick| pick.points).sum();
                if rules != ScoringRules::ShowdownAdjusted {
                    return earned;
                }
                let available = picks.iter().filter(|p| {
                    p.observed.is_some_and(f64::is_finite) && p.forecast.is_some_and(f64::is_finite)
                });
                let count = available.clone().count();
                if !(3..=9).contains(&count) {
                    return 0;
                }
                let weight = count as u64 + u64::from(available.clone().any(|p| p.captain));
                earned * (2520 / weight)
            })
            .collect(),
    };
    let standings = progress::standings(&scores);
    let keyed: Vec<(u64, Uuid)> = entries
        .iter()
        .zip(&scores)
        .map(|(entry, &score)| (score, entry.entry_submission.id))
        .collect();

    let rows: Vec<LeaderboardRow> = progress::payout_order(&keyed)
        .into_iter()
        .map(|index| {
            let entry = entries[index];
            LeaderboardRow {
                entry_id: entry.id,
                player: players
                    .get(&entry.pubkey)
                    .cloned()
                    .unwrap_or_else(|| Player {
                        name: entry.pubkey.chars().take(8).collect(),
                        pubkey: entry.pubkey.clone(),
                        avatar: None,
                    }),
                standing: standings[index],
                picks: std::mem::take(&mut picks[index]),
            }
        })
        .collect();

    let observed_until = weather_value
        .and_then(|weather| weather.observations.as_ref())
        .and_then(|observations| {
            observations
                .iter()
                .filter_map(|observation| observation.latest_report)
                .max()
        });
    Leaderboard {
        phase,
        provisional: !scored,
        rows,
        weather_fetched_at: weather.latest.as_ref().map(|weather| weather.fetched_at),
        refreshing: weather.refreshing,
        observed_until,
        settlement_blocked: weather_value
            .is_some_and(|weather| weather.event.settlement_block.is_some()),
    }
}

/// Where the observation window is, for a pick's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    Open,
    /// Closed, and the oracle has not attested the result yet.
    Closed,
    /// The oracle has attested the result.
    Scored,
}

/// An entry's picks against `weather`, in the entry's order.
fn entry_picks(
    entry: &UserEntry,
    rules: ScoringRules,
    weather: Option<&CompetitionWeather>,
    window: Window,
    start: OffsetDateTime,
    end: OffsetDateTime,
    hours_total: f64,
) -> Vec<PickProgress> {
    let captain_ref = entry.entry_submission.captain.as_ref();
    entry
        .entry_submission
        .expected_observations
        .iter()
        .flat_map(|choice| {
            choice
                .all_picks()
                .filter_map(|(metric, pick)| Some((metric, pick?)))
                .map(|(metric, pick)| {
                    let captain = captain_ref.is_some_and(|cap| {
                        cap.target == choice.stations && cap.metric == metric.id()
                    });
                    pick_progress(
                        &choice.stations,
                        metric,
                        pick,
                        captain,
                        rules,
                        weather,
                        window,
                        start,
                        end,
                        hours_total,
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn pick_progress(
    station: &str,
    metric: Metric,
    pick: &ValueOptions,
    captain: bool,
    rules: ScoringRules,
    weather: Option<&CompetitionWeather>,
    window: Window,
    start: OffsetDateTime,
    end: OffsetDateTime,
    hours_total: f64,
) -> PickProgress {
    let forecast = weather.and_then(|weather| weather.forecast(station, metric));
    let observed = weather.and_then(|weather| weather.observed(station, metric));
    let rule = match rules {
        ScoringRules::Fixed => Some(Rule::Fixed),
        ScoringRules::Lines
        | ScoringRules::Showdown
        | ScoringRules::ShowdownAdjusted
        | ScoringRules::Streak => weather.and_then(|weather| weather.rule(rules, station, metric)),
    };
    let points = progress::scored_points(rules, pick, metric, rule, forecast, observed, captain);
    let state = match window {
        Window::Scored
            if rules == ScoringRules::ShowdownAdjusted
                && (forecast.is_none() || observed.is_none()) =>
        {
            PickState::Void
        }
        Window::Scored => PickState::Final,
        Window::Closed => PickState::AwaitingResult,
        Window::Open => progress::pick_state(pick, metric, rule, forecast, observed),
    };
    let latest_report = weather
        .and_then(|weather| weather.station(station))
        .and_then(|observations| observations.latest_report)
        .filter(|report| *report >= start);
    let hours_covered = latest_report
        .map(|report| (report.min(end) - start).as_seconds_f64() / 3600.0)
        .unwrap_or(0.0)
        .clamp(0.0, hours_total.max(0.0));
    PickProgress {
        station_id: station.to_owned(),
        metric,
        pick: pick.clone(),
        captain,
        rules,
        rule,
        forecast,
        observed,
        state,
        points,
        hit: points > 0,
        hours_covered,
        hours_total,
    }
}

#[cfg(test)]
mod tests;
