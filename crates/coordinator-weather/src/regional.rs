//! Detect compact groups with the same forecast signal during one climate day.
//! Forecasts alone cannot distinguish e.g. a named storm from another source of wind.
mod bulletins;
use super::{Candidate, Draft, Metric, Outlook, Policy, Recommendation, WindowCompatibilityReport};
pub use bulletins::Bulletins;
use bulletins::Impact;
use std::collections::HashSet;

pub struct Station<'a> {
    pub id: &'a str,
    pub state: &'a str,
    pub location: (f64, f64),
    pub high_f: i64,
    pub low_f: i64,
    pub outlook: Outlook,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CoastalImpact {
    Snow,
    Liquid,
}

impl CoastalImpact {
    /// A station-level proxy only. Daily peaks cannot establish a cyclone track.
    fn matches(self, station: &Station<'_>) -> bool {
        let (lat, lon) = station.location;
        let coastal = match station.state {
            "ME" | "NH" | "MA" | "RI" | "CT" => {
                (40.8..=45.2).contains(&lat) && (-73.7..=-66.8).contains(&lon)
            }
            "NY" | "NJ" | "DE" | "MD" | "VA" => {
                (36.5..=41.3).contains(&lat) && (-77.0..=-71.7).contains(&lon)
            }
            _ => false,
        };
        coastal
            && station
                .outlook
                .wind
                .is_some_and(|w| w.knots > 20 && matches!(w.from_degrees, Some(23..=67)))
            && match self {
                Self::Snow => station.outlook.snow_inches.is_some_and(|v| v >= 2.),
                Self::Liquid => station.outlook.liquid_inches.is_some_and(|v| v >= 0.75),
            }
    }

    fn required(self) -> &'static [Metric] {
        match self {
            Self::Snow => &[Metric::WindSpeed, Metric::SnowAmt],
            Self::Liquid => &[Metric::WindSpeed, Metric::PrecipAmt],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pattern {
    Guided(Impact),
    Coastal(CoastalImpact),
    WindAndSnow,
    Snow,
    Wet,
    Wind,
    Heat,
    Cold,
}

impl Pattern {
    const COASTAL: [Self; 2] = [
        Self::Coastal(CoastalImpact::Snow),
        Self::Coastal(CoastalImpact::Liquid),
    ];
    const LOCAL: [Self; 6] = [
        Self::WindAndSnow,
        Self::Snow,
        Self::Wet,
        Self::Wind,
        Self::Heat,
        Self::Cold,
    ];

    fn matches(self, station: &Station<'_>, metrics: &[Metric]) -> bool {
        let windy = || station.outlook.wind.is_some_and(|w| w.knots >= 18);
        let snowy = || station.outlook.snow_inches.is_some_and(|v| v >= 2.);
        self.required().iter().all(|m| metrics.contains(m))
            && match self {
                Self::Guided(_) => true,
                Self::Coastal(impact) => impact.matches(station),
                Self::WindAndSnow => windy() && snowy(),
                Self::Snow => snowy(),
                Self::Wet => station.outlook.liquid_inches.is_some_and(|v| v >= 0.75),
                Self::Wind => station.outlook.wind.is_some_and(|w| w.knots >= 25),
                Self::Heat => station.high_f >= 95,
                Self::Cold => station.low_f <= 10,
            }
    }

    fn required(self) -> &'static [Metric] {
        match self {
            Self::Guided(impact) => impact.required(),
            Self::Coastal(impact) => impact.required(),
            Self::WindAndSnow => &[Metric::WindSpeed, Metric::SnowAmt],
            Self::Snow => &[Metric::SnowAmt],
            Self::Wet => &[Metric::PrecipAmt],
            Self::Wind => &[Metric::WindSpeed],
            Self::Heat | Self::Cold => &[],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Guided(impact) => impact.label(),
            Self::Coastal(CoastalImpact::Snow) => "NE Winds and Snow",
            Self::Coastal(CoastalImpact::Liquid) => "NE Winds and Precipitation",
            Self::WindAndSnow => "Wind and Snow",
            Self::Snow => "Snowfall",
            Self::Wet => "Heavy Precipitation",
            Self::Wind => "Strong Winds",
            Self::Heat => "Heat",
            Self::Cold => "Deep Cold",
        }
    }
}

struct Point<'a> {
    station: Station<'a>,
    xyz: [f64; 3],
    metrics: Vec<Metric>,
}

impl<'a> Point<'a> {
    fn from_station(policy: &Policy, station: Station<'a>) -> Option<Self> {
        let (lat, lon) = station.location;
        if !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
            || station.low_f > station.high_f
            || station.id.is_empty()
        {
            return None;
        }
        let (y, x) = lon.to_radians().sin_cos();
        let (z, r) = lat.to_radians().sin_cos();
        let metrics = policy.metrics(station.outlook);
        Some(Self {
            station,
            xyz: [x * r, y * r, z],
            metrics,
        })
    }

    fn squared_distance(&self, other: &Self) -> f64 {
        let [a, b, c] = self.xyz;
        let [x, y, z] = other.xyz;
        (a - x).powi(2) + (b - y).powi(2) + (c - z).powi(2)
    }
}

fn chord_squared(km: f64) -> f64 {
    (2. * (km / (2. * 6371.)).sin()).powi(2)
}

/// No public event name until all required categories pass at every participating station.
pub struct RegionalDraft {
    pattern: Pattern,
    evidence: String,
    region: &'static str,
    draft: Draft,
    count: usize,
}

pub struct Event {
    pub name: String,
    pub recommendation: Recommendation,
    pub evidence: String,
}

fn region(state: &str) -> &'static str {
    match state {
        "ME" | "MA" | "RI" | "NH" | "VT" | "CT" => "New England",
        "NY" | "NJ" | "PA" | "DE" | "MD" | "DC" => "Mid-Atlantic",
        "FL" => "Florida",
        "OR" | "WA" => "Pacific Northwest",
        "AZ" | "NM" | "NV" => "Southwest",
        "WI" | "MI" | "IL" | "IN" | "OH" | "MN" => "Great Lakes",
        "CO" | "WY" | "MT" | "ID" | "UT" => "Mountain West",
        "CA" => "California",
        "TX" => "Texas",
        "AK" => "Alaska",
        "HI" => "Hawaii",
        "GU" | "MP" => "Marianas",
        "PR" | "VI" => "Caribbean",
        "AS" => "American Samoa",
        "ND" | "SD" | "NE" | "KS" | "OK" => "Great Plains",
        "IA" | "MO" => "Midwest",
        "GA" | "SC" | "NC" | "VA" | "WV" | "TN" | "KY" => "Southeast",
        "LA" | "MS" | "AL" | "AR" => "Deep South",
        _ => "Regional",
    }
}

impl RegionalDraft {
    /// Look beyond the national shortlist. Use a fixed radius around a dense core
    /// to avoid chaining a whole weather front into one competition. A second
    /// airport in the same city does not provide independent regional evidence.
    pub fn detect<'a>(
        policy: &Policy,
        ranked: impl IntoIterator<Item = Station<'a>>,
        count: usize,
        limit: usize,
        radius_km: f64,
    ) -> Option<Self> {
        Self::detect_with_bulletins(
            policy,
            ranked,
            count,
            limit,
            radius_km,
            &Bulletins::default(),
        )
    }

    pub fn detect_with_bulletins<'a>(
        policy: &Policy,
        ranked: impl IntoIterator<Item = Station<'a>>,
        count: usize,
        limit: usize,
        radius_km: f64,
        bulletins: &Bulletins,
    ) -> Option<Self> {
        if count < 3 || count > limit || !radius_km.is_finite() || radius_km < 30. {
            return None;
        }
        let mut seen = HashSet::new();
        let points: Vec<_> = ranked
            .into_iter()
            .filter_map(|s| Point::from_station(policy, s))
            .filter(|p| seen.insert(p.station.id))
            .collect();
        let near = chord_squared(radius_km.min(350.));
        let separate = chord_squared(30.);
        let guided = bulletins.0.iter().flat_map(|area| {
            area.impacts()
                .iter()
                .map(move |&impact| (Pattern::Guided(impact), Some(area)))
        });
        let coastal = Pattern::COASTAL.map(|p| (p, None));
        let local = Pattern::LOCAL.map(|p| (p, None));
        for (pattern, area) in coastal.into_iter().chain(guided).chain(local) {
            let matching: Vec<_> = points
                .iter()
                .filter(|p| area.is_none_or(|a| a.covers(&p.station)))
                .filter(|p| pattern.matches(&p.station, &p.metrics))
                .collect();
            if matching.len() < count {
                continue;
            }
            let mut best = Vec::new();
            for &center in &matching {
                let mut group = vec![center];
                for &point in &matching {
                    if center.squared_distance(point) <= near
                        && group.iter().all(|p| p.squared_distance(point) >= separate)
                    {
                        group.push(point);
                        if group.len() == limit {
                            break;
                        }
                    }
                }
                if group.len() > best.len() {
                    best = group;
                }
                if best.len() == limit {
                    break;
                }
            }
            if best.len() < count {
                continue;
            }
            let evidence = bulletins.explain(area, &best, pattern.required());
            let area = region(best[0].station.state);
            let region = if best.iter().all(|p| region(p.station.state) == area) {
                area
            } else {
                "Regional"
            };
            // Return to the original rank order within the winning neighbourhood.
            let ids: HashSet<_> = best.iter().map(|p| p.station.id).collect();
            let draft = Draft(
                matching
                    .into_iter()
                    .filter(|p| ids.contains(p.station.id))
                    .map(|p| Candidate {
                        id: p.station.id.to_owned(),
                        metrics: p.metrics.clone(),
                    })
                    .collect(),
            );
            return Some(Self {
                pattern,
                evidence,
                region,
                draft,
                count,
            });
        }
        None
    }

    pub fn ids(&self) -> Vec<&str> {
        self.draft.0.iter().map(|c| c.id.as_str()).collect()
    }

    pub fn requested(&self) -> Vec<String> {
        self.draft.requested()
    }

    pub fn confirm(self, report: Option<&WindowCompatibilityReport>) -> Option<Event> {
        let mut confirmed = self.draft.confirm(report);
        confirmed.0.retain(|station| {
            self.pattern
                .required()
                .iter()
                .all(|m| station.metrics.contains(m))
        });
        let recommendation = confirmed.recommend(self.count)?;
        Some(Event {
            name: format!("{} {}", self.region, self.pattern.label()),
            evidence: match self.pattern {
                Pattern::Coastal(_) => format!("{}Possible nor'easter. Each station forecasts peak winds above 20 kt from the northeast. Persistence and the low-pressure track are unverified. ", self.evidence),
                _ => self.evidence,
            },
            recommendation,
        })
    }
}
