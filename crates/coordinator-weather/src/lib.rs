//! Daily shared metrics for an already eligible, ranked shortlist.
//! The caller owns transport, station spacing and all competition writes.
mod model;
pub mod regional;
pub use model::{ModelError, Policy};

use coordinator_core::{leaderboard::Metric, oracle::WindowCompatibilityReport};
use std::collections::HashSet;

/// A wind speed and its direction of origin from the same forecast period.
#[derive(Debug, Clone, Copy)]
pub struct Wind {
    pub knots: i64,
    pub from_degrees: Option<i64>,
}

impl Wind {
    /// Conflicting directions at equal maxima are insufficient directional evidence.
    pub fn peak(samples: impl IntoIterator<Item = Self>) -> Option<Self> {
        samples
            .into_iter()
            .filter(|w| (0..=250).contains(&w.knots))
            .reduce(|a, b| match a.knots.cmp(&b.knots) {
                std::cmp::Ordering::Less => b,
                std::cmp::Ordering::Equal if a.from_degrees != b.from_degrees => Self {
                    knots: a.knots,
                    from_degrees: None,
                },
                _ => a,
            })
    }
}

/// Forecast totals for one daily window. Unknown observations never count as activity.
#[derive(Debug, Default, Clone, Copy)]
pub struct Outlook {
    pub wind: Option<Wind>,
    /// Liquid equivalent of all precipitation, including frozen forms.
    pub liquid_inches: Option<f64>,
    /// Rain alone, from the oracle's separate rain forecast.
    pub rain_inches: Option<f64>,
    pub snow_inches: Option<f64>,
}

#[derive(Debug)]
struct Candidate {
    id: String,
    metrics: Vec<Metric>,
}

/// No competition fields can be obtained before the capability check.
///
/// ```compile_fail
/// use coordinator_weather::Draft;
/// fn bypass(draft: Draft) { draft.fields(); }
/// ```
/// ```compile_fail
/// use coordinator_weather::Draft;
/// fn replay(draft: Draft) { draft.confirm(None); draft.confirm(None); }
/// ```
pub struct Draft(Vec<Candidate>);

impl Draft {
    /// Preserve input order for coverage and weather ranking. Reject duplicate identities.
    pub fn assess(policy: &Policy, ranked: impl IntoIterator<Item = (String, Outlook)>) -> Self {
        let mut seen = HashSet::new();
        Self(
            ranked
                .into_iter()
                .filter(|(id, _)| !id.is_empty() && seen.insert(id.clone()))
                .map(|(id, weather)| Candidate {
                    id,
                    metrics: policy.metrics(weather),
                })
                .collect(),
        )
    }

    /// Only ask for capabilities for metrics with local forecast evidence.
    pub fn requested(&self) -> Vec<String> {
        [Metric::PrecipAmt, Metric::RainAmt, Metric::SnowAmt]
            .into_iter()
            .filter(|metric| self.0.iter().any(|c| c.metrics.contains(metric)))
            .map(|metric| metric.id().to_owned())
            .collect()
    }

    /// Missing reports, missing rows and unknown capabilities all suppress that category.
    pub fn confirm(mut self, report: Option<&WindowCompatibilityReport>) -> Confirmed {
        for candidate in &mut self.0 {
            candidate.metrics.retain(|metric| {
                *metric == Metric::WindSpeed
                    || report.is_some_and(|r| {
                        r.is_station_compatible(&candidate.id, &[metric.id().to_owned()])
                    })
            });
        }
        Confirmed(self.0)
    }
}

pub struct Confirmed(Vec<Candidate>);

impl Confirmed {
    /// Prefer the richest shared set. Break ties by the earlier ranked group.
    /// All subsets include both temperature metrics as a fallback.
    pub fn recommend(self, count: usize) -> Option<Recommendation> {
        if count == 0 || count > self.0.len() {
            return None;
        }
        let extras = [
            Metric::WindSpeed,
            Metric::PrecipAmt,
            Metric::RainAmt,
            Metric::SnowAmt,
        ];
        let (metrics, matching) = (0..(1usize << extras.len()))
            .map(|mask| {
                let fields: Vec<_> = extras
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &m)| (mask & (1 << i) != 0).then_some(m))
                    .collect();
                let matching: Vec<_> = self
                    .0
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| fields.iter().all(|m| c.metrics.contains(m)))
                    .map(|(i, _)| i)
                    .collect();
                (fields, matching)
            })
            .filter(|(_, matching)| matching.len() >= count)
            .min_by_key(|(fields, matching)| {
                (std::cmp::Reverse(fields.len()), matching[..count].to_vec())
            })?;
        let stations = matching.into_iter().map(|i| self.0[i].id.clone()).collect();
        Some(Recommendation { metrics, stations })
    }
}

pub struct Recommendation {
    metrics: Vec<Metric>,
    stations: HashSet<String>,
}

impl Recommendation {
    pub fn admits(&self, station: &str) -> bool {
        self.stations.contains(station)
    }

    pub fn fields(&self) -> Vec<String> {
        [Metric::TempHigh, Metric::TempLow]
            .into_iter()
            .chain(self.metrics.iter().copied())
            .map(|metric| metric.id().to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests;
