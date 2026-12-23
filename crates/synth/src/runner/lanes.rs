//! Lanes: streams of competitions that run side by side, like the games real players find.
//!
//! Each lane starts a run on its own cadence and does not wait for its earlier runs, so its
//! competitions overlap: one taking entries while others are observed, signed and paid out. A
//! lane with an hourly cadence and an hour-long entry window always has a competition open. A lane
//! aligned to the UTC halves times its runs so entries close at 00:00 and 12:00 UTC, the only
//! starts the oracle takes for a 12-hour window.
//!
//! A restart does not start a lane over: a lane whose resumed run still takes entries starts its
//! next run when it would have without the restart (see [`carry_on`]).

use rand::seq::IndexedRandom;
use serde::Deserialize;
use time::{Duration, OffsetDateTime, Time};

use super::resume::Resumed;
use crate::scenarios::{
    queued::{QUEUED_ONE_POOL, QUEUED_STREAK},
    Backfill, Fill, ScenarioConfig,
};

/// When a lane's runs close their entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    /// `entry_window_secs` after each run starts, a run every `interval_secs`.
    #[default]
    Interval,
    /// At 00:00 and 12:00 UTC: a run starts `entry_window_secs` before each.
    UtcHalf,
    /// At 00:00, 06:00, 12:00, and 18:00 UTC: a run starts `entry_window_secs` before each.
    UtcSixHour,
    /// Daily at 06:00 UTC (NOAA ClimateDay boundary for measured snowfall): a run starts
    /// `entry_window_secs` before each.
    ClimateDay,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneConfig {
    pub name: String,
    /// Between the starts of two runs. Unused by a lane aligned to the UTC halves.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    #[serde(default)]
    pub align: Align,
    /// The scenarios its runs take turns at.
    pub scenarios: Vec<String>,
    /// The observation windows its runs take turns at, once through the scenarios each; the
    /// defaults' otherwise. 24 hours or more, or 12 hours in a lane aligned to the UTC halves.
    #[serde(default)]
    pub observation_windows_secs: Option<Vec<u64>>,
    /// Instead of the defaults'.
    #[serde(default)]
    pub entry_window_secs: Option<u64>,
    /// The stations its competitions draw from; the defaults' otherwise.
    #[serde(default)]
    pub stations: Option<Vec<String>>,
    /// How many of `stations` each competition takes, drawn per run; all of them otherwise.
    #[serde(default)]
    pub stations_per_run: Option<usize>,
    /// How eligible stations are ranked; weather selection is the default.
    #[serde(default)]
    pub picker: Option<crate::picker::PickerConfig>,
    /// Set false to put a stress run's competitions on the oracle's public list. Every other
    /// scenario's competitions stay unlisted.
    #[serde(default)]
    pub unlisted: Option<bool>,
    /// How the lane's stress runs push their competition; the defaults otherwise.
    #[serde(default)]
    pub stress: Option<crate::scenarios::stress::StressSettings>,
    /// How its runs fill their competitions: every drawn player enters, or the competition stays
    /// open to anyone and synth fills it late with the players it still needs.
    #[serde(default)]
    pub fill: Fill,
    /// When backfilling: drawn players who enter over the window, so the page is not empty.
    #[serde(default = "default_early_players")]
    pub early_players: usize,
    /// When backfilling: how long before entries close synth enters the players still needed.
    #[serde(default = "default_backfill_before_close_secs")]
    pub backfill_before_close_secs: u64,
    /// When backfilling: players above the competition's minimum synth makes sure of.
    #[serde(default = "default_backfill_margin")]
    pub backfill_margin: u64,
    /// Picks each entry makes, instead of the defaults'; at most every station and metric the
    /// window scores, which is what an unset value takes.
    #[serde(default)]
    pub picks_per_entry: Option<usize>,
    /// The most entries its queued runs take, instead of the scenario's own: for
    /// `queued_one_pool`, its pool's seats.
    #[serde(default)]
    pub max_entries: Option<u32>,
    /// The places its queued runs' pools of ten or more pay, instead of the scenario's own (one).
    #[serde(default)]
    pub places: Option<u32>,
    /// Weather metrics scored by this lane's competitions (`None` uses the window shape's
    /// default metrics).
    #[serde(default)]
    pub scoring_fields: Option<Vec<String>>,
    /// Signing delay override after window end, in seconds (e.g., 7200 for MRMS precip,
    /// 21600 for ClimateDay snowfall).
    #[serde(default)]
    pub signing_delay_secs: Option<u64>,
    /// Multi-round schedule and elimination settings for Streak scenarios (`queued_streak` /
    /// `streak_lifecycle`) run on this lane.
    #[serde(default)]
    pub streak: Option<crate::client::competitions::StreakConfig>,
}

fn default_interval_secs() -> u64 {
    3600
}

fn default_early_players() -> usize {
    1
}

fn default_backfill_before_close_secs() -> u64 {
    1800
}

fn default_backfill_margin() -> u64 {
    1
}

const SIX_HOURS: u64 = 21_600;
const HALF_DAY: u64 = 43_200;
const DAY: u64 = 86_400;

impl LaneConfig {
    /// Check the lane against the oracle's windows and `base`, the defaults its runs start from.
    pub fn validate(&self, base: &ScenarioConfig) -> anyhow::Result<()> {
        let name = &self.name;
        anyhow::ensure!(
            self.interval_secs > 0,
            "lane {name}: interval_secs must be positive"
        );
        anyhow::ensure!(
            !self.scenarios.is_empty()
                && self
                    .scenarios
                    .iter()
                    .all(|scenario| super::schedulable(scenario)),
            "lane {name}: scenarios must name supported scenarios"
        );
        let windows = self.windows(base);
        anyhow::ensure!(
            !windows.is_empty(),
            "lane {name}: needs an observation window"
        );
        for window in windows {
            let fits = matches!(
                (window, self.align),
                (DAY..=604_800, _) | (HALF_DAY, Align::UtcHalf)
            );
            anyhow::ensure!(
                fits,
                "lane {name}: an observation window of {window} s is not one the oracle attests \
                 (24 hours to 7 days, or 12 hours in a lane aligned to the UTC halves)"
            );
        }
        let stations = self.configured_stations(base);
        anyhow::ensure!(!stations.is_empty(), "lane {name}: needs stations");
        if let Some(count) = self.stations_per_run {
            anyhow::ensure!(
                (1..=stations.len()).contains(&count),
                "lane {name}: stations_per_run must be 1 to the {} stations",
                stations.len()
            );
        }
        if let Some(picker) = &self.picker {
            if picker.mode.recommends() {
                anyhow::ensure!(self.align == Align::ClimateDay && self.windows(base).iter().all(|w| *w == DAY)
                    && self.scoring_fields.is_none() && base.scoring_fields.is_none()
                    && self.streak.is_none() && base.streak.is_none()
                    && self.scenarios.iter().all(|s| matches!(s.as_str(), QUEUED_ONE_POOL | "full_lifecycle")),
                    "lane {name}: recommended requires a 24-hour climate_day full_lifecycle or queued_one_pool without scoring_fields or streak");
                let count = self.stations_per_run.unwrap_or(stations.len());
                if picker.mode == crate::picker::Mode::Regional {
                    anyhow::ensure!(count >= 3 && picker.cluster_km >= 30. && picker.storm.enabled,
                        "lane {name}: regional selection needs three or more stations, cluster_km >= 30 and storm protection");
                }
                anyhow::ensure!(count <= crate::picker::oracle::COMPATIBILITY_BATCH
                    && self.picks_per_entry.or(base.picks_per_entry).is_none_or(|p| p <= 2*count),
                    "lane {name}: recommended supports one compatibility batch and must allow a temperatures-only competition");
            }
            picker
                .validate()
                .map_err(|error| anyhow::anyhow!("lane {name}: {error:#}"))?;
        }
        anyhow::ensure!(
            self.picks_per_entry != Some(0),
            "lane {name}: picks_per_entry must be at least 1"
        );
        let entry_window = self.entry_window_secs.unwrap_or(base.entry_window_secs);
        base.entry_timing
            .validate(entry_window)
            .map_err(|error| anyhow::anyhow!("lane {name}: {error:#}"))?;
        let stress = crate::scenarios::stress::STRESS_FULL_POOL;
        if self.scenarios.iter().any(|scenario| scenario == stress) {
            self.stress
                .clone()
                .unwrap_or_default()
                .validate(entry_window)
                .map_err(|error| anyhow::anyhow!("lane {name}: {error:#}"))?;
        }
        anyhow::ensure!(
            self.unlisted != Some(false)
                || self.scenarios.iter().all(|scenario| scenario == stress),
            "lane {name}: only {stress} runs can list their competitions; set unlisted = false \
             on a lane of those alone"
        );
        match self.align {
            Align::Interval => {}
            Align::UtcHalf => {
                anyhow::ensure!(
                    entry_window < HALF_DAY,
                    "lane {name}: the entry window must be shorter than the 12 hours between runs"
                );
            }
            Align::UtcSixHour => {
                anyhow::ensure!(
                    entry_window < SIX_HOURS,
                    "lane {name}: the entry window must be shorter than the 6 hours between runs"
                );
            }
            Align::ClimateDay => {
                anyhow::ensure!(
                    entry_window < DAY,
                    "lane {name}: the entry window must be shorter than the 24 hours between ClimateDay runs"
                );
            }
        }
        if let Some(fields) = &self.scoring_fields {
            anyhow::ensure!(
                !fields.is_empty(),
                "lane {name}: scoring_fields must not be empty when set"
            );
            let mut has_mrms = false;
            let mut has_snow = false;
            let mut has_phase = false;
            for field in fields {
                let metric =
                    coordinator_core::leaderboard::Metric::from_id(field).ok_or_else(|| {
                        anyhow::anyhow!("lane {name}: unknown scoring field {field:?}")
                    })?;
                match metric {
                    coordinator_core::leaderboard::Metric::PrecipAmt
                    | coordinator_core::leaderboard::Metric::RainAmt
                    | coordinator_core::leaderboard::Metric::MixAmt => has_mrms = true,
                    coordinator_core::leaderboard::Metric::SnowAmt => has_snow = true,
                    coordinator_core::leaderboard::Metric::PrecipPhase => {
                        has_mrms = true;
                        has_phase = true;
                    }
                    _ => {}
                }
            }
            let effective_signing_delay =
                self.signing_delay_secs.unwrap_or(base.signing_delay_secs);
            if has_phase
                && self.scenarios.iter().any(|s| {
                    s == QUEUED_STREAK || s == crate::scenarios::user_behavior::STREAK_LIFECYCLE
                })
            {
                anyhow::bail!(
                    "lane {name}: precip_phase is categorical and cannot be used with Streak scenarios"
                );
            }
            if has_mrms {
                anyhow::ensure!(
                    matches!(
                        self.align,
                        Align::UtcHalf | Align::UtcSixHour | Align::ClimateDay
                    ),
                    "lane {name}: precipitation/phase metrics require 6h-aligned UTC boundaries (utc_half, utc_six_hour, or climate_day)"
                );
                anyhow::ensure!(
                    effective_signing_delay >= 2 * 3600,
                    "lane {name}: precipitation/phase metrics require signing_delay_secs >= 7200"
                );
            }
            if has_snow {
                anyhow::ensure!(
                    self.align == Align::ClimateDay,
                    "lane {name}: snow_amt requires align = \"climate_day\" (06:00 UTC)"
                );
                anyhow::ensure!(
                    self.windows(base).iter().all(|w| *w >= DAY && w % DAY == 0),
                    "lane {name}: snow_amt requires 24-hour multiple observation windows"
                );
                anyhow::ensure!(
                    effective_signing_delay >= 6 * 3600,
                    "lane {name}: snow_amt requires signing_delay_secs >= 21600 (6 hours)"
                );
            }
        }
        if let Some(streak) = &self.streak {
            streak
                .validate()
                .map_err(|error| anyhow::anyhow!("lane {name}: {error:#}"))?;
        }
        if let Some(backfill) = self.backfill() {
            // A single competition that is not full when entries close is cancelled; a queue
            // forms a pool of whoever entered, if they are enough.
            anyhow::ensure!(
                self.scenarios
                    .iter()
                    .all(|scenario| scenario == QUEUED_ONE_POOL || scenario == QUEUED_STREAK),
                "lane {name}: a backfilled lane runs only {QUEUED_ONE_POOL} or {QUEUED_STREAK}, \
                 whose queue starts with whoever entered; a single competition that is not full \
                 when entries close is cancelled"
            );
            backfill
                .validate(&base.entry_timing, entry_window)
                .map_err(|error| anyhow::anyhow!("lane {name}: {error:#}"))?;
        }
        Ok(())
    }

    /// The stations the lane lists, or the defaults'.
    pub fn configured_stations<'a>(&'a self, base: &'a ScenarioConfig) -> &'a [String] {
        self.stations.as_ref().unwrap_or(&base.stations)
    }

    /// How its runs backfill, if they do.
    pub fn backfill(&self) -> Option<Backfill> {
        (self.fill == Fill::Backfill).then_some(Backfill {
            early_players: self.early_players,
            before_close_secs: self.backfill_before_close_secs,
            margin: self.backfill_margin,
        })
    }

    fn windows(&self, base: &ScenarioConfig) -> Vec<u64> {
        self.observation_windows_secs
            .clone()
            .unwrap_or_else(|| base.observation_window_choices.clone())
    }

    /// When the lane's next run after `after` starts, and for an aligned lane when its entries
    /// close.
    pub fn next_start(
        &self,
        base: &ScenarioConfig,
        after: OffsetDateTime,
    ) -> (OffsetDateTime, Option<OffsetDateTime>) {
        match self.align {
            Align::Interval => (after, None),
            Align::UtcHalf => {
                let entry_window = Duration::seconds(
                    self.entry_window_secs.unwrap_or(base.entry_window_secs) as i64,
                );
                let close = next_half(after + entry_window);
                (close - entry_window, Some(close))
            }
            Align::UtcSixHour => {
                let entry_window = Duration::seconds(
                    self.entry_window_secs.unwrap_or(base.entry_window_secs) as i64,
                );
                let close = next_six_hour(after + entry_window);
                (close - entry_window, Some(close))
            }
            Align::ClimateDay => {
                let entry_window = Duration::seconds(
                    self.entry_window_secs.unwrap_or(base.entry_window_secs) as i64,
                );
                let close = next_climate_day(after + entry_window);
                (close - entry_window, Some(close))
            }
        }
    }

    /// The plan for the lane's `cycle`th run, whose entries close at `close` if it is aligned.
    pub fn run_config(
        &self,
        base: &ScenarioConfig,
        cycle: usize,
        close: Option<OffsetDateTime>,
    ) -> (String, ScenarioConfig) {
        let scenario = self.scenarios[cycle % self.scenarios.len()].clone();
        let windows = self.windows(base);
        let mut config = base.clone();
        config.observation_window_choices.clear();
        config.observation_window_secs = windows[(cycle / self.scenarios.len()) % windows.len()];
        config.seed = base.seed.map(|seed| seed.wrapping_add(cycle as u64));
        config.competition_id = None;
        config.observation_start = close;
        config.listed = self.unlisted == Some(false);
        config.stress = self.stress.clone();
        if let Some(entry_window) = self.entry_window_secs {
            config.entry_window_secs = entry_window;
        }
        if self.picks_per_entry.is_some() {
            config.picks_per_entry = self.picks_per_entry;
        }
        let stations = self.stations.as_ref().unwrap_or(&base.stations);
        config.stations = match self.stations_per_run {
            Some(count) => stations
                .choose_multiple(&mut rand::rng(), count)
                .cloned()
                .collect(),
            None => stations.clone(),
        };
        config.backfill = self.backfill();
        if config.backfill.is_some() {
            // The default competition's one pool of 20 seats, which takes anyone who comes until
            // it is full.
            config.max_pool_players = None;
        }
        if self.max_entries.is_some() {
            config.queue_max_entries = self.max_entries;
        }
        if self.places.is_some() {
            config.places = self.places;
        }
        if self.scoring_fields.is_some() {
            config.scoring_fields = self.scoring_fields.clone();
        }
        if let Some(signing_delay_secs) = self.signing_delay_secs {
            config.signing_delay_secs = signing_delay_secs;
        }
        if self.streak.is_some() {
            config.streak = self.streak;
        }
        (scenario, config)
    }

    /// What the lane's next start is found from after a run it started at `at`, closing entries
    /// at `close` if it is aligned.
    pub fn after_run(&self, at: OffsetDateTime, close: Option<OffsetDateTime>) -> OffsetDateTime {
        match close {
            // The next aligned boundary after this one.
            Some(close) => close + Duration::seconds(1) - (close - at),
            None => at + Duration::seconds(self.interval_secs as i64),
        }
    }

    /// Whether the lane plans its runs of `scenario` as `plan` was planned: for a run saved
    /// before runs carried the lane that started them.
    fn could_have_planned(
        &self,
        base: &ScenarioConfig,
        scenario: &str,
        plan: &ScenarioConfig,
    ) -> bool {
        self.scenarios.iter().any(|ours| ours == scenario)
            && plan.entry_window_secs == self.entry_window_secs.unwrap_or(base.entry_window_secs)
            && self.windows(base).contains(&plan.observation_window_secs)
            && plan.observation_start.is_some() == (self.align != Align::Interval)
            && plan.listed == (self.unlisted == Some(false))
            && plan.backfill == self.backfill()
            && self
                .max_entries
                .is_none_or(|max| plan.queue_max_entries == Some(max))
            && self.places.is_none_or(|places| plan.places == Some(places))
    }
}

/// Where a lane's schedule goes on after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarryOn {
    /// What its next start is found from, as if synth had not restarted.
    pub after: OffsetDateTime,
    /// Its next run's cycle.
    pub cycle: usize,
    /// When the resumed run it goes on from stops taking entries.
    pub entries_close: OffsetDateTime,
}

/// Where each of `lanes` goes on after a restart at `now` that resumed `resumed`. A lane with a
/// resumed run still taking entries starts no run now: its next one starts when it would have
/// without the restart, after the latest of them. A lane without one starts as it always has.
/// A run planned before runs carried their lane counts for the one lane that plans runs like
/// it.
pub fn carry_on(
    lanes: &[LaneConfig],
    base: &ScenarioConfig,
    resumed: &[Resumed],
    now: OffsetDateTime,
) -> Vec<Option<CarryOn>> {
    lanes
        .iter()
        .map(|lane| {
            resumed
                .iter()
                .filter(|run| run.created && run.entries_close() > now)
                .filter_map(|run| {
                    let (at, cycle) = match &run.plan.lane {
                        Some(mark) if mark.lane == lane.name => {
                            (mark.at, mark.cycle.wrapping_add(1))
                        }
                        Some(_) => return None,
                        None => {
                            let mut planners = lanes.iter().filter(|other| {
                                other.could_have_planned(base, &run.scenario, &run.plan)
                            });
                            match (planners.next(), planners.next()) {
                                (Some(only), None) if std::ptr::eq(only, lane) => {
                                    (run.started_at, 0)
                                }
                                _ => return None,
                            }
                        }
                    };
                    Some(CarryOn {
                        after: lane.after_run(at, run.plan.observation_start),
                        cycle,
                        entries_close: run.entries_close(),
                    })
                })
                .max_by_key(|carry| carry.after)
        })
        .collect()
}

/// Between the first runs of two lanes after synth starts. Lanes started together sent the
/// oracle more requests at once than it takes.
pub const LANE_STAGGER: std::time::Duration = std::time::Duration::from_secs(45);

/// How long the `index`th lane waits after synth starts before its first run.
pub fn start_offset(index: usize) -> std::time::Duration {
    LANE_STAGGER * index as u32
}

/// Tries a lane makes again at a run that created no competition.
pub const START_RETRIES: u32 = 3;
/// Between those tries.
pub const START_RETRY: Duration = Duration::minutes(5);

/// When a lane tries again at a run that created no competition, after `failed` tries at it
/// failed, at `now`: None once it has tried [`START_RETRIES`] more times, or for a run whose
/// entries close at `close`, when trying again would leave less than half its entry window of
/// `entry_window_secs` to enter.
pub fn retry_start(
    failed: u32,
    now: OffsetDateTime,
    close: Option<OffsetDateTime>,
    entry_window_secs: u64,
) -> Option<OffsetDateTime> {
    let at = now + START_RETRY;
    let half_window = Duration::seconds((entry_window_secs / 2) as i64);
    (failed <= START_RETRIES && close.is_none_or(|close| close - at >= half_window)).then_some(at)
}

/// The first 00:00 or 12:00 UTC at or after `at`.
pub fn next_half(at: OffsetDateTime) -> OffsetDateTime {
    let at = at.to_offset(time::UtcOffset::UTC);
    let midnight = at.replace_time(Time::MIDNIGHT);
    [
        midnight,
        midnight + Duration::hours(12),
        midnight + Duration::DAY,
    ]
    .into_iter()
    .find(|half| *half >= at)
    .expect("the next midnight is later")
}

/// The first 00:00, 06:00, 12:00, or 18:00 UTC at or after `at`.
pub fn next_six_hour(at: OffsetDateTime) -> OffsetDateTime {
    let at = at.to_offset(time::UtcOffset::UTC);
    let midnight = at.replace_time(Time::MIDNIGHT);
    [
        midnight,
        midnight + Duration::hours(6),
        midnight + Duration::hours(12),
        midnight + Duration::hours(18),
        midnight + Duration::DAY,
    ]
    .into_iter()
    .find(|boundary| *boundary >= at)
    .expect("the next midnight is later")
}

/// The first 06:00 UTC (NOAA ClimateDay boundary) at or after `at`.
pub fn next_climate_day(at: OffsetDateTime) -> OffsetDateTime {
    let at = at.to_offset(time::UtcOffset::UTC);
    let today_six = at.replace_time(Time::MIDNIGHT) + Duration::hours(6);
    if today_six >= at {
        today_six
    } else {
        today_six + Duration::DAY
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenarios::WindowShape;
    use time::macros::datetime;

    fn lane(align: Align, windows: &[u64]) -> LaneConfig {
        LaneConfig {
            name: "test".into(),
            interval_secs: 3600,
            align,
            scenarios: vec!["full_lifecycle".into(), "queued_one_pool".into()],
            observation_windows_secs: Some(windows.to_vec()),
            entry_window_secs: Some(3600),
            stations: Some(vec![
                "KDEN".into(),
                "KJFK".into(),
                "KORD".into(),
                "KSEA".into(),
            ]),
            stations_per_run: Some(2),
            picker: None,
            unlisted: None,
            stress: None,
            fill: Fill::Immediate,
            early_players: 1,
            backfill_before_close_secs: 1800,
            backfill_margin: 1,
            picks_per_entry: None,
            max_entries: None,
            places: None,
            scoring_fields: None,
            signing_delay_secs: None,
            streak: None,
        }
    }

    #[test]
    fn halves_are_the_next_midnight_or_noon_utc() {
        assert_eq!(
            next_half(datetime!(2026-09-28 11:00:01 UTC)),
            datetime!(2026-09-28 12:00 UTC)
        );
        assert_eq!(
            next_half(datetime!(2026-09-28 12:00 UTC)),
            datetime!(2026-09-28 12:00 UTC)
        );
        assert_eq!(
            next_half(datetime!(2026-09-28 18:30 UTC)),
            datetime!(2026-09-29 00:00 UTC)
        );
        // In another offset, the same instant.
        assert_eq!(
            next_half(datetime!(2026-09-28 07:30 -4)),
            datetime!(2026-09-28 12:00 UTC)
        );
    }

    #[test]
    fn an_aligned_lane_closes_entries_on_the_half_with_the_windows_metrics() {
        let base = ScenarioConfig::default();
        let lane = lane(Align::UtcHalf, &[HALF_DAY, DAY]);
        lane.validate(&base).unwrap();
        // At 10:30 the next close an hour's entries can reach is noon; the run starts at 11:00.
        let (start, close) = lane.next_start(&base, datetime!(2026-09-28 10:30 UTC));
        assert_eq!(start, datetime!(2026-09-28 11:00 UTC));
        assert_eq!(close, Some(datetime!(2026-09-28 12:00 UTC)));
        // At 11:30 it is too late for noon.
        let (start, close) = lane.next_start(&base, datetime!(2026-09-28 11:30 UTC));
        assert_eq!(start, datetime!(2026-09-28 23:00 UTC));
        assert_eq!(close, Some(datetime!(2026-09-29 00:00 UTC)));

        let (scenario, config) = lane.run_config(&base, 0, close);
        assert_eq!(scenario, "full_lifecycle");
        assert_eq!(config.observation_window_secs, HALF_DAY);
        assert_eq!(config.window_shape(), WindowShape::Night);
        assert_eq!(config.stations.len(), 2);
        assert_eq!(config.values_per_entry(), 4, "two stations, low and wind");
        let times = config.competition_times(datetime!(2026-09-28 23:00:05 UTC));
        assert_eq!(times.start, datetime!(2026-09-29 00:00 UTC));
        assert_eq!(times.end, datetime!(2026-09-29 12:00 UTC));
        // Through the scenarios once, then the next window.
        let (scenario, config) = lane.run_config(&base, 3, Some(datetime!(2026-09-29 12:00 UTC)));
        assert_eq!(scenario, "queued_one_pool");
        assert_eq!(config.observation_window_secs, DAY);
        assert_eq!(config.window_shape(), WindowShape::FullDay);
        assert_eq!(config.values_per_entry(), 6);

        // A lane may take fewer picks; never more than the window holds, nor none.
        let mut fewer = lane.clone();
        fewer.picks_per_entry = Some(3);
        fewer.validate(&base).unwrap();
        let (_, config) = fewer.run_config(&base, 3, Some(datetime!(2026-09-29 12:00 UTC)));
        assert_eq!(config.values_per_entry(), 3);
        fewer.picks_per_entry = Some(40);
        let (_, config) = fewer.run_config(&base, 3, Some(datetime!(2026-09-29 12:00 UTC)));
        assert_eq!(config.values_per_entry(), 6);
        fewer.picks_per_entry = Some(0);
        assert!(fewer.validate(&base).is_err());
    }

    #[test]
    fn lanes_start_apart_and_retry_a_failed_start_a_few_times() {
        assert_eq!(start_offset(0), std::time::Duration::ZERO);
        assert_eq!(start_offset(2), std::time::Duration::from_secs(90));
        let now = datetime!(2026-10-03 15:42 UTC);
        // An interval lane's run takes its entries from when it is created.
        assert_eq!(retry_start(1, now, None, 7200), Some(now + START_RETRY));
        assert_eq!(
            retry_start(START_RETRIES, now, None, 7200),
            Some(now + START_RETRY)
        );
        assert_eq!(retry_start(START_RETRIES + 1, now, None, 7200), None);
        // An aligned lane's run closes entries at the half, whatever time it starts.
        let close = datetime!(2026-10-04 00:00 UTC);
        assert!(retry_start(1, datetime!(2026-10-03 23:00 UTC), Some(close), 3600).is_some());
        assert!(
            retry_start(1, datetime!(2026-10-03 23:30 UTC), Some(close), 3600).is_none(),
            "a retry at 23:35 leaves less than half the hour to enter"
        );
    }

    #[test]
    fn windows_the_oracle_cannot_attest_are_refused() {
        let base = ScenarioConfig::default();
        assert!(lane(Align::Interval, &[DAY, 3 * DAY])
            .validate(&base)
            .is_ok());
        for (align, windows) in [
            (Align::Interval, &[HALF_DAY][..]),
            (Align::UtcHalf, &[7200][..]),
            (Align::Interval, &[][..]),
            (Align::Interval, &[8 * DAY][..]),
        ] {
            assert!(lane(align, windows).validate(&base).is_err(), "{windows:?}");
        }
        let mut unknown = lane(Align::Interval, &[DAY]);
        unknown.scenarios = vec!["not_a_scenario".into()];
        assert!(unknown.validate(&base).is_err());
        let mut too_many = lane(Align::Interval, &[DAY]);
        too_many.stations_per_run = Some(5);
        assert!(too_many.validate(&base).is_err());
    }

    /// A stress lane's runs are unlisted unless it says otherwise, and only stress runs may be
    /// listed.
    #[test]
    fn only_a_stress_lane_lists_its_competitions() {
        let base = ScenarioConfig::default();
        let mut stress = lane(Align::Interval, &[DAY]);
        stress.scenarios = vec![crate::scenarios::stress::STRESS_FULL_POOL.into()];
        stress.validate(&base).unwrap();
        let (_, config) = stress.run_config(&base, 0, None);
        assert!(!config.listed);
        stress.unlisted = Some(false);
        stress.validate(&base).unwrap();
        let (scenario, config) = stress.run_config(&base, 0, None);
        assert_eq!(scenario, "stress_full_pool");
        assert!(config.listed);
        let mut mixed = lane(Align::Interval, &[DAY]);
        mixed.unlisted = Some(false);
        assert!(mixed.validate(&base).is_err());
        // The burst must fit the lane's entry window.
        stress.entry_window_secs = Some(120);
        assert!(stress.validate(&base).is_err());
    }

    /// The open lane's backfilled runs make the default competition: one pool of 20 seats that
    /// pays its winner. A lane may set its own cap and places.
    #[test]
    fn a_backfilled_lane_makes_the_default_competition() {
        use crate::scenarios::queued::QueueShape;
        let base = ScenarioConfig {
            queue_players: Some(5),
            ..Default::default()
        };
        let mut open = lane(Align::Interval, &[DAY]);
        open.scenarios = vec![QUEUED_ONE_POOL.into()];
        open.fill = Fill::Backfill;
        let (scenario, config) = open.run_config(&base, 0, None);
        let shape = QueueShape::of(&scenario, &config).unwrap().unwrap();
        assert_eq!(
            (shape.rules.max_players(), shape.max_entries, shape.places),
            (20, Some(20), 1)
        );
        open.places = Some(2);
        open.max_entries = Some(12);
        let (scenario, config) = open.run_config(&base, 0, None);
        let shape = QueueShape::of(&scenario, &config).unwrap().unwrap();
        assert_eq!((shape.max_entries, shape.places), (Some(12), 2));
    }

    /// The default competition's lane: a run every 12 hours, each taking entries for 12.
    fn open_lane() -> LaneConfig {
        let mut open = lane(Align::Interval, &[DAY]);
        open.name = "open".into();
        open.scenarios = vec![QUEUED_ONE_POOL.into()];
        open.interval_secs = HALF_DAY;
        open.entry_window_secs = Some(HALF_DAY);
        open.max_entries = Some(20);
        open.places = Some(2);
        open
    }

    /// A run of `lane`'s planned for `cycle`, started at `started`, as a restart resumes it;
    /// without a cycle, as runs were saved before they carried their lane.
    fn resumed(
        lane: &LaneConfig,
        base: &ScenarioConfig,
        started: OffsetDateTime,
        cycle: Option<usize>,
    ) -> Resumed {
        let (scenario, mut plan) = lane.run_config(base, cycle.unwrap_or(0), None);
        plan.lane = cycle.map(|cycle| crate::scenarios::LaneCycle {
            lane: lane.name.clone(),
            cycle,
            at: started - Duration::seconds(3),
        });
        Resumed {
            scenario,
            started_at: started,
            plan,
            created: true,
        }
    }

    /// After a restart, a lane whose resumed run still takes entries starts its next run when it
    /// was due, the cycle after that run's.
    #[test]
    fn a_restart_carries_a_lane_on_from_its_resumed_run_taking_entries() {
        let base = ScenarioConfig::default();
        let open = open_lane();
        open.validate(&base).unwrap();
        let lanes = [open.clone()];
        let restart = datetime!(2026-10-12 16:46:07 UTC);
        let morning = resumed(&open, &base, datetime!(2026-10-12 11:00:33 UTC), Some(5));
        let carry = carry_on(&lanes, &base, std::slice::from_ref(&morning), restart);
        assert_eq!(
            carry,
            [Some(CarryOn {
                after: datetime!(2026-10-12 23:00:30 UTC),
                cycle: 6,
                entries_close: datetime!(2026-10-12 23:00:33 UTC),
            })]
        );
        let (next, close) = open.next_start(&base, carry[0].as_ref().unwrap().after);
        assert_eq!((next, close), (datetime!(2026-10-12 23:00:30 UTC), None));

        // Of several taking entries, the latest sets the schedule.
        let evening = resumed(&open, &base, datetime!(2026-10-12 20:20:32 UTC), Some(9));
        let later = datetime!(2026-10-12 20:46 UTC);
        let carry = carry_on(&lanes, &base, &[evening, morning.clone()], later);
        assert_eq!(
            carry[0].as_ref().map(|carry| (carry.after, carry.cycle)),
            Some((datetime!(2026-10-13 08:20:29 UTC), 10))
        );

        // Once its entries have closed, or if it never made its competition, the lane starts as
        // it always has.
        let after_close = datetime!(2026-10-12 23:00:33 UTC);
        assert_eq!(
            carry_on(&lanes, &base, std::slice::from_ref(&morning), after_close),
            [None]
        );
        let mut unmade = morning.clone();
        unmade.created = false;
        assert_eq!(carry_on(&lanes, &base, &[unmade], restart), [None]);

        // Another lane's run does not hold it back.
        let mut other = open.clone();
        other.name = "other".into();
        let theirs = resumed(&other, &base, datetime!(2026-10-12 11:00:33 UTC), Some(5));
        assert_eq!(
            carry_on(&[open.clone(), other.clone()], &base, &[theirs], restart)
                .into_iter()
                .map(|carry| carry.is_some())
                .collect::<Vec<_>>(),
            [false, true]
        );
    }

    /// A run saved before runs carried their lane counts for the one lane that plans runs like
    /// it; an operator's run of the same scenario does not.
    #[test]
    fn a_run_saved_without_its_lane_counts_for_the_lane_that_plans_it() {
        let base = ScenarioConfig::default();
        let open = open_lane();
        let restart = datetime!(2026-10-12 20:20:29 UTC);
        let earlier = resumed(&open, &base, datetime!(2026-10-12 19:53:06 UTC), None);
        let carry = carry_on(
            std::slice::from_ref(&open),
            &base,
            std::slice::from_ref(&earlier),
            restart,
        );
        assert_eq!(
            carry[0].as_ref().map(|carry| (carry.after, carry.cycle)),
            Some((datetime!(2026-10-13 07:53:06 UTC), 0))
        );

        let mut manual = base.clone();
        manual.planned_scenario = Some(QUEUED_ONE_POOL.into());
        let operator = Resumed {
            scenario: QUEUED_ONE_POOL.into(),
            started_at: datetime!(2026-10-12 20:00 UTC),
            plan: manual,
            created: true,
        };
        assert_eq!(
            carry_on(std::slice::from_ref(&open), &base, &[operator], restart),
            [None]
        );

        // Two lanes that plan alike cannot tell whose it is: both start as they always have.
        let mut twin = open.clone();
        twin.name = "twin".into();
        assert_eq!(
            carry_on(&[open, twin], &base, &[earlier], restart),
            [None, None]
        );
    }

    /// An aligned lane's resumed run carries it on to the half after that run's.
    #[test]
    fn a_restart_carries_an_aligned_lane_on_to_the_next_half() {
        let base = ScenarioConfig::default();
        let aligned = lane(Align::UtcHalf, &[HALF_DAY]);
        let close = datetime!(2026-10-13 00:00 UTC);
        let (scenario, mut plan) = aligned.run_config(&base, 2, Some(close));
        plan.lane = Some(crate::scenarios::LaneCycle {
            lane: aligned.name.clone(),
            cycle: 2,
            at: datetime!(2026-10-12 23:00 UTC),
        });
        let run = Resumed {
            scenario,
            started_at: datetime!(2026-10-12 23:00:04 UTC),
            plan,
            created: true,
        };
        let carry = carry_on(
            std::slice::from_ref(&aligned),
            &base,
            &[run],
            datetime!(2026-10-12 23:30 UTC),
        );
        let carry = carry[0].clone().unwrap();
        assert_eq!((carry.cycle, carry.entries_close), (3, close));
        assert_eq!(
            aligned.next_start(&base, carry.after),
            (
                datetime!(2026-10-13 11:00 UTC),
                Some(datetime!(2026-10-13 12:00 UTC))
            )
        );
    }

    #[test]
    fn weekly_streak_lane_validates_backfills_and_computes_season_duration() {
        let streak_lane: LaneConfig = toml::from_str(
            r#"
            name = "weekly_streak"
            interval_secs = 604800
            scenarios = ["queued_streak"]
            observation_windows_secs = [86400]
            entry_window_secs = 7200
            fill = "backfill"
            early_players = 1
            backfill_before_close_secs = 1800
            backfill_margin = 1

            [streak]
            total_rounds = 12
            round_interval_secs = 604800
            observation_window_secs = 86400
            strikes_allowed = 1
            "#,
        )
        .unwrap();
        let base = ScenarioConfig::default();
        streak_lane.validate(&base).unwrap();
        let (scenario, config) = streak_lane.run_config(&base, 0, None);
        assert_eq!(scenario, QUEUED_STREAK);
        assert_eq!(config.values_per_entry(), 1);
        let now = datetime!(2026-10-12 00:00 UTC);
        let times = config.competition_times(now);
        assert_eq!((times.end - times.start).whole_seconds(), 12 * 7 * 86_400);
        assert!((times.signing - times.end).whole_seconds() >= 3 * 3600);
    }

    #[test]
    fn climate_day_and_precip_lanes_validate_and_align_to_06_utc() {
        assert_eq!(
            next_climate_day(datetime!(2026-12-17 05:59:59 UTC)),
            datetime!(2026-12-17 06:00 UTC)
        );
        assert_eq!(
            next_climate_day(datetime!(2026-12-17 06:00 UTC)),
            datetime!(2026-12-17 06:00 UTC)
        );
        assert_eq!(
            next_climate_day(datetime!(2026-12-17 06:00:01 UTC)),
            datetime!(2026-12-18 06:00 UTC)
        );
        assert_eq!(
            next_six_hour(datetime!(2026-12-17 13:15 UTC)),
            datetime!(2026-12-17 18:00 UTC)
        );

        let open_precip: LaneConfig = toml::from_str(
            r#"
            name = "open"
            align = "climate_day"
            scenarios = ["queued_one_pool"]
            observation_windows_secs = [86400]
            entry_window_secs = 43200
            signing_delay_secs = 21600
            stations_per_run = 5
            picks_per_entry = 9
            scoring_fields = ["temp_high", "temp_low", "wind_speed", "precip_amt", "snow_amt", "precip_phase"]
            stations = ["KDEN", "KJFK", "KORD", "KMSP", "KBUF"]
            "#,
        )
        .unwrap();
        let base = ScenarioConfig::default();
        open_precip.validate(&base).unwrap();
        let (start, close) = open_precip.next_start(&base, datetime!(2026-12-17 10:00 UTC));
        assert_eq!(start, datetime!(2026-12-17 18:00 UTC));
        assert_eq!(close, Some(datetime!(2026-12-18 06:00 UTC)));
        let (_, cfg) = open_precip.run_config(&base, 0, close);
        assert_eq!(cfg.values_per_entry(), 9);
        assert_eq!(cfg.signing_delay_secs, 21_600);
        assert_eq!(cfg.scoring_fields.as_ref().map(Vec::len), Some(6));

        // Streak rejects categorical precip_phase but accepts numeric precip_amt.
        let mut streak_precip: LaneConfig = toml::from_str(
            r#"
            name = "weekly_streak"
            align = "climate_day"
            scenarios = ["queued_streak"]
            observation_windows_secs = [86400]
            entry_window_secs = 7200
            signing_delay_secs = 7200
            scoring_fields = ["temp_high", "temp_low", "wind_speed", "precip_amt"]
            "#,
        )
        .unwrap();
        streak_precip.validate(&base).unwrap();
        streak_precip.scoring_fields = Some(vec!["temp_high".into(), "precip_phase".into()]);
        assert!(streak_precip.validate(&base).is_err());
    }
}
