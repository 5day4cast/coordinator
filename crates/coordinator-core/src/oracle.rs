//! Pure oracle, weather station, and NOAA NDFD hourly forecast DTOs shared across crates.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid option: {0}")]
pub struct InvalidValueOption(pub String);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ValueOptions {
    Over,
    // Par is what was forecasted for this value
    Par,
    Under,
    /// Categorical precipitation phase (`precip_phase` metric).
    Dry,
    Rain,
    Mix,
    Snow,
}

impl ValueOptions {
    pub fn is_categorical(&self) -> bool {
        matches!(self, Self::Dry | Self::Rain | Self::Mix | Self::Snow)
    }

    pub fn as_phase_code(&self) -> Option<f64> {
        match self {
            Self::Dry => Some(0.0),
            Self::Rain => Some(1.0),
            Self::Mix => Some(2.0),
            Self::Snow => Some(3.0),
            Self::Over | Self::Par | Self::Under => None,
        }
    }

    pub fn from_phase_code(value: f64) -> Option<Self> {
        if !value.is_finite() {
            return None;
        }
        match value.round() as i64 {
            0 if (value - 0.0).abs() < 1e-6 => Some(Self::Dry),
            1 if (value - 1.0).abs() < 1e-6 => Some(Self::Rain),
            2 if (value - 2.0).abs() < 1e-6 => Some(Self::Mix),
            3 if (value - 3.0).abs() < 1e-6 => Some(Self::Snow),
            _ => None,
        }
    }

    pub fn from_phase_str(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("dry") {
            Some(Self::Dry)
        } else if trimmed.eq_ignore_ascii_case("rain") {
            Some(Self::Rain)
        } else if trimmed.eq_ignore_ascii_case("mix") {
            Some(Self::Mix)
        } else if trimmed.eq_ignore_ascii_case("snow") {
            Some(Self::Snow)
        } else {
            None
        }
    }
}

/// Deserializes an optional `precip_phase` field from the oracle's weather endpoints.
///
/// The oracle serializes `precip_phase` as a lowercase string (`"dry"`, `"rain"`, `"mix"`,
/// `"snow"`) on `/stations/forecasts`, `/stations/eligible/forecasts`, and
/// `/stations/observations`, while numeric phase codes (`0.0`–`3.0`) appear in internal readings
/// and fixtures. Unknown strings or out-of-range numbers decode as `None` so an unrecognized
/// phase never fails decoding the rest of a weather response.
pub fn deserialize_optional_precip_phase<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct PhaseVisitor;

    impl<'de> serde::de::Visitor<'de> for PhaseVisitor {
        type Value = Option<f64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null, a precipitation phase string, or a numeric phase code")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            Ok(ValueOptions::from_phase_str(value).and_then(|option| option.as_phase_code()))
        }

        fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
            Ok(ValueOptions::from_phase_code(value).and_then(|option| option.as_phase_code()))
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok(match value {
                0 => Some(0.0),
                1 => Some(1.0),
                2 => Some(2.0),
                3 => Some(3.0),
                _ => None,
            })
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
            Ok(match value {
                0 => Some(0.0),
                1 => Some(1.0),
                2 => Some(2.0),
                3 => Some(3.0),
                _ => None,
            })
        }
    }

    deserializer.deserialize_option(PhaseVisitor)
}

impl std::fmt::Display for ValueOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Over => write!(f, "over"),
            Self::Par => write!(f, "par"),
            Self::Under => write!(f, "under"),
            Self::Dry => write!(f, "dry"),
            Self::Rain => write!(f, "rain"),
            Self::Mix => write!(f, "mix"),
            Self::Snow => write!(f, "snow"),
        }
    }
}

impl TryFrom<&str> for ValueOptions {
    type Error = InvalidValueOption;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl std::str::FromStr for ValueOptions {
    type Err = InvalidValueOption;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "over" => Ok(ValueOptions::Over),
            "par" => Ok(ValueOptions::Par),
            "under" => Ok(ValueOptions::Under),
            "dry" => Ok(ValueOptions::Dry),
            "rain" => Ok(ValueOptions::Rain),
            "mix" => Ok(ValueOptions::Mix),
            "snow" => Ok(ValueOptions::Snow),
            val => Err(InvalidValueOption(val.to_owned())),
        }
    }
}

impl TryFrom<String> for ValueOptions {
    type Error = InvalidValueOption;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::try_from(s.as_str())
    }
}

/// How the oracle scores an event's picks. Chosen when the event is created.
///
/// - `Lines`: each station and metric has a Par band on the miss (observed minus forecast),
///   fitted on how recent forecasts missed, the station's own once it has enough windows and
///   every station's pooled until then, so Over, Par, and Under each happened about a third of
///   the time. The oracle copies the bands into the event when it is created. Every right pick
///   earns 10 points.
/// - `Fixed`: each metric's fixed Par rule (temperatures to the whole degree, exact knots). Par
///   earns 20 points, a right Over or Under 10. Competitions created before lines keep it.
/// - `Showdown`: DFS Showdown against the event's frozen lines. Each right pick earns 10.0–15.0
///   points (stored as integer tenths, 100–150) by margin or Par bullseye closeness, with one
///   required 2× Captain pick per entry.
/// - `streak`: multi-round weekly Streak / Survivor against per-round frozen lines.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScoringRules {
    #[default]
    Fixed,
    Lines,
    Showdown,
    Streak,
    ShowdownAdjusted,
}

impl ScoringRules {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Lines => "lines",
            Self::Showdown => "showdown",
            Self::ShowdownAdjusted => "showdown_adjusted",
            Self::Streak => "streak",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Fixed,
            Self::Lines,
            Self::Showdown,
            Self::Streak,
            Self::ShowdownAdjusted,
        ]
        .into_iter()
        .find(|rules| rules.as_str() == text.trim())
    }

    /// Whether this scoring rule freezes and scores against per-station Par lines.
    pub fn uses_lines(self) -> bool {
        matches!(
            self,
            Self::Lines | Self::Showdown | Self::ShowdownAdjusted | Self::Streak
        )
    }

    /// Whether this scoring rule runs multi-round weekly Streak / Survivor picks.
    pub fn is_streak(self) -> bool {
        matches!(self, Self::Streak)
    }

    /// Formats the entry-level rank, which uses 378000 units for a perfect adjusted Showdown.
    pub fn format_score(self, score: u64) -> String {
        if self == Self::ShowdownAdjusted {
            format!("{:.2}%", score as f64 / 3780.0)
        } else {
            format!("{} pts", self.format_points(score))
        }
    }

    /// Format a `base_score` for display (`63.4` for Showdown, `4w (+12.5)` for Streak,
    /// `50` otherwise).
    pub fn format_points(self, points: u64) -> String {
        match self {
            Self::Showdown | Self::ShowdownAdjusted => format!("{}.{}", points / 10, points % 10),
            Self::Streak => {
                const ALIVE_BONUS: u64 = 10_000_000;
                const MARGIN_SCALE: u64 = 10_000;
                let packed = points % ALIVE_BONUS;
                let streak = packed / MARGIN_SCALE;
                let margin = packed % MARGIN_SCALE;
                if margin == 0 {
                    format!("{streak}w")
                } else {
                    format!("{streak}w (+{}.{})", margin / 10, margin % 10)
                }
            }
            Self::Fixed | Self::Lines => points.to_string(),
        }
    }
}

/// How each weekly Streak pick is judged against the round's calibrated line band.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreakPickMode {
    #[default]
    AvoidTail,
}

impl StreakPickMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AvoidTail => "avoid_tail",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::AvoidTail]
            .into_iter()
            .find(|mode| mode.as_str() == text.trim())
    }
}

/// Weekly pick direction in a Streak / Survivor round.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreakPrediction {
    NotUnder,
    NotOver,
}

impl StreakPrediction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotUnder => "not_under",
            Self::NotOver => "not_over",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::NotUnder, Self::NotOver]
            .into_iter()
            .find(|p| p.as_str() == text.trim())
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NotUnder => "Not Under (Par / Over)",
            Self::NotOver => "Not Over (Par / Under)",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreakPickOutcome {
    #[default]
    Pending,
    Win,
    Loss,
    Push,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreakEliminationReason {
    Loss,
    MissedPick,
}

/// Configurable season parameters for a Streak / Survivor competition.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreakConfig {
    pub total_rounds: u32,
    pub round_interval_secs: u64,
    pub observation_window_secs: u64,
    #[serde(default = "default_streak_strikes")]
    pub strikes_allowed: u32,
    #[serde(default)]
    pub pick_mode: StreakPickMode,
}

fn default_streak_strikes() -> u32 {
    1
}

impl StreakConfig {
    pub fn mode_label(&self) -> &'static str {
        match self.strikes_allowed {
            0 => "Streak Reset",
            1 => "1-Strike Survivor",
            2 => "2-Strike Mulligan",
            _ => "Multi-Strike Survivor",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreakRoundStatus {
    Upcoming,
    Open,
    Locked,
    Settled,
}

impl StreakRoundStatus {
    pub fn private_picks(self) -> bool {
        matches!(self, Self::Upcoming | Self::Open)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubmitStreakPick {
    pub entry_id: Uuid,
    pub target: String,
    pub metric: String,
    pub prediction: StreakPrediction,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreakRoundPick {
    pub round_number: u32,
    pub entry_id: Uuid,
    pub target: String,
    pub metric: String,
    pub prediction: StreakPrediction,
    #[serde(with = "time::serde::rfc3339")]
    pub submitted_at: OffsetDateTime,
    pub outcome: StreakPickOutcome,
    pub margin_tenths: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreakStanding {
    pub entry_id: Uuid,
    pub alive: bool,
    pub strikes: u32,
    pub current_streak: u32,
    pub current_margin: u64,
    pub best_streak: u32,
    pub best_margin: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eliminated_round: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elimination_reason: Option<StreakEliminationReason>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StreakReading {
    pub target: String,
    pub metric: String,
    pub baseline: Option<f64>,
    pub observed: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OracleLine {
    pub target: String,
    pub metric: String,
    pub lower: f64,
    pub upper: f64,
    pub window_hours: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StreakRoundView {
    pub round_number: u32,
    pub status: StreakRoundStatus,
    #[serde(with = "time::serde::rfc3339")]
    pub open_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub start_observation_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end_observation_date: OffsetDateTime,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub settled_at: Option<OffsetDateTime>,
    #[serde(default)]
    pub lines: Vec<OracleLine>,
    #[serde(default)]
    pub readings: Vec<StreakReading>,
    #[serde(default)]
    pub picks: Vec<StreakRoundPick>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventRoundsResponse {
    pub event_id: Uuid,
    pub streak: StreakConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_round: Option<u32>,
    pub standings: Vec<StreakStanding>,
    pub rounds: Vec<StreakRoundView>,
}

/// A weather station the oracle reads, from `GET /stations`.
#[derive(Debug, Clone, Deserialize)]
pub struct Station {
    pub station_id: String,
    pub station_name: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub iata_id: String,
    #[serde(default)]
    pub elevation_m: Option<f64>,
    pub latitude: f64,
    pub longitude: f64,
}

/// One metric's forecast and observed value at a station over one past UTC day.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PastDay {
    pub metric: String,
    #[serde(with = "time::serde::rfc3339")]
    pub window_start: OffsetDateTime,
    pub baseline: f64,
    pub observed: f64,
}

/// Recent observation capability reported by `noaa-oracle`'s `GET /stations/window-compatibility`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrecipitationCapability {
    RecentlyObserved,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Per-`(station_id, metric)` forecast assessment from `GET /stations/window-compatibility`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MetricCompatibility {
    pub station_id: String,
    pub metric: String,
    pub baseline_available: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Per-station recent precipitation/snow source capabilities from `GET /stations/window-compatibility`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StationCapability {
    pub station_id: String,
    #[serde(default)]
    pub fixed_hour_precipitation_source: PrecipitationCapability,
    #[serde(default)]
    pub mrms_precipitation_source: PrecipitationCapability,
    #[serde(default)]
    pub climate_snow_source: PrecipitationCapability,
}

/// Planning report returned by `noaa-oracle`'s `GET /stations/window-compatibility`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct WindowCompatibilityReport {
    #[serde(default)]
    pub forecasts: Vec<MetricCompatibility>,
    #[serde(default)]
    pub stations: Vec<StationCapability>,
    #[serde(default)]
    pub precipitation_capability_warning: Option<String>,
}

impl WindowCompatibilityReport {
    /// Reasons why `station_id` is not compatible with `metrics` over the assessed window.
    /// Empty when every requested metric has an available forecast baseline and the station's
    /// recent observation source capabilities cover every requested precipitation/snow metric.
    pub fn incompatibility_reasons(&self, station_id: &str, metrics: &[String]) -> Vec<String> {
        let mut reasons = Vec::new();
        if metrics.is_empty() {
            let mut found_any = false;
            for row in self.forecasts.iter().filter(|r| r.station_id == station_id) {
                found_any = true;
                if !row.baseline_available {
                    let detail = row
                        .reason
                        .as_deref()
                        .filter(|r| !r.trim().is_empty())
                        .unwrap_or("baseline unavailable");
                    reasons.push(format!("{}: {detail}", row.metric));
                }
            }
            if !found_any {
                reasons.push("missing from window-compatibility response".into());
            }
            return reasons;
        }

        for metric in metrics {
            match self
                .forecasts
                .iter()
                .find(|row| row.station_id == station_id && row.metric == *metric)
            {
                Some(row) if row.baseline_available => {}
                Some(row) => {
                    let detail = row
                        .reason
                        .as_deref()
                        .filter(|r| !r.trim().is_empty())
                        .unwrap_or("baseline unavailable");
                    reasons.push(format!("{metric}: {detail}"));
                }
                None => {
                    reasons.push(format!(
                        "{metric}: missing from window-compatibility response"
                    ));
                }
            }
        }

        let capability = self.stations.iter().find(|s| s.station_id == station_id);
        let mrms = capability.map_or(PrecipitationCapability::Unknown, |s| {
            s.mrms_precipitation_source
        });
        let fixed_hour = capability.map_or(PrecipitationCapability::Unknown, |s| {
            s.fixed_hour_precipitation_source
        });
        let climate_snow =
            capability.map_or(PrecipitationCapability::Unknown, |s| s.climate_snow_source);

        if metrics.iter().any(|m| m == "snow_amt")
            && climate_snow != PrecipitationCapability::RecentlyObserved
        {
            reasons.push("snow_amt: no recent RCC-ACIS snowfall capability".into());
        }
        if metrics
            .iter()
            .any(|m| matches!(m.as_str(), "precip_amt" | "mix_amt" | "precip_phase"))
            && mrms != PrecipitationCapability::RecentlyObserved
        {
            reasons.push("no recent MRMS precipitation capability".into());
        }
        if metrics.iter().any(|m| m == "rain_amt")
            && mrms != PrecipitationCapability::RecentlyObserved
            && fixed_hour != PrecipitationCapability::RecentlyObserved
        {
            reasons.push("rain_amt: no recent precipitation capability".into());
        }

        reasons
    }

    pub fn is_station_compatible(&self, station_id: &str, metrics: &[String]) -> bool {
        self.incompatibility_reasons(station_id, metrics).is_empty()
    }

    pub fn compatible_stations(
        &self,
        station_ids: &[String],
        metrics: &[String],
    ) -> std::collections::HashSet<String> {
        station_ids
            .iter()
            .filter(|id| self.is_station_compatible(id, metrics))
            .cloned()
            .collect()
    }
}

/// Pure data types for NOAA's National Digital Forecast Database hourly grid.
pub mod ndfd {
    use time::OffsetDateTime;

    /// NOAA leaves out every place past the hundredth.
    pub const MAX_POINTS: usize = 100;
    /// No forecast for this place and hour, as outside the country.
    const MISSING: u8 = u8::MAX;
    /// Added to a temperature so that one below zero fits a byte.
    pub const TEMP_OFFSET: f64 = 60.0;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        /// Degrees Fahrenheit.
        Temp,
        /// Sustained, in knots.
        Wind,
    }

    /// The forecast at each of a list of places, at each of `times`. Hundreds of places by dozens of
    /// hours, so each whole-number value is a byte.
    #[derive(Debug, Clone, Default)]
    pub struct Hours {
        pub times: Vec<OffsetDateTime>,
        /// Every place's values, the first place's first.
        temp: Vec<u8>,
        wind: Vec<u8>,
    }

    impl Hours {
        /// `temp` and `wind`: each place's value at each of `times`.
        pub fn new(
            times: Vec<OffsetDateTime>,
            temp: &[Vec<Option<f64>>],
            wind: &[Vec<Option<f64>>],
        ) -> Self {
            let bytes = |values: &[Vec<Option<f64>>], offset: f64| {
                values
                    .iter()
                    .flatten()
                    .map(|value| value.map_or(MISSING, |value| byte(value + offset)))
                    .collect()
            };
            Self {
                times,
                temp: bytes(temp, TEMP_OFFSET),
                wind: bytes(wind, 0.0),
            }
        }

        pub fn value(&self, kind: Kind, place: usize, time: usize) -> Option<f64> {
            let byte = self.byte(kind, place, time);
            let offset = match kind {
                Kind::Temp => TEMP_OFFSET,
                Kind::Wind => 0.0,
            };
            (byte != MISSING).then(|| f64::from(byte) - offset)
        }

        /// The value as `hourly_forecast.js` reads it: 255 where there is none, and a temperature
        /// with [`TEMP_OFFSET`] added.
        pub fn byte(&self, kind: Kind, place: usize, time: usize) -> u8 {
            let values = match kind {
                Kind::Temp => &self.temp,
                Kind::Wind => &self.wind,
            };
            values
                .get(place * self.times.len() + time)
                .copied()
                .unwrap_or(MISSING)
        }
    }

    fn byte(value: f64) -> u8 {
        value.round().clamp(0.0, f64::from(MISSING - 1)) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_options_share_one_strict_parser() {
        for value in ["over", "par", "under", "dry", "rain", "mix", "snow"] {
            let parsed = value.parse::<ValueOptions>().unwrap();
            assert_eq!(parsed.to_string(), value);
            assert_eq!(ValueOptions::try_from(value).unwrap(), parsed);
            assert_eq!(ValueOptions::try_from(value.to_owned()).unwrap(), parsed);
        }
        assert_eq!(
            "Rain".parse::<ValueOptions>(),
            Err(InvalidValueOption("Rain".into()))
        );
    }

    #[derive(Debug, Deserialize)]
    struct PhaseWrapper {
        #[serde(default, deserialize_with = "deserialize_optional_precip_phase")]
        precip_phase: Option<f64>,
    }

    #[test]
    fn precip_phase_deserializes_oracle_strings_numbers_and_nulls() {
        for (raw, expected) in [
            (r#"{}"#, None),
            (r#"{"precip_phase": null}"#, None),
            (r#"{"precip_phase": "dry"}"#, Some(0.0)),
            (r#"{"precip_phase": "rain"}"#, Some(1.0)),
            (r#"{"precip_phase": "mix"}"#, Some(2.0)),
            (r#"{"precip_phase": "snow"}"#, Some(3.0)),
            (r#"{"precip_phase": " SNOW "}"#, Some(3.0)),
            (r#"{"precip_phase": "Dry"}"#, Some(0.0)),
            (r#"{"precip_phase": 0}"#, Some(0.0)),
            (r#"{"precip_phase": 1}"#, Some(1.0)),
            (r#"{"precip_phase": 2}"#, Some(2.0)),
            (r#"{"precip_phase": 3}"#, Some(3.0)),
            (r#"{"precip_phase": 0.0}"#, Some(0.0)),
            (r#"{"precip_phase": 1.0}"#, Some(1.0)),
            (r#"{"precip_phase": 2.0}"#, Some(2.0)),
            (r#"{"precip_phase": 3.0}"#, Some(3.0)),
            // Unrecognized strings and out-of-range codes degrade to None instead of failing decode.
            (r#"{"precip_phase": ""}"#, None),
            (r#"{"precip_phase": "over"}"#, None),
            (r#"{"precip_phase": "sleet"}"#, None),
            (r#"{"precip_phase": -1}"#, None),
            (r#"{"precip_phase": 4}"#, None),
            (r#"{"precip_phase": 1.5}"#, None),
        ] {
            let decoded: PhaseWrapper =
                serde_json::from_str(raw).unwrap_or_else(|e| panic!("failed on {raw}: {e}"));
            assert_eq!(decoded.precip_phase, expected, "input: {raw}");
        }

        for invalid in [
            r#"{"precip_phase": true}"#,
            r#"{"precip_phase": {}}"#,
            r#"{"precip_phase": []}"#,
        ] {
            assert!(
                serde_json::from_str::<PhaseWrapper>(invalid).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[test]
    fn window_compatibility_decodes_noaa_oracle_schema_and_gates_capabilities() {
        let payload = r#"{
            "source": "noaa_weather",
            "requested_window": {
                "start": "2026-12-18T06:00:00Z",
                "end": "2026-12-19T06:00:00Z",
                "station_ids": ["KORD", "KDEN", "KLAX", "KBML", "KJFK"],
                "metrics": ["temp_high", "precip_amt", "rain_amt", "snow_amt", "precip_phase"]
            },
            "evaluated_at": "2026-12-18T04:00:00Z",
            "forecasts": [
                {"station_id": "KORD", "metric": "temp_high", "unit": "fahrenheit", "baseline_available": true, "baseline": 34.0, "reason": null, "native_intervals": []},
                {"station_id": "KORD", "metric": "precip_amt", "unit": "inches", "baseline_available": true, "baseline": 0.25, "reason": null, "native_intervals": []},
                {"station_id": "KORD", "metric": "rain_amt", "unit": "inches", "baseline_available": true, "baseline": 0.1, "reason": null, "native_intervals": []},
                {"station_id": "KORD", "metric": "snow_amt", "unit": "inches", "baseline_available": true, "baseline": 1.2, "reason": null, "native_intervals": []},
                {"station_id": "KORD", "metric": "precip_phase", "unit": "category", "baseline_available": true, "baseline": 2.0, "reason": null, "native_intervals": []},
                {"station_id": "KDEN", "metric": "temp_high", "unit": "fahrenheit", "baseline_available": true, "baseline": 40.0, "reason": null, "native_intervals": []},
                {"station_id": "KDEN", "metric": "precip_amt", "unit": "inches", "baseline_available": true, "baseline": 0.0, "reason": null, "native_intervals": []},
                {"station_id": "KDEN", "metric": "rain_amt", "unit": "inches", "baseline_available": true, "baseline": 0.0, "reason": null, "native_intervals": []},
                {"station_id": "KDEN", "metric": "snow_amt", "unit": "inches", "baseline_available": true, "baseline": 0.0, "reason": null, "native_intervals": []},
                {"station_id": "KDEN", "metric": "precip_phase", "unit": "category", "baseline_available": true, "baseline": 0.0, "reason": null, "native_intervals": []},
                {"station_id": "KLAX", "metric": "rain_amt", "unit": "inches", "baseline_available": true, "baseline": 0.0, "reason": null, "native_intervals": []},
                {"station_id": "KBML", "metric": "rain_amt", "unit": "inches", "baseline_available": false, "baseline": null, "reason": "native forecast value is missing", "native_intervals": []},
                {"station_id": "KJFK", "metric": "temp_high", "unit": "fahrenheit", "baseline_available": true, "baseline": 45.0, "reason": null, "native_intervals": []}
            ],
            "observations": "pending",
            "stations": [
                {"station_id": "KORD", "fixed_hour_precipitation_source": "recently_observed", "mrms_precipitation_source": "recently_observed", "climate_snow_source": "recently_observed"},
                {"station_id": "KDEN", "fixed_hour_precipitation_source": "unknown", "mrms_precipitation_source": "recently_observed", "climate_snow_source": "unknown"},
                {"station_id": "KLAX", "fixed_hour_precipitation_source": "recently_observed", "mrms_precipitation_source": "unknown", "climate_snow_source": "future_variant"},
                {"station_id": "KBML", "fixed_hour_precipitation_source": "recently_observed", "mrms_precipitation_source": "recently_observed", "climate_snow_source": "recently_observed"},
                {"station_id": "KJFK", "fixed_hour_precipitation_source": "unknown", "mrms_precipitation_source": "unknown", "climate_snow_source": "unknown"}
            ],
            "settlement_ready": false,
            "precipitation_capability_warning": null,
            "notice": "Forecast compatibility is provisional."
        }"#;
        let report: WindowCompatibilityReport = serde_json::from_str(payload).unwrap();
        let all_metrics: Vec<String> = [
            "temp_high",
            "precip_amt",
            "rain_amt",
            "snow_amt",
            "precip_phase",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(report.is_station_compatible("KORD", &all_metrics));
        assert_eq!(
            report.incompatibility_reasons("KDEN", &all_metrics),
            vec!["snow_amt: no recent RCC-ACIS snowfall capability"]
        );
        // Without snow_amt, KDEN has MRMS + baselines so it is compatible.
        let mrms_metrics: Vec<String> = ["temp_high", "precip_amt", "rain_amt", "precip_phase"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(report.is_station_compatible("KDEN", &mrms_metrics));

        // KLAX has fixed-hour precip capability so rain_amt alone passes, but precip_phase requires MRMS.
        let rain_only = vec!["rain_amt".to_string()];
        assert!(report.is_station_compatible("KLAX", &rain_only));
        assert!(!report.is_station_compatible("KLAX", &["precip_phase".to_string()]));

        // KBML has capabilities but missing forecast baseline.
        assert_eq!(
            report.incompatibility_reasons("KBML", &rain_only),
            vec!["rain_amt: native forecast value is missing"]
        );

        // Non-precip metrics ignore unknown precipitation/snow capabilities.
        assert!(report.is_station_compatible("KJFK", &["temp_high".to_string()]));

        // Station omitted from report is never silently treated as compatible.
        assert!(!report.is_station_compatible("KSEA", &rain_only));

        let requested: Vec<String> = ["KORD", "KDEN", "KLAX", "KBML", "KSEA"]
            .into_iter()
            .map(String::from)
            .collect();
        let ok = report.compatible_stations(&requested, &all_metrics);
        assert_eq!(ok, std::collections::HashSet::from(["KORD".to_string()]));
    }
}
