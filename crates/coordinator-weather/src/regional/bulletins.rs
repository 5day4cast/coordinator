//! Area forecasts give context. Only compatible forecast metrics can be scored.
use super::{Metric, Station};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Impact {
    Wind,
    Snow,
    Liquid,
    BlowingSnow,
}

impl Impact {
    pub(super) fn required(self) -> &'static [Metric] {
        match self {
            Self::Wind => &[Metric::WindSpeed],
            Self::Snow => &[Metric::SnowAmt],
            Self::Liquid => &[Metric::PrecipAmt],
            Self::BlowingSnow => &[Metric::WindSpeed, Metric::SnowAmt],
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Wind => "Wind",
            Self::Snow => "Snowfall",
            Self::Liquid => "Precipitation",
            Self::BlowingSnow => "Wind and Snow",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Product {
    Nws(String),
    Spc(ConvectiveRisk),
}

#[derive(Deserialize)]
struct ConvectiveRisk {
    layer: Layer,
    level: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Layer {
    Categorical,
    Tornado,
    Hail,
    Wind,
}

#[derive(PartialOrd, Ord, PartialEq, Eq)]
enum Priority {
    Warning,
    Watch,
    Categorical(std::cmp::Reverse<u8>),
    Probability(std::cmp::Reverse<u8>),
    Advisory,
    General,
}

struct Signal {
    priority: Priority,
    description: String,
    impacts: &'static [Impact],
}

impl Product {
    fn signal(self) -> Option<Signal> {
        match self {
            Self::Nws(event) => Signal::nws(&event),
            Self::Spc(risk) => risk.signal(),
        }
    }
}

impl Signal {
    fn nws(event: &str) -> Option<Self> {
        use Impact::*;
        // Keep short-fuse warnings in the research archive only.
        if matches!(event, "Tornado Warning" | "Flash Flood Warning") {
            return None;
        }
        let (hazard, significance) = event.rsplit_once(' ')?;
        let priority = match significance {
            "Warning" => Priority::Warning,
            "Watch" => Priority::Watch,
            "Advisory" => Priority::Advisory,
            _ => return None,
        };
        // Use the actual product, including its significance. Marine hurricane-force
        // winds are not evidence for a tropical cyclone.
        let impacts: &'static [Impact] = match hazard {
            "Blizzard" | "Snow Squall" => &[BlowingSnow],
            "Winter Storm" | "Winter Weather" => &[Snow, Liquid],
            "Lake Effect Snow" => &[Snow],
            "Ice Storm" | "Flash Flood" | "Flood" => &[Liquid],
            "Hurricane"
            | "Typhoon"
            | "Tropical Storm"
            | "Tornado"
            | "Severe Thunderstorm"
            | "Special Marine" => &[Wind, Liquid],
            "High Wind"
            | "Extreme Wind"
            | "Wind"
            | "Lake Wind"
            | "Brisk Wind"
            | "Dust Storm"
            | "Blowing Dust"
            | "Dust"
            | "Gale"
            | "Storm"
            | "Hurricane Force Wind"
            | "Storm Surge"
            | "Coastal Flood"
            | "Lakeshore Flood"
            | "High Surf"
            | "Hazardous Seas"
            | "Small Craft"
            | "Freezing Spray"
            | "Heavy Freezing Spray" => &[Wind],
            _ => return None,
        };
        Some(Self {
            priority,
            description: format!("NWS {event}"),
            impacts,
        })
    }
}

impl ConvectiveRisk {
    fn signal(self) -> Option<Signal> {
        use Impact::*;
        let level = self.level;
        let (description, priority, impacts): (_, _, &'static [Impact]) = match self.layer {
            Layer::Categorical if level == 0 => (
                "general thunderstorms".to_owned(),
                Priority::General,
                &[Liquid, Wind],
            ),
            Layer::Categorical => {
                let risk = match level {
                    1 => "marginal",
                    2 => "slight",
                    3 => "enhanced",
                    4 => "moderate",
                    5 => "high",
                    _ => return None,
                };
                (
                    format!("{risk} severe thunderstorm risk"),
                    Priority::Categorical(std::cmp::Reverse(level)),
                    &[Wind, Liquid],
                )
            }
            layer => {
                let (hazard, impacts): (_, &'static [Impact]) = match layer {
                    Layer::Tornado if [2, 5, 10, 15, 30, 45, 60].contains(&level) => {
                        ("tornado", &[Wind, Liquid])
                    }
                    Layer::Hail if [5, 15, 30, 45, 60].contains(&level) => {
                        ("severe hail", &[Liquid, Wind])
                    }
                    Layer::Wind if [5, 15, 30, 45, 60].contains(&level) => {
                        ("damaging wind", &[Wind])
                    }
                    _ => return None,
                };
                (
                    format!("{level}% {hazard} risk within 25 miles"),
                    Priority::Probability(std::cmp::Reverse(level)),
                    impacts,
                )
            }
        };
        Some(Signal {
            priority,
            description: format!("SPC {description}"),
            impacts,
        })
    }
}

#[derive(Deserialize)]
struct Row {
    product: Product,
    issued: i64,
    expires: i64,
    start: i64,
    end: i64,
    stations: HashMap<String, (f64, f64)>,
}

pub(super) struct Area {
    signal: Signal,
    stations: HashMap<String, (f64, f64)>,
}

impl Area {
    pub(super) fn covers(&self, station: &Station<'_>) -> bool {
        self.stations.get(station.id).is_some_and(|&(lat, lon)| {
            (lat - station.location.0).abs() < 0.00001 && (lon - station.location.1).abs() < 0.00001
        })
    }

    pub(super) fn impacts(&self) -> &'static [Impact] {
        self.signal.impacts
    }

    pub(super) fn description(&self) -> &str {
        &self.signal.description
    }
}

#[derive(Deserialize)]
struct Snapshot {
    version: u32,
    updated: i64,
    rows: Vec<serde_json::Value>,
}

/// One fresh snapshot filtered to the next competition's half-open UTC interval.
#[derive(Default)]
pub struct Bulletins(pub(super) Vec<Area>);

impl Bulletins {
    pub(super) fn explain<'a>(
        &'a self,
        primary: Option<&'a Area>,
        group: &[&super::Point<'_>],
        required: &[Metric],
    ) -> String {
        let mut guidance = Vec::new();
        if let Some(primary) = primary {
            guidance.push(primary.description());
        }
        for other in &self.0 {
            if guidance.len() >= 4 {
                break;
            }
            if !guidance.contains(&other.description())
                && group.iter().all(|p| other.covers(&p.station))
                && other
                    .impacts()
                    .iter()
                    .any(|impact| impact.required().iter().all(|m| required.contains(m)))
            {
                guidance.push(other.description());
            }
        }
        if guidance.is_empty() {
            String::new()
        } else {
            format!(
                "Area guidance overlapping this window at all selected stations includes {}. ",
                guidance.join(", ")
            )
        }
    }

    pub fn load(bytes: &[u8], now: i64, start: i64) -> Option<Self> {
        let snapshot: Snapshot = serde_json::from_slice(bytes).ok()?;
        if snapshot.version != 1 || !(0..=1800).contains(&now.checked_sub(snapshot.updated)?) {
            return None;
        }
        let end = start.checked_add(86400)?;
        let mut areas = Vec::new();
        for raw in snapshot.rows {
            let Ok(row) = serde_json::from_value::<Row>(raw) else {
                continue;
            };
            // CAP expires controls freshness of the message. The hazard may
            // extend past it, e.g. a watch scheduled to be reissued tonight.
            if row.issued > snapshot.updated
                || row.expires <= now
                || row.start >= row.end
                || row.end <= start.max(now)
                || row.start >= end
                || row.stations.len() < 3
            {
                continue;
            }
            if let Some(signal) = row.product.signal() {
                areas.push(Area {
                    signal,
                    stations: row.stations,
                });
            }
        }
        areas.sort_by(|a, b| a.signal.priority.cmp(&b.signal.priority));
        Some(Self(areas))
    }
}
