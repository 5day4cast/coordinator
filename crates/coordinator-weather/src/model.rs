use crate::Outlook;
use coordinator_core::leaderboard::Metric;
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("invalid recommendation model: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("incompatible, expired or out-of-range recommendation model")]
    Invalid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Estimator {
    Logistic,
    CatBoost,
    Histogram,
    Threshold,
}

/// Predictions on the same discrete input grid used in training. No tree runtime in Synth.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    estimator: Estimator,
    probabilities: Vec<f64>,
}

impl Curve {
    fn valid(&self) -> bool {
        self.probabilities.len() == 101
            && self.probabilities.iter().all(|v| (0.0..=1.0).contains(v))
    }

    fn active(&self, bin: usize) -> bool {
        self.probabilities[bin.min(100)] >= 0.5
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    trained_at: i64,
    lead_hours: u32,
    wind: Option<Curve>,
    precip: Option<Curve>,
    snow: Option<Curve>,
}

#[derive(Debug, Default)]
enum Source {
    #[default]
    Thresholds,
    Trained(Snapshot),
}

#[derive(Debug, Default)]
pub struct Policy(Source);

impl Policy {
    pub fn load(bytes: &[u8], now: i64, lead_seconds: i64) -> Result<Self, ModelError> {
        let model: Snapshot = serde_json::from_slice(bytes)?;
        if model.version != 1
            || !(1..=25).contains(&model.lead_hours)
            || lead_seconds.abs_diff(i64::from(model.lead_hours) * 3600) > 1800
            || model.trained_at > now
            || now.saturating_sub(model.trained_at) > 7 * 86400
            || [&model.wind, &model.precip, &model.snow]
                .into_iter()
                .flatten()
                .any(|curve| !curve.valid())
        {
            return Err(ModelError::Invalid);
        }
        Ok(Self(Source::Trained(model)))
    }

    pub fn description(&self) -> String {
        match &self.0 {
            Source::Thresholds => "forecast thresholds".into(),
            Source::Trained(model) => {
                let names = [&model.wind, &model.precip, &model.snow].map(|curve| {
                    curve
                        .as_ref()
                        .map_or(&Estimator::Threshold, |c| &c.estimator)
                });
                format!(
                    "model {} wind/precip/snow {names:?}, rain by forecast threshold",
                    model.trained_at
                )
            }
        }
    }

    pub(super) fn metrics(&self, outlook: Outlook) -> Vec<Metric> {
        let model = match &self.0 {
            Source::Thresholds => None,
            Source::Trained(snapshot) => Some(snapshot),
        };
        // Always require appreciable forecast weather, including when using a trained curve.
        let inputs = [
            (
                Metric::WindSpeed,
                outlook.wind.map(|wind| wind.knots as f64),
                15.0 / 1.15078,
                1.,
                model.and_then(|m| m.wind.as_ref()),
            ),
            (
                Metric::PrecipAmt,
                outlook.liquid_inches,
                0.1,
                100.,
                model.and_then(|m| m.precip.as_ref()),
            ),
            // The precipitation curve includes frozen precipitation and cannot predict rain alone.
            (Metric::RainAmt, outlook.rain_inches, 0.1, 100., None),
            (
                Metric::SnowAmt,
                outlook.snow_inches,
                0.5,
                10.,
                model.and_then(|m| m.snow.as_ref()),
            ),
        ];
        inputs
            .into_iter()
            .filter_map(|(metric, value, minimum, scale, curve)| {
                let value = value?;
                (value.is_finite()
                    && value >= minimum
                    && curve.is_none_or(|c| c.active((value * scale).round() as usize)))
                .then_some(metric)
            })
            .collect()
    }
}
