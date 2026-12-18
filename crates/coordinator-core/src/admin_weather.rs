//! Pure weather discovery types and filtering shared between the admin discovery cache and templates.

use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};

use crate::oracle::Station;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct FilterError(pub String);

#[derive(Debug, Clone, Deserialize)]
pub struct EligibleStation {
    #[serde(flatten)]
    pub station: Station,
    pub clean_days: u32,
    pub days_checked: u32,
    pub last_report: String,
    pub forecast_through: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Forecast {
    /// Each map marker already names its station.
    #[serde(skip_serializing)]
    pub station_id: String,
    pub temp_high: i64,
    pub temp_low: i64,
    pub wind_speed: Option<i64>,
    pub precip_chance: Option<i64>,
    pub wind_direction: Option<i64>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    #[serde(default)]
    pub precip_amt: Option<f64>,
    #[serde(default)]
    pub rain_amt: Option<f64>,
    #[serde(default)]
    pub mix_amt: Option<f64>,
    #[serde(default)]
    pub snow_amt: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::oracle::deserialize_optional_precip_phase"
    )]
    pub precip_phase: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub eligible: EligibleStation,
    pub high: i64,
    pub low: i64,
    pub wind_knots: Option<i64>,
    pub rain_chance: Option<i64>,
    pub precip_amt: Option<f64>,
    pub snow_amt: Option<f64>,
    pub mix_amt: Option<f64>,
    pub forecasts: Vec<Forecast>,
}

#[derive(Debug)]
pub struct Discovery {
    pub candidates: Vec<Candidate>,
    pub eligible_count: usize,
    pub missing_forecasts: usize,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Filters {
    #[serde(default)]
    pub day: String,
    #[serde(default)]
    pub window: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub weather: String,
    /// ICAO station id and radius, to compare stations near a weather system.
    #[serde(default)]
    pub near: String,
    pub radius_km: Option<u32>,
    pub history_days: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Window {
    pub history_days: u32,
    pub start: OffsetDateTime,
    pub end: OffsetDateTime,
}

impl Filters {
    pub fn window(&self, now: OffsetDateTime) -> Result<Window, FilterError> {
        let day = if self.day.is_empty() {
            (now + time::Duration::DAY).date()
        } else {
            let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")
                .map_err(|e| FilterError(e.to_string()))?;
            Date::parse(&self.day, &format).map_err(|e| FilterError(e.to_string()))?
        };
        let midnight = day.midnight().assume_utc();
        let (start, hours) = match self.window.as_str() {
            "" | "full" => (midnight, 24),
            "climate_day" => (midnight + time::Duration::hours(6), 24),
            "day" => (midnight + time::Duration::hours(12), 12),
            "night" => (midnight, 12),
            "two_days" => (midnight, 48),
            _ => {
                return Err(FilterError(
                    "Choose a full day, climate day, daytime, nighttime, or two-day window".into(),
                ))
            }
        };
        if !(start > now && start <= now + time::Duration::days(6)) {
            return Err(FilterError("Choose a future window within six days".into()));
        }
        if !(self.location.len() <= 100 && self.near.len() <= 8) {
            return Err(FilterError("Location filter is too long".into()));
        }
        if !matches!(
            self.weather.as_str(),
            "" | "swing" | "wind" | "rain" | "snow" | "mix" | "hot" | "cold"
        ) {
            return Err(FilterError("Unknown weather order".into()));
        }
        if !self.radius_km.is_none_or(|r| (25..=3000).contains(&r)) {
            return Err(FilterError("Radius must be 25–3000 km".into()));
        }
        if !(1..=31).contains(&self.history_days.unwrap_or(3)) {
            return Err(FilterError("History must be 1–31 days".into()));
        }
        Ok(Window {
            history_days: self.history_days.unwrap_or(3),
            start,
            end: start + time::Duration::hours(hours),
        })
    }

    pub fn select<'a>(&self, data: &'a Discovery) -> Result<Vec<&'a Candidate>, FilterError> {
        let location = self.location.trim().to_lowercase();
        let near = self.near.trim().to_uppercase();
        let center = if near.is_empty() {
            None
        } else {
            Some(
                &data
                    .candidates
                    .iter()
                    .find(|c| c.eligible.station.station_id == near)
                    .ok_or_else(|| {
                        FilterError(
                            "The nearby station must have an eligible forecast for this window"
                                .into(),
                        )
                    })?
                    .eligible
                    .station,
            )
        };
        let mut candidates: Vec<_> = data
            .candidates
            .iter()
            .filter(|c| {
                let s = &c.eligible.station;
                let matches = [&s.station_id, &s.station_name, &s.state, &s.iata_id]
                    .iter()
                    .any(|text| text.to_lowercase().contains(&location));
                matches
                    && center.is_none_or(|center| {
                        distance_km(center, s) <= f64::from(self.radius_km.unwrap_or(500))
                    })
            })
            .collect();
        candidates.sort_by(|a, b| {
            let value = |c: &Candidate| match self.weather.as_str() {
                "wind" => c.wind_knots.map(|v| v * 100),
                "rain" => c
                    .precip_amt
                    .map(|v| (v * 100.0).round() as i64)
                    .or(c.rain_chance),
                "snow" => c.snow_amt.map(|v| (v * 100.0).round() as i64),
                "mix" => c.mix_amt.map(|v| (v * 100.0).round() as i64),
                "hot" => Some(c.high),
                "cold" => Some(-c.low),
                _ => Some(c.high - c.low),
            };
            value(b).cmp(&value(a)).then_with(|| {
                a.eligible
                    .station
                    .station_id
                    .cmp(&b.eligible.station.station_id)
            })
        });
        Ok(candidates)
    }
}

fn distance_km(a: &Station, b: &Station) -> f64 {
    let lat = ((b.latitude - a.latitude).to_radians() / 2.0).sin().powi(2);
    let lon = ((b.longitude - a.longitude).to_radians() / 2.0)
        .sin()
        .powi(2);
    12_742.0
        * (lat + a.latitude.to_radians().cos() * b.latitude.to_radians().cos() * lon)
            .clamp(0.0, 1.0)
            .sqrt()
            .asin()
}
