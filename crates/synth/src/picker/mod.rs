//! Choose weather stations only from the oracle's eligible list.
//!
//! For each run of a lane with `picker.mode = "weather"`, the picker drops the stations the lane
//! used in its last few competitions, and those under or near a storm-strength forecast, scores
//! the rest on their forecast for the window, and takes the best as the leader. The others are
//! the best near the leader, in the same weather, or the best far enough from each other. The
//! pick and why are saved with the competition and shown on the run's page. If eligibility or
//! enough forecasts are unavailable, creation stops.

pub mod oracle;
mod recommendation;
pub use recommendation::Preview;
pub mod score;
pub mod store;
pub mod view;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use log::{info, warn};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::db::SynthDb;
use crate::runner::lanes::LaneConfig;
use crate::scenarios::ScenarioConfig;
use oracle::{OracleClient, StationInfo};
use score::Picked;

/// How long the oracle's station lists are reused before being asked for again.
const LIST_TTL: Duration = Duration::from_secs(600);

/// How a lane chooses its stations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Rank eligible stations from the lane's configured list.
    Fixed,
    /// The stations with the most weather in the competition's window.
    #[default]
    Weather,
    /// Select stations and shared categories on a daily scheduled lane.
    Recommended,
    /// First seek a shared regional event, then fall back to a daily recommendation.
    Regional,
}

impl Mode {
    pub fn recommends(self) -> bool {
        matches!(self, Self::Recommended | Self::Regional)
    }
}

/// Where a lane's stations are chosen from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Candidates {
    /// Every station the oracle can attest.
    #[default]
    Eligible,
    /// The lane's own stations.
    Configured,
}

/// What each part of a station's forecast counts for. Shares of their total, so they need not
/// add up to one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    /// The highest high less the lowest low.
    #[serde(default = "default_swing")]
    pub swing: f64,
    /// The strongest wind.
    #[serde(default = "default_wind")]
    pub wind: f64,
    /// The chance of precipitation and how much falls.
    #[serde(default = "default_precip")]
    pub precip: f64,
    /// Very hot, very cold, snow and ice.
    #[serde(default = "default_extremes")]
    pub extremes: f64,
}

fn default_swing() -> f64 {
    0.35
}
fn default_wind() -> f64 {
    0.25
}
fn default_precip() -> f64 {
    0.25
}
fn default_extremes() -> f64 {
    0.15
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            swing: default_swing(),
            wind: default_wind(),
            precip: default_precip(),
            extremes: default_extremes(),
        }
    }
}

impl Weights {
    pub fn total(&self) -> f64 {
        self.swing + self.wind + self.precip + self.extremes
    }
}

/// Which forecasts are storm-strength, and how far from one a station must be to be picked.
/// Stations in a landfalling storm lose power or communications and stop reporting, and a
/// competition on them cannot settle; the most weather is otherwise where the picker leads.
/// Wind alone does not mark a storm: a summit station forecast at 93 mph settled every time.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StormGuard {
    /// Set false to let the picker lead with a storm.
    #[serde(default = "default_storm_enabled")]
    pub enabled: bool,
    /// A forecast with at least this wind, mph, ...
    #[serde(default = "default_storm_wind_mph")]
    pub wind_mph: f64,
    /// ... and at least this much rain across the window, inches, is storm-strength.
    #[serde(default = "default_storm_rain_in")]
    pub rain_in: f64,
    /// Stations within this many kilometres of a storm-strength forecast are left out too.
    #[serde(default = "default_storm_radius_km")]
    pub radius_km: f64,
}

fn default_storm_enabled() -> bool {
    true
}
fn default_storm_wind_mph() -> f64 {
    45.0
}
fn default_storm_rain_in() -> f64 {
    2.0
}
fn default_storm_radius_km() -> f64 {
    300.0
}

impl Default for StormGuard {
    fn default() -> Self {
        Self {
            enabled: default_storm_enabled(),
            wind_mph: default_storm_wind_mph(),
            rain_in: default_storm_rain_in(),
            radius_km: default_storm_radius_km(),
        }
    }
}

/// A lane's `picker` table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PickerConfig {
    #[serde(default)]
    pub mode: Mode,
    /// An optional, atomically published local probability table.
    #[serde(default)]
    pub recommendation_file: Option<std::path::PathBuf>,
    /// Optional local snapshot of NWS alerts and SPC outlook areas.
    #[serde(default)]
    pub bulletin_file: Option<std::path::PathBuf>,
    #[serde(default)]
    pub candidates: Candidates,
    /// Rank a station with an IATA code, a city people recognise, above an unknown one that
    /// scores less than 10% more.
    #[serde(default = "default_prefer_known_airports")]
    pub prefer_known_airports: bool,
    /// Take the others from within this many kilometres of the leader, in the same weather; at 0,
    /// pick each on its own score, at least 300 km from every other.
    #[serde(default)]
    pub cluster_km: f64,
    /// Leave out the stations picked for the lane's last this many competitions.
    #[serde(default)]
    pub recent_runs_to_avoid: usize,
    /// The days of clean observations the oracle looks back over for its eligible stations.
    #[serde(default = "default_eligible_days")]
    pub eligible_days: u32,
    #[serde(default)]
    pub weights: Weights,
    #[serde(default)]
    pub storm: StormGuard,
}

fn default_prefer_known_airports() -> bool {
    true
}

fn default_eligible_days() -> u32 {
    3
}

impl Default for PickerConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Weather,
            recommendation_file: None,
            bulletin_file: None,
            candidates: Candidates::Eligible,
            prefer_known_airports: true,
            cluster_km: 600.0,
            recent_runs_to_avoid: 0,
            eligible_days: default_eligible_days(),
            weights: Weights::default(),
            storm: StormGuard::default(),
        }
    }
}

impl PickerConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.mode.recommends() || self.recommendation_file.is_none(),
            "recommendation_file requires recommended or regional mode"
        );
        anyhow::ensure!(
            self.mode == Mode::Regional || self.bulletin_file.is_none(),
            "bulletin_file requires regional mode"
        );
        let weights = [
            self.weights.swing,
            self.weights.wind,
            self.weights.precip,
            self.weights.extremes,
        ];
        anyhow::ensure!(
            weights
                .iter()
                .all(|weight| weight.is_finite() && *weight >= 0.0)
                && self.weights.total() > 0.0,
            "picker weights must be zero or more, and not all zero"
        );
        anyhow::ensure!(
            self.cluster_km.is_finite() && self.cluster_km >= 0.0,
            "picker cluster_km must be zero or more"
        );
        anyhow::ensure!(
            (1..=31).contains(&self.eligible_days),
            "picker eligible_days must be between 1 and 31"
        );
        let storm = &self.storm;
        anyhow::ensure!(
            storm.wind_mph.is_finite() && storm.wind_mph > 0.0,
            "picker storm wind_mph must be more than zero"
        );
        anyhow::ensure!(
            storm.rain_in.is_finite() && storm.rain_in >= 0.0,
            "picker storm rain_in must be zero or more"
        );
        anyhow::ensure!(
            storm.radius_km.is_finite() && storm.radius_km >= 0.0,
            "picker storm radius_km must be zero or more"
        );
        Ok(())
    }
}

/// A competition's stations as the picker chose them, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub lane: String,
    pub competition_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub window_start: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub window_end: OffsetDateTime,
    /// Where the candidates came from, in words.
    pub source: String,
    /// Candidates left after the recent ones were dropped.
    pub candidates: usize,
    /// Of those, the ones with a forecast for the window.
    pub scored: usize,
    /// Stations left out for being in the lane's recent competitions.
    pub avoided: Vec<String>,
    /// Of the scored, those left out for a storm-strength forecast at or near them. Empty in
    /// picks saved before the guard.
    #[serde(default)]
    pub storms: score::Storms,
    pub picked: Vec<Picked>,
    /// One line on each station picked.
    pub explanation: String,
}

impl Pick {
    pub fn stations(&self) -> Vec<String> {
        self.picked
            .iter()
            .map(|pick| pick.station_id.clone())
            .collect()
    }
}

fn needs_window_compatibility(fields: &[String]) -> bool {
    fields.iter().any(|field| {
        matches!(
            field.as_str(),
            "precip_amt" | "rain_amt" | "mix_amt" | "snow_amt" | "precip_phase"
        )
    })
}

/// Successful eligible lists are reused for at most ten minutes. Failures are never cached.
type EligibleCache = HashMap<(u32, u64), (Instant, Vec<StationInfo>)>;

pub struct Picker {
    oracle: OracleClient,
    db: SynthDb,
    eligible: Mutex<EligibleCache>,
}

impl Picker {
    pub fn new(oracle_url: &str, db: SynthDb) -> Self {
        Self {
            oracle: OracleClient::new(oracle_url),
            db,
            eligible: Mutex::new(HashMap::new()),
        }
    }

    /// Choose only eligible stations with forecasts. Missing evidence stops this run.
    pub async fn choose(
        &self,
        lane: &LaneConfig,
        base: &ScenarioConfig,
        config: &mut ScenarioConfig,
    ) -> anyhow::Result<Pick> {
        let defaults = PickerConfig::default();
        let settings = lane.picker.as_ref().unwrap_or(&defaults);
        let configured = lane.configured_stations(base);
        let count = lane.stations_per_run.unwrap_or(configured.len());
        let start = config.observation_start.unwrap_or_else(|| {
            OffsetDateTime::now_utc() + time::Duration::seconds(config.entry_window_secs as i64)
        });
        let end = start + time::Duration::seconds(config.observation_window_secs as i64);

        let recent =
            match store::recent_stations(&self.db, &lane.name, settings.recent_runs_to_avoid).await
            {
                Ok(recent) => recent,
                Err(error) => {
                    warn!(
                        "Lane {}: cannot read its recent stations: {error:#}",
                        lane.name
                    );
                    HashSet::new()
                }
            };
        let window_hours = (config.observation_window_secs / 3600).clamp(1, 24);
        // One request for the stations and their forecasts where the oracle offers it, rather
        // than one per batch of stations: lanes starting together sent the oracle more than it
        // takes at once.
        let (source, all, forecasts) = match self
            .oracle
            .eligible_forecasts(settings.eligible_days, start, end)
            .await?
        {
            Some((eligible, forecasts)) => {
                anyhow::ensure!(
                    !eligible.is_empty(),
                    "Oracle lists no eligible stations; no competition was created"
                );
                let (source, all) = narrow(settings, configured, eligible);
                (source, all, Some(forecasts))
            }
            None => {
                let (source, all) = self.candidates(settings, configured, window_hours).await?;
                (source, all, None)
            }
        };
        let now = OffsetDateTime::now_utc();
        let (all, stale): (Vec<StationInfo>, Vec<StationInfo>) =
            all.into_iter().partition(|station| {
                station.coverage.as_ref().is_some_and(|coverage| {
                    coverage.current(settings.eligible_days, window_hours, now)
                        && coverage.forecast_through >= end
                })
            });
        let (avoided, candidates): (Vec<StationInfo>, Vec<StationInfo>) = all
            .into_iter()
            .partition(|station| recent.contains(&station.station_id));
        // Stations the lane will not pick still mark a storm: one the lane used recently, and
        // one no longer current, as a station is once a storm stops its reports.
        let others: Vec<StationInfo> = if settings.storm.enabled {
            avoided.iter().chain(&stale).cloned().collect()
        } else {
            Vec::new()
        };
        let ids: Vec<String> = candidates
            .iter()
            .chain(&others)
            .map(|station| station.station_id.clone())
            .collect();
        let forecasts = match forecasts {
            Some(forecasts) => forecasts,
            None => self
                .oracle
                .forecasts(&ids, start, end)
                .await
                .unwrap_or_else(|error| {
                    warn!("Lane {}: no forecasts: {error:#}", lane.name);
                    Vec::new()
                }),
        };
        let weather = score::weather(&candidates, &forecasts);
        let scored_count = weather.len();
        let (weather, storms) = score::avoid_storms(
            weather,
            &score::weather(&others, &forecasts),
            &settings.storm,
        );
        if !storms.left_out.is_empty() {
            info!(
                "Lane {}: left out {} stations under or within {:.0} km of {} storm-strength forecasts",
                lane.name,
                storms.left_out.len(),
                storms.radius_km,
                storms.forecasts.len()
            );
        }
        // Scaled after the storms are gone, so their wind does not flatten everyone else's.
        let scored = score::scale(weather, &settings.weights);
        let ranked = score::rank(scored, settings.prefer_known_airports);
        let mut recommendation = None;
        let picked = if settings.mode.recommends() {
            lane.validate(base)?;
            anyhow::ensure!(
                config.streak.is_none()
                    && config.scoring_fields.is_none()
                    && config.observation_window_secs == 86400
                    && config.observation_start.is_some(),
                "recommendations require an aligned daily run without fixed fields"
            );
            let selection = self
                .oracle
                .recommend(settings, &ranked, &forecasts, config, count)
                .await?;
            recommendation = Some(selection.explanation);
            config.scoring_fields = Some(selection.fields);
            config.weather_name = selection.name;
            selection.picked
        } else if let Some(fields) = config
            .scoring_fields
            .as_deref()
            .filter(|fields| needs_window_compatibility(fields))
        {
            let compat_end = config.streak.map_or(end, |streak| {
                start + time::Duration::seconds(streak.observation_window_secs as i64)
            });
            let mut compatible_ranked = Vec::new();
            let mut chosen = Vec::new();
            for batch in ranked.chunks(oracle::COMPATIBILITY_BATCH) {
                let ids: Vec<String> = batch.iter().map(|s| s.station.station_id.clone()).collect();
                let ok = self
                    .oracle
                    .window_compatibility(&ids, start, compat_end, fields)
                    .await?;
                compatible_ranked.extend(
                    batch
                        .iter()
                        .filter(|s| ok.contains(&s.station.station_id))
                        .cloned(),
                );
                chosen = score::choose(&compatible_ranked, count, settings.cluster_km);
                if chosen.len() == count {
                    break;
                }
            }
            chosen
        } else {
            score::choose(&ranked, count, settings.cluster_km)
        };
        anyhow::ensure!(picked.len() == count,
            "Only {} eligible stations have forecasts{} for this window{}; need {count}. No competition was created",
            picked.len(),
            if config
                .scoring_fields
                .as_deref()
                .is_some_and(needs_window_compatibility)
            {
                " and precipitation/snow compatibility"
            } else {
                ""
            },
            if storms.left_out.is_empty() {
                String::new()
            } else {
                format!(" away from storm-strength forecasts ({} left out)", storms.left_out.len())
            });

        let pick = Pick {
            lane: lane.name.clone(),
            competition_id: *config.competition_id.get_or_insert_with(Uuid::now_v7),
            window_start: start,
            window_end: end,
            source,
            candidates: candidates.len(),
            scored: scored_count,
            avoided: avoided
                .into_iter()
                .map(|station| station.station_id)
                .collect(),
            storms,
            explanation: match recommendation {
                Some(why) => format!("{} {why}", score::explain(&picked)),
                None => score::explain(&picked),
            },
            picked,
        };
        config.stations = pick.stations();
        info!("Lane {} picked {}", lane.name, pick.explanation);
        if let Err(error) = store::record(&self.db, &pick).await {
            warn!("Lane {}: cannot save its pick: {error:#}", lane.name);
        }
        Ok(pick)
    }

    async fn candidates(
        &self,
        settings: &PickerConfig,
        configured: &[String],
        window_hours: u64,
    ) -> anyhow::Result<(String, Vec<StationInfo>)> {
        // The whole list, as the one-request answer has it: a station whose evidence lapsed
        // cannot be picked, but its forecast can still mark a storm. One must be current.
        let listed = self.listed(settings.eligible_days, window_hours).await?;
        current_stations(listed.clone(), settings.eligible_days, window_hours)?;
        Ok(narrow(settings, configured, listed))
    }

    /// Check explicit manual choices and already selected plans before recording a run.
    pub async fn validate_stations(&self, config: &ScenarioConfig) -> anyhow::Result<()> {
        let eligible = self
            .eligible(
                default_eligible_days(),
                (config.observation_window_secs / 3600).clamp(1, 24),
            )
            .await?;
        anyhow::ensure!(
            !config.stations.is_empty(),
            "Choose at least one eligible station"
        );
        let rejected: Vec<_> = config
            .stations
            .iter()
            .filter(|id| !eligible.iter().any(|s| &s.station_id == *id))
            .collect();
        anyhow::ensure!(
            rejected.is_empty(),
            "Stations are not currently eligible: {}. No competition was created",
            rejected.into_iter().cloned().collect::<Vec<_>>().join(", ")
        );
        let start = config.observation_start.unwrap_or_else(|| {
            OffsetDateTime::now_utc() + time::Duration::seconds(config.entry_window_secs as i64)
        });
        let end = start + time::Duration::seconds(config.observation_window_secs as i64);
        let forecasts = self.oracle.forecasts(&config.stations, start, end).await?;
        anyhow::ensure!(
            config
                .stations
                .iter()
                .all(|id| forecasts.iter().any(|row| &row.station_id == id)),
            "Every selected station needs a forecast for this window. No competition was created"
        );
        if let Some(fields) = config
            .scoring_fields
            .as_deref()
            .filter(|fields| needs_window_compatibility(fields))
        {
            let compat_end = config.streak.map_or(end, |streak| {
                start + time::Duration::seconds(streak.observation_window_secs as i64)
            });
            let ok = self
                .oracle
                .window_compatibility(&config.stations, start, compat_end, fields)
                .await?;
            let incompatible: Vec<_> = config
                .stations
                .iter()
                .filter(|id| !ok.contains(*id))
                .cloned()
                .collect();
            anyhow::ensure!(
                incompatible.is_empty(),
                "Stations are not compatible with {:?} for this window: {}. No competition was created",
                fields,
                incompatible.join(", ")
            );
        }
        Ok(())
    }

    pub async fn choose_default(&self, config: &mut ScenarioConfig) -> anyhow::Result<Pick> {
        let lane: LaneConfig = serde_json::from_value(serde_json::json!({
            "name": "automatic", "scenarios": ["full_lifecycle"],
            "stations_per_run": config.stations.len(),
            "observation_windows_secs": [config.observation_window_secs]
        }))?;
        self.choose(&lane, &config.clone(), config).await
    }

    async fn eligible(&self, days: u32, window_hours: u64) -> anyhow::Result<Vec<StationInfo>> {
        current_stations(self.listed(days, window_hours).await?, days, window_hours)
    }

    /// The oracle's eligible list, reused for up to [`LIST_TTL`]: stations whose coverage
    /// evidence has lapsed since are still in it.
    async fn listed(&self, days: u32, window_hours: u64) -> anyhow::Result<Vec<StationInfo>> {
        let mut cache = self.eligible.lock().await;
        if let Some((read, stations)) = cache.get(&(days, window_hours)) {
            if read.elapsed() < LIST_TTL {
                return Ok(stations.clone());
            }
        }
        // Never extend an expired success after an error, and never substitute a directory list.
        let stations = self
            .oracle
            .eligible(days, window_hours)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Oracle eligibility is unavailable; no competition was created")
            })?;
        anyhow::ensure!(
            !stations.is_empty(),
            "Oracle lists no eligible stations; no competition was created"
        );
        cache.insert((days, window_hours), (Instant::now(), stations.clone()));
        Ok(stations)
    }
}

/// Recheck timestamps even when using a locally cached eligible list.
fn current_stations(
    mut stations: Vec<StationInfo>,
    days: u32,
    hours: u64,
) -> anyhow::Result<Vec<StationInfo>> {
    let now = OffsetDateTime::now_utc();
    stations.retain(|station| {
        station
            .coverage
            .as_ref()
            .is_some_and(|coverage| coverage.current(days, hours, now))
    });
    anyhow::ensure!(
        !stations.is_empty(),
        "Oracle has no stations with current coverage evidence; no competition was created"
    );
    Ok(stations)
}

/// The eligible stations a lane draws from: all of them, or those of its own it lists.
fn narrow(
    settings: &PickerConfig,
    configured: &[String],
    eligible: Vec<StationInfo>,
) -> (String, Vec<StationInfo>) {
    let candidates =
        if settings.candidates == Candidates::Configured || settings.mode == Mode::Fixed {
            eligible
                .into_iter()
                .filter(|station| configured.contains(&station.station_id))
                .collect()
        } else {
            eligible
        };
    ("the oracle's eligible stations".into(), candidates)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::oracle::{Forecast, StationInfo};

    /// A local Oracle fixture for runner tests; exercises the real HTTP eligibility boundary.
    pub fn picker(db: crate::db::SynthDb) -> super::Picker {
        use axum::{routing::get, Json, Router};
        let app = Router::new()
            .route("/stations/eligible", get(|axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                let hours = query.get("window_hours").and_then(|h| h.parse().ok()).unwrap_or(24);
                Json(["KDEN", "KJFK", "KORD", "KSEA", "KBOS", "KATL", "KLAX"].into_iter()
                    .map(|id| { let mut s = station(id, "", (40.0, -100.0)); s.coverage = Some(coverage(hours)); s }).collect::<Vec<_>>())
            }))
            .route("/stations/forecasts", get(|| async {
                Json(["KDEN", "KJFK", "KORD", "KSEA", "KBOS", "KATL", "KLAX"].into_iter()
                    .map(|id| serde_json::json!({"station_id":id,"temp_low":30,"temp_high":70,"wind_speed":20})).collect::<Vec<_>>())
            }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        super::Picker::new(&url, db)
    }

    pub fn station(id: &str, iata: &str, at: (f64, f64)) -> StationInfo {
        StationInfo {
            station_id: id.into(),
            station_name: format!("{id} airport"),
            state: "CO".into(),
            iata_id: (!iata.is_empty()).then(|| iata.into()),
            latitude: Some(at.0),
            longitude: Some(at.1),
            coverage: Some(coverage(24)),
        }
    }

    pub fn coverage(hours: u32) -> super::oracle::Coverage {
        let now = time::OffsetDateTime::now_utc();
        super::oracle::Coverage {
            clean_days: 3,
            days_checked: 3,
            last_report: now - time::Duration::minutes(10),
            forecast_through: now + time::Duration::days(7),
            coverage_checked_at: now,
            recent_window_hours: hours,
            max_report_gap_seconds: 3600,
        }
    }

    pub fn forecast(id: &str, low: i64, high: i64, wind_kt: i64, chance: i64) -> Forecast {
        Forecast {
            station_id: id.into(),
            temp_low: low,
            temp_high: high,
            wind_speed: Some(wind_kt),
            wind_direction: None,
            precip_chance: Some(chance),
            precip_amt: None,
            rain_amt: None,
            mix_amt: None,
            snow_amt: None,
            ice_amt: None,
        }
    }
}

#[cfg(test)]
mod tests;
