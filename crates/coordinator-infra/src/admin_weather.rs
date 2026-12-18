//! Weather discovery uses the oracle's settlement eligibility and the requested forecast window.
use std::{collections::HashMap, sync::Arc, time::Duration};

use anyhow::ensure;
use coordinator_core::request_context::ParentRequestId;
use serde::Deserialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub use coordinator_core::admin_weather::{
    Candidate, Discovery, EligibleStation, FilterError, Filters, Forecast, Window,
};

use super::refresh_cache::{Cached, RefreshCache};

#[derive(Debug, Deserialize)]
struct DiscoveryForecasts {
    stations: Vec<EligibleStation>,
    forecasts: Vec<Forecast>,
}

pub struct WeatherDiscovery {
    http: reqwest::Client,
    base: String,
    cache: Arc<RefreshCache<Window, Discovery>>,
}

impl WeatherDiscovery {
    pub fn new(base: &str) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(30))
                .build()?,
            base: base.trim_end_matches('/').to_owned(),
            cache: Arc::new(RefreshCache::new()),
        })
    }

    /// Prepare tomorrow's default view before an operator opens the page.
    /// The minute tick refreshes near expiry and follows the UTC date rollover.
    pub fn spawn_refresher(self: &Arc<Self>, tracker: &TaskTracker, cancel: CancellationToken) {
        let service = self.clone();
        tracker.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => {
                        if let Ok(window) = Filters::default().window(OffsetDateTime::now_utc()) {
                            let fetcher = service.clone();
                            service.cache.refresh(window.clone(), Duration::from_secs(240), move || async move {
                                tokio::time::timeout(Duration::from_secs(60), fetcher.fetch(&window)).await?
                            });
                        }
                    }
                }
            }
        });
    }

    pub async fn read(self: &Arc<Self>, window: Window) -> Cached<Discovery> {
        let service = self.clone();
        self.cache
            .get(
                window.clone(),
                Duration::from_secs(300),
                Duration::from_millis(1500),
                move || async move {
                    tokio::time::timeout(Duration::from_secs(60), service.fetch(&window)).await?
                },
            )
            .await
    }

    pub async fn eligible(&self, window: &Window) -> anyhow::Result<Vec<EligibleStation>> {
        ensure!(
            (1..=31).contains(&window.history_days),
            "History must be 1–31 days"
        );
        let hours = (window.end - window.start).whole_hours().clamp(1, 24);
        let stations: Vec<EligibleStation> = self
            .http
            .get(format!("{}/stations/eligible", self.base))
            .query(&[
                ("days", i64::from(window.history_days)),
                ("window_hours", hours),
            ])
            .parent_request_id()
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        // The endpoint checks coverage starting now; the UI must check its future window too.
        Ok(stations
            .into_iter()
            .filter(|s| {
                OffsetDateTime::parse(&s.forecast_through, &Rfc3339)
                    .is_ok_and(|through| through >= window.end)
            })
            .collect())
    }

    pub async fn window_compatibility(
        &self,
        stations: &[String],
        start: OffsetDateTime,
        end: OffsetDateTime,
        metrics: &[String],
    ) -> anyhow::Result<crate::oracle_weather::WindowCompatibilityReport> {
        let mut query = vec![
            ("station_ids", stations.join(",")),
            ("start", start.format(&Rfc3339)?),
            ("end", end.format(&Rfc3339)?),
        ];
        if !metrics.is_empty() {
            query.push(("metrics", metrics.join(",")));
        }
        Ok(self
            .http
            .get(format!("{}/stations/window-compatibility", self.base))
            .query(&query)
            .parent_request_id()
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn fetch(&self, window: &Window) -> anyhow::Result<Discovery> {
        let response: DiscoveryForecasts = self
            .http
            .get(format!("{}/stations/eligible/forecasts", self.base))
            .query(&[
                ("days", window.history_days.to_string()),
                ("start", window.start.format(&Rfc3339)?),
                ("end", window.end.format(&Rfc3339)?),
            ])
            .parent_request_id()
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            response.stations.len() <= 5000,
            "Oracle returned too many eligible stations"
        );
        // Keep the future-window check here as well as in Oracle. Creation always
        // rechecks the original eligible endpoint instead of trusting this cache.
        let eligible: Vec<_> = response
            .stations
            .into_iter()
            .filter(|station| {
                OffsetDateTime::parse(&station.forecast_through, &Rfc3339)
                    .is_ok_and(|through| through >= window.end)
            })
            .collect();
        let mut forecasts: HashMap<String, Vec<Forecast>> = HashMap::new();
        for forecast in response.forecasts {
            forecasts
                .entry(forecast.station_id.clone())
                .or_default()
                .push(forecast);
        }
        let eligible_count = eligible.len();
        let candidates: Vec<_> = eligible
            .into_iter()
            .filter_map(|eligible| {
                let rows = forecasts.get(&eligible.station.station_id)?;
                let sum_opt = |field: fn(&Forecast) -> Option<f64>| {
                    let vals: Vec<f64> = rows
                        .iter()
                        .filter_map(|f| field(f).filter(|v| v.is_finite()))
                        .collect();
                    (!vals.is_empty()).then(|| vals.into_iter().sum())
                };
                Some(Candidate {
                    eligible,
                    high: rows.iter().map(|f| f.temp_high).max()?,
                    low: rows.iter().map(|f| f.temp_low).min()?,
                    wind_knots: rows.iter().filter_map(|f| f.wind_speed).max(),
                    rain_chance: rows.iter().filter_map(|f| f.precip_chance).max(),
                    precip_amt: sum_opt(|f| f.precip_amt),
                    snow_amt: sum_opt(|f| f.snow_amt),
                    mix_amt: sum_opt(|f| f.mix_amt),
                    forecasts: rows.clone(),
                })
            })
            .collect();
        Ok(Discovery {
            missing_forecasts: eligible_count - candidates.len(),
            candidates,
            eligible_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovery_requires_future_coverage_and_preserves_unknown_weather() {
        use axum::{extract::Query, routing::get, Json, Router};
        use serde_json::json;
        let app = Router::new().route("/stations/eligible/forecasts", get(|Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(query["days"], "3");
            assert_eq!(query["start"], "2026-10-03T00:00:00Z");
            assert_eq!(query["end"], "2026-10-04T00:00:00Z");
            Json(json!({
                "stations": [
                    {"station_id":"KSEA","station_name":"Seattle","state":"WA","iata_id":"SEA","latitude":47.45,"longitude":-122.3,"clean_days":3,"days_checked":3,"last_report":"2026-10-02T10:00:00Z","forecast_through":"2026-10-05T00:00:00Z"},
                    {"station_id":"KPDX","station_name":"Portland","state":"OR","iata_id":"PDX","latitude":45.58,"longitude":-122.6,"clean_days":3,"days_checked":3,"last_report":"2026-10-02T10:00:00Z","forecast_through":"2026-10-03T00:00:00Z"}
                ],
                "forecasts": [
                    {"station_id":"KSEA", "temp_high":68, "temp_low":50, "precip_phase":"dry"},
                    {"station_id":"KPDX", "temp_high":95, "temp_low":50, "precip_phase":"rain"},
                    {"station_id":"KORD", "temp_high":100, "temp_low":30, "precip_phase":"snow"}
                ]
            }))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let service = WeatherDiscovery::new(&url).unwrap();
        let now = OffsetDateTime::parse("2026-10-02T10:00:00Z", &Rfc3339).unwrap();
        let window = Filters::default().window(now).unwrap();
        let data = service.fetch(&window).await.unwrap();
        assert_eq!(data.eligible_count, 1);
        assert_eq!(data.candidates[0].wind_knots, None);
        assert_eq!(data.candidates[0].rain_chance, None);
        assert_eq!(data.candidates[0].forecasts[0].precip_phase, Some(0.0));
        assert_eq!(
            Filters {
                location: "washington".into(),
                ..Default::default()
            }
            .select(&data)
            .unwrap()
            .len(),
            0
        );
        assert_eq!(
            Filters {
                location: "wa".into(),
                ..Default::default()
            }
            .select(&data)
            .unwrap()
            .len(),
            1
        );
        assert!(Filters {
            near: "KPDX".into(),
            ..Default::default()
        }
        .select(&data)
        .is_err());
        let mut other_history = window.clone();
        other_history.history_days = 30;
        assert_ne!(window, other_history);
        server.abort();
    }

    #[tokio::test]
    async fn discovery_negotiates_and_decodes_compressed_oracle_responses() {
        use axum::{
            http::{header, HeaderMap},
            routing::get,
            Router,
        };
        // Gzip of {"stations":[],"forecasts":[]}; the wire body must be decoded
        // before JSON parsing. Without gzip support this regression fails.
        const BODY: &[u8] = &[
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 171, 86, 42, 46, 73, 44, 201, 204, 207, 43, 86, 178,
            138, 142, 213, 81, 74, 203, 47, 74, 77, 78, 44, 46, 1, 115, 107, 1, 222, 124, 41, 140,
            30, 0, 0, 0,
        ];
        let app = Router::new().route(
            "/stations/eligible/forecasts",
            get(|headers: HeaderMap| async move {
                assert!(headers[header::ACCEPT_ENCODING]
                    .to_str()
                    .unwrap()
                    .split(',')
                    .any(|encoding| encoding.trim() == "gzip"));
                (
                    [
                        (header::CONTENT_ENCODING, "gzip"),
                        (header::CONTENT_TYPE, "application/json"),
                    ],
                    BODY,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service =
            WeatherDiscovery::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let window = Filters::default()
            .window(OffsetDateTime::now_utc())
            .unwrap();
        let data = service.fetch(&window).await.unwrap();
        assert_eq!(data.eligible_count, 0);
        assert!(data.candidates.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn warmer_prepares_default_view_and_stops_on_shutdown() {
        use axum::{routing::get, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = Router::new().route(
            "/stations/eligible/forecasts",
            get(move || {
                let observed = observed.clone();
                async move {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({"stations":[],"forecasts":[]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Arc::new(
            WeatherDiscovery::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap(),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let tracker = TaskTracker::new();
        let cancel = CancellationToken::new();
        service.spawn_refresher(&tracker, cancel.clone());
        let window = Filters::default()
            .window(OffsetDateTime::now_utc())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while service.cache.peek(&window).is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(service.read(window).await.latest.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cancel.cancel();
        tracker.close();
        tokio::time::timeout(Duration::from_secs(1), tracker.wait())
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_bulk_discovery_is_not_replaced_by_partial_or_unverified_data() {
        use axum::{http::StatusCode, routing::get, Router};
        let app = Router::new().route(
            "/stations/eligible/forecasts",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Arc::new(
            WeatherDiscovery::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap(),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let window = Filters::default()
            .window(OffsetDateTime::now_utc())
            .unwrap();
        let data = service.read(window).await;
        assert!(data.latest.is_none());
        assert!(!data.refreshing);
        server.abort();
    }

    #[test]
    fn half_day_windows_are_aligned_and_invalid_windows_are_rejected() {
        let now = OffsetDateTime::parse("2026-10-02T10:00:00Z", &Rfc3339).unwrap();
        let filters = Filters {
            day: "2026-10-03".into(),
            window: "day".into(),
            ..Default::default()
        };
        let window = filters.window(now).unwrap();
        assert_eq!(window.start.hour(), 12);
        assert_eq!((window.end - window.start).whole_hours(), 12);
        assert!(Filters {
            day: "2026-10-01".into(),
            ..Default::default()
        }
        .window(now)
        .is_err());
        assert!(Filters {
            window: "arbitrary".into(),
            ..Default::default()
        }
        .window(now)
        .is_err());
    }

    #[tokio::test]
    async fn window_compatibility_decodes_real_oracle_response() {
        use axum::{routing::get, Json, Router};
        let app = Router::new().route(
            "/stations/window-compatibility",
            get(|| async {
                Json(serde_json::json!({
                    "source": "noaa_weather",
                    "requested_window": {
                        "start": "2026-12-18T06:00:00Z",
                        "end": "2026-12-19T06:00:00Z",
                        "station_ids": ["KORD", "KDEN"],
                        "metrics": ["precip_amt", "snow_amt"]
                    },
                    "evaluated_at": "2026-12-18T04:00:00Z",
                    "forecasts": [
                        {"station_id": "KORD", "metric": "precip_amt", "unit": "inches", "baseline_available": true, "baseline": 0.2, "reason": null, "native_intervals": []},
                        {"station_id": "KORD", "metric": "snow_amt", "unit": "inches", "baseline_available": true, "baseline": 1.0, "reason": null, "native_intervals": []},
                        {"station_id": "KDEN", "metric": "precip_amt", "unit": "inches", "baseline_available": true, "baseline": 0.0, "reason": null, "native_intervals": []},
                        {"station_id": "KDEN", "metric": "snow_amt", "unit": "inches", "baseline_available": false, "baseline": null, "reason": "native forecast value is missing", "native_intervals": []}
                    ],
                    "observations": "pending",
                    "stations": [
                        {"station_id": "KORD", "fixed_hour_precipitation_source": "recently_observed", "mrms_precipitation_source": "recently_observed", "climate_snow_source": "recently_observed"},
                        {"station_id": "KDEN", "fixed_hour_precipitation_source": "unknown", "mrms_precipitation_source": "unknown", "climate_snow_source": "unknown"}
                    ],
                    "settlement_ready": false,
                    "precipitation_capability_warning": null,
                    "notice": "Forecast compatibility is provisional."
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service =
            WeatherDiscovery::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let start = OffsetDateTime::parse("2026-12-18T06:00:00Z", &Rfc3339).unwrap();
        let end = OffsetDateTime::parse("2026-12-19T06:00:00Z", &Rfc3339).unwrap();
        let metrics = vec!["precip_amt".to_string(), "snow_amt".to_string()];
        let report = service
            .window_compatibility(
                &["KORD".to_string(), "KDEN".to_string()],
                start,
                end,
                &metrics,
            )
            .await
            .unwrap();
        assert!(report.is_station_compatible("KORD", &metrics));
        let kden_reasons = report.incompatibility_reasons("KDEN", &metrics);
        assert!(
            kden_reasons
                .iter()
                .any(|r| r.contains("native forecast value is missing")),
            "{kden_reasons:?}"
        );
        assert!(
            kden_reasons
                .iter()
                .any(|r| r.contains("no recent RCC-ACIS snowfall capability")),
            "{kden_reasons:?}"
        );
        assert!(
            kden_reasons
                .iter()
                .any(|r| r.contains("no recent MRMS precipitation capability")),
            "{kden_reasons:?}"
        );
        server.abort();
    }
}
