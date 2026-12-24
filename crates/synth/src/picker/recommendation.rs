//! Synth owns transport and the only write to the scenario. Limit the shortlist to
//! one compatibility request, even when every station reports rain.
use super::{
    oracle::{Forecast, OracleClient, COMPATIBILITY_BATCH},
    score::{self, Picked, Scored},
    Mode, PickerConfig,
};
use crate::scenarios::ScenarioConfig;
use coordinator_weather::{
    regional::{Bulletins, RegionalDraft, Station},
    Draft, Outlook, Policy, Recommendation, Wind,
};
use std::collections::{HashMap, HashSet};
use time::{format_description::well_known::Rfc3339, Duration, UtcOffset};

pub(super) struct Selection {
    pub name: Option<String>,
    pub picked: Vec<Picked>,
    pub fields: Vec<String>,
    pub explanation: String,
}

fn read_snapshot(path: std::path::PathBuf, limit: usize) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let file = std::fs::File::open(path)?;
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= limit, "oversized snapshot");
    Ok(bytes)
}

async fn bulletins(settings: &PickerConfig, start: time::OffsetDateTime) -> Bulletins {
    let Some(path) = settings.bulletin_file.clone() else {
        return Bulletins::default();
    };
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Bulletins> {
        let bytes = read_snapshot(path, 4 * 1024 * 1024)?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        Bulletins::load(&bytes, now, start.unix_timestamp())
            .ok_or_else(|| anyhow::anyhow!("invalid or stale bulletin file"))
    })
    .await;
    match result {
        Ok(Ok(areas)) => areas,
        Ok(Err(error)) => {
            log::warn!("Using local forecasts without area guidance: {error}");
            Bulletins::default()
        }
        Err(error) => {
            log::warn!("Area guidance task failed: {error}");
            Bulletins::default()
        }
    }
}

async fn policy(settings: &PickerConfig, start: time::OffsetDateTime) -> Policy {
    let Some(path) = settings.recommendation_file.clone() else {
        return Policy::default();
    };
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Policy> {
        let bytes = read_snapshot(path, 32768)?;
        let now = time::OffsetDateTime::now_utc();
        Ok(Policy::load(
            &bytes,
            now.unix_timestamp(),
            (start - now).whole_seconds(),
        )?)
    })
    .await;
    match result {
        Ok(Ok(policy)) => policy,
        error => {
            log::warn!("Using forecast thresholds after model load failed: {error:?}");
            Policy::default()
        }
    }
}

fn outlook(rows: &[&Forecast], delay: u64) -> Outlook {
    let total = |required_delay, get: fn(&Forecast) -> Option<f64>| {
        if delay < required_delay {
            return None;
        }
        rows.iter()
            .map(|r| get(r).filter(|n| n.is_finite() && *n >= 0.))
            .sum::<Option<f64>>()
    };
    Outlook {
        wind: Wind::peak(rows.iter().filter_map(|row| {
            Some(Wind {
                knots: row.wind_speed?,
                from_degrees: row.wind_direction,
            })
        })),
        liquid_inches: total(7200, |r| r.precip_amt),
        rain_inches: total(7200, |r| r.rain_amt),
        snow_inches: total(21600, |r| r.snow_amt),
    }
}

impl OracleClient {
    pub(super) async fn recommend(
        &self,
        settings: &PickerConfig,
        ranked: &[Scored],
        forecasts: &[Forecast],
        config: &ScenarioConfig,
        count: usize,
    ) -> anyhow::Result<Selection> {
        let start = config
            .observation_start
            .ok_or_else(|| anyhow::anyhow!("missing climate day"))?
            .to_offset(UtcOffset::UTC);
        anyhow::ensure!(
            start.time() == time::macros::time!(6:00),
            "expected 06 UTC climate day"
        );
        let policy = policy(settings, start).await;
        let mut periods: HashMap<&str, Vec<&Forecast>> = HashMap::new();
        for row in forecasts {
            periods.entry(&row.station_id).or_default().push(row);
        }
        let forecasts: HashMap<_, _> = periods
            .into_iter()
            .map(|(id, rows)| (id, outlook(&rows, config.signing_delay_secs)))
            .collect();
        let event = if settings.mode == Mode::Regional {
            let stations = ranked.iter().filter_map(|s| {
                let station = &s.station;
                if station.coverage.as_ref()?.missed_report() {
                    return None;
                }
                Some(Station {
                    id: &station.station_id,
                    state: &station.state,
                    location: station.location()?,
                    high_f: s.weather.high_f,
                    low_f: s.weather.low_f,
                    outlook: *forecasts.get(station.station_id.as_str())?,
                })
            });
            let areas = bulletins(settings, start).await;
            RegionalDraft::detect_with_bulletins(
                &policy,
                stations,
                count,
                COMPATIBILITY_BATCH,
                settings.cluster_km,
                &areas,
            )
        } else {
            None
        };
        // Space the shortlist before the oracle limit can crowd out distant stations.
        let daily = score::spread(ranked, COMPATIBILITY_BATCH)
            .into_iter()
            .filter_map(|s| {
                let outlook = *forecasts.get(s.station_id.as_str())?;
                Some((s.station_id, outlook))
            })
            .collect::<Vec<_>>();
        let draft = Draft::assess(&policy, daily.iter().cloned());
        let (ids, requested) = compatibility_query(event.as_ref(), &daily, &draft);
        let report = if requested.is_empty() {
            None
        } else {
            match self
                .compatibility_batch(
                    ids,
                    &start.format(&Rfc3339)?,
                    &(start + Duration::DAY).format(&Rfc3339)?,
                    &requested.join(","),
                )
                .await
            {
                Ok(report) => Some(report),
                Err(error) => {
                    log::warn!(
                        "Omitting precipitation, rain and snow without compatibility: {error:#}"
                    );
                    None
                }
            }
        };
        let (name, slate, evidence) = match event.and_then(|group| group.confirm(report.as_ref())) {
            Some(event) => (Some(event.name), event.recommendation, event.evidence),
            // Draft::confirm requires explicit evidence for each station and field.
            None => (
                None,
                daily_slate(draft, report.as_ref(), count)?,
                String::new(),
            ),
        };
        let mut seen = HashSet::new();
        let candidates = ranked
            .iter()
            .filter(|s| slate.admits(&s.station.station_id) && seen.insert(&s.station.station_id))
            .cloned()
            .collect::<Vec<_>>();
        let fields = slate.fields();
        let label = name.as_deref().unwrap_or("Daily forecast");
        let explanation = format!(
            "{label}. {evidence}Shared fields {} using {}.",
            fields.join(", "),
            policy.description()
        );
        Ok(Selection {
            // A confirmed regional slate is already bounded by the event radius.
            picked: score::spread(&candidates, count),
            explanation,
            fields,
            name,
        })
    }
}

/// Give the regional event first use of the single oracle batch. Fill spare slots
/// with daily alternatives in case the defining weather cannot be confirmed.
fn compatibility_query(
    event: Option<&RegionalDraft>,
    daily: &[(String, Outlook)],
    draft: &Draft,
) -> (String, Vec<String>) {
    let mut ids = event.map(RegionalDraft::ids).unwrap_or_default();
    let mut requested = event.map(RegionalDraft::requested).unwrap_or_default();
    if ids.len() < COMPATIBILITY_BATCH && (event.is_none() || !requested.is_empty()) {
        for (id, _) in daily {
            if !ids.contains(&id.as_str()) {
                ids.push(id);
                if ids.len() == COMPATIBILITY_BATCH {
                    break;
                }
            }
        }
        for metric in draft.requested() {
            if !requested.contains(&metric) {
                requested.push(metric);
            }
        }
    }
    (ids.join(","), requested)
}

fn daily_slate(
    draft: Draft,
    report: Option<&coordinator_core::oracle::WindowCompatibilityReport>,
    count: usize,
) -> anyhow::Result<Recommendation> {
    draft.confirm(report).recommend(count).ok_or_else(|| {
        anyhow::anyhow!("not enough distinct eligible stations for {count} recommendations")
    })
}

/// Read-only. No database, coordinator client, credentials or payment machinery.
#[derive(serde::Serialize)]
pub struct Preview {
    #[serde(with = "time::serde::rfc3339")]
    pub start: time::OffsetDateTime,
    pub name: Option<String>,
    pub stations: Vec<String>,
    pub fields: Vec<String>,
    pub explanation: String,
}

impl OracleClient {
    pub async fn preview(
        &self,
        start: time::OffsetDateTime,
        count: usize,
        recommendation_file: Option<std::path::PathBuf>,
        bulletin_file: Option<std::path::PathBuf>,
    ) -> anyhow::Result<Preview> {
        anyhow::ensure!(
            (3..=COMPATIBILITY_BATCH).contains(&count),
            "invalid regional station count"
        );
        let settings = PickerConfig {
            mode: Mode::Regional,
            recommendation_file,
            bulletin_file,
            ..Default::default()
        };
        let end = start + Duration::DAY;
        let (stations, forecasts) = self
            .eligible_forecasts(settings.eligible_days, start, end)
            .await?
            .ok_or_else(|| anyhow::anyhow!("forecast discovery unavailable for {start}"))?;
        let now = time::OffsetDateTime::now_utc();
        let (current, stale): (Vec<_>, Vec<_>) = stations.into_iter().partition(|station| {
            station.coverage.as_ref().is_some_and(|coverage| {
                coverage.current(settings.eligible_days, 24, now)
                    && coverage.forecast_through >= end
            })
        });
        let (safe, _) = score::avoid_storms(
            score::weather(&current, &forecasts),
            &score::weather(&stale, &forecasts),
            &settings.storm,
        );
        let ranked = score::rank(
            score::scale(safe, &settings.weights),
            settings.prefer_known_airports,
        );
        if ranked.len() < count {
            return Ok(Preview {
                start,
                name: None,
                fields: vec![],
                stations: vec![],
                explanation: format!(
                    "Only {} safe stations have forecast coverage.",
                    ranked.len()
                ),
            });
        }
        let config = ScenarioConfig {
            observation_start: Some(start),
            observation_window_secs: 86400,
            signing_delay_secs: 21600,
            ..Default::default()
        };
        let selection = self
            .recommend(&settings, &ranked, &forecasts, &config, count)
            .await?;
        Ok(Preview {
            start,
            name: selection.name,
            fields: selection.fields,
            stations: selection.picked.into_iter().map(|p| p.station_id).collect(),
            explanation: selection.explanation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::forecast;
    use super::outlook;

    #[test]
    fn wet_totals_require_complete_amounts_and_time_to_sign() {
        let mut first = forecast("KBOS", 30, 40, 15, 100);
        first.precip_amt = Some(0.25);
        first.rain_amt = Some(0.125);
        first.snow_amt = Some(0.5);
        let mut second = first.clone();
        let rows = [&first, &second];
        let early = outlook(&rows, 7199);
        assert_eq!(
            (early.liquid_inches, early.rain_inches, early.snow_inches),
            (None, None, None)
        );
        let liquid = outlook(&rows, 7200);
        assert_eq!(
            (liquid.liquid_inches, liquid.rain_inches, liquid.snow_inches),
            (Some(0.5), Some(0.25), None)
        );
        assert_eq!(outlook(&rows, 21600).snow_inches, Some(1.0));
        for invalid in [None, Some(-1.), Some(f64::NAN)] {
            second.rain_amt = invalid;
            let mixed = outlook(&[&first, &second], 21600);
            assert_eq!(
                (mixed.liquid_inches, mixed.rain_inches, mixed.snow_inches),
                (Some(0.5), None, Some(1.0))
            );
        }
    }
}
