//! Visitor logs for the operator's Visitors page, read from Loki's `query_range` through a
//! Grafana-shaped route. Only the fixed queries of [`Search::query`] are sent, built from
//! validated values; there is no way to send other LogQL.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure};
use futures::future::join_all;
use serde_json::Value;

pub use coordinator_core::visitor_logs::{
    build_friction_report, build_report, fields, parse_answer, parse_line, source_name, strip_ansi,
    valid_rid, valid_sid, FrictionReport, FrictionSession, Kind, LogLine, LogsQueryError,
    Percentiles, Report, RouteTiming, Search, SearchError, Session, SessionKey, Source,
    VisitorLogsView, Window, LINE_LIMIT, SLOW_MS,
};

use coordinator_config::LogsSettings;

/// Bytes read of one answer.
const MAX_BODY: usize = 1024 * 1024;
/// How long a search's answer is reused.
const CACHE_TTL: Duration = Duration::from_secs(30);
const CACHE_KEYS: usize = 32;
/// The whole search, follow-up queries included.
const SEARCH_BUDGET: Duration = Duration::from_millis(4500);
/// Addresses whose edge lines are fetched for a session or user search.
const FOLLOW_UP_ADDRESSES: usize = 2;

type CacheKey = (Search, Window);

pub struct VisitorLogs {
    client: Option<reqwest::Client>,
    query_url: String,
    explore_url: Option<String>,
    /// Why configured logs cannot be read.
    pub configuration_error: Option<String>,
    cache: Mutex<HashMap<CacheKey, (Instant, Arc<Report>)>>,
}

impl VisitorLogs {
    pub fn from_settings(settings: &LogsSettings) -> Self {
        let mut logs = Self {
            client: None,
            query_url: String::new(),
            explore_url: settings
                .explore_url
                .as_deref()
                .filter(|url| safe_base(url).is_ok())
                .map(|url| url.trim_end_matches('/').to_owned()),
            configuration_error: None,
            cache: Mutex::new(HashMap::new()),
        };
        let Some(url) = settings.url.as_deref() else {
            return logs;
        };
        match safe_base(url).and_then(|_| {
            Ok(reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(4))
                .build()?)
        }) {
            Ok(client) => {
                logs.client = Some(client);
                logs.query_url = format!("{}{}", url.trim_end_matches('/'), settings.query_path);
            }
            Err(error) => {
                log::warn!("Visitor logs are unavailable: {error}");
                logs.configuration_error = Some(error.to_string());
            }
        }
        logs
    }

    pub fn configured(&self) -> bool {
        self.client.is_some()
    }

    /// Pure template-facing view of this visitor log configuration.
    pub fn view(&self) -> VisitorLogsView {
        VisitorLogsView {
            configured: self.configured(),
            configuration_error: self.configuration_error.clone(),
            explore_url: self.explore_url.clone(),
        }
    }

    /// An "Open in Explore" link for `rid`, when an Explore base is set.
    pub fn explore_rid(&self, rid: &str, window: Window) -> Option<String> {
        self.view().explore_rid(rid, window)
    }

    /// An Explore link for a search's own query.
    pub fn explore_search(&self, search: &Search, window: Window) -> Option<String> {
        self.view().explore_search(search, window)
    }

    /// Recent real browser sessions showing friction (JS errors, HTMX 4xx/5xx, failed auth/pay
    /// marks, or starting payment without finishing) so operators can drill straight into them.
    pub async fn recent_friction_sessions(
        &self,
        window: Window,
        include_synthetic: bool,
    ) -> Result<FrictionReport, SearchError> {
        let client = self.client.as_ref().ok_or(SearchError::NotConfigured)?;
        let started = Instant::now();
        let end = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
        let start = end - i128::from(window.seconds()) * 1_000_000_000;
        let query = r#"{job="application-journal"} |= "ui_event" |~ "ev=(js_error|mark|htmx)""#;
        let lines = tokio::time::timeout(SEARCH_BUDGET, self.query(client, query, (start, end)))
            .await
            .map_err(|_| SearchError::TimedOut)?
            .map_err(|error| {
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(reqwest::Error::is_timeout)
                }) {
                    SearchError::TimedOut
                } else {
                    SearchError::Failed(error.to_string())
                }
            })?;
        let truncated = lines.len() >= LINE_LIMIT;
        let mut report = build_friction_report(lines, include_synthetic);
        report.truncated = truncated;
        report.took = started.elapsed();
        Ok(report)
    }

    /// The report for `search` over `window`, reused for [`CACHE_TTL`].
    pub async fn search(
        &self,
        search: &Search,
        window: Window,
    ) -> Result<Arc<Report>, SearchError> {
        let client = self.client.as_ref().ok_or(SearchError::NotConfigured)?;
        let key = (search.clone(), window);
        if let Some((at, report)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            if at.elapsed() < CACHE_TTL {
                return Ok(report.clone());
            }
        }
        let started = Instant::now();
        let end = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
        let start = end - i128::from(window.seconds()) * 1_000_000_000;
        let range = (start, end);
        let first = tokio::time::timeout(SEARCH_BUDGET, self.query(client, &search.query(), range))
            .await
            .map_err(|_| SearchError::TimedOut)?
            .map_err(|error| {
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(reqwest::Error::is_timeout)
                }) {
                    SearchError::TimedOut
                } else {
                    SearchError::Failed(error.to_string())
                }
            })?;
        let mut truncated = first.len() >= LINE_LIMIT;
        let mut lines = first;
        let mut edge_missing = false;
        // Session and user searches read only app lines; the edge's lines for the same
        // addresses add geo, client class and the user agent.
        if matches!(search, Search::Sid(_) | Search::User(_)) {
            let mut addresses: Vec<IpAddr> = Vec::new();
            for line in lines.iter().rev() {
                if line.downstream() {
                    continue;
                }
                if let Some(ip) = line.get("ip").and_then(|ip| ip.parse::<IpAddr>().ok()) {
                    if !addresses.contains(&ip) {
                        addresses.push(ip);
                    }
                }
                if addresses.len() >= FOLLOW_UP_ADDRESSES {
                    break;
                }
            }
            let remaining = SEARCH_BUDGET.saturating_sub(started.elapsed());
            let follow_ups = join_all(addresses.into_iter().map(|ip| {
                let query = Search::Ip(ip).query();
                async move { self.query(client, &query, range).await }
            }));
            match tokio::time::timeout(remaining, follow_ups).await {
                Ok(results) => {
                    for result in results {
                        match result {
                            Ok(more) => {
                                truncated |= more.len() >= LINE_LIMIT;
                                lines.extend(
                                    more.into_iter().filter(|line| line.kind == Kind::Access),
                                );
                            }
                            Err(_) => edge_missing = true,
                        }
                    }
                }
                Err(_) => edge_missing = true,
            }
        }
        let mut report = build_report(lines, Some(search));
        report.truncated = truncated;
        report.edge_missing = edge_missing;
        report.took = started.elapsed();
        let report = Arc::new(report);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= CACHE_KEYS {
            cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
            if cache.len() >= CACHE_KEYS {
                cache.clear();
            }
        }
        cache.insert(key, (Instant::now(), report.clone()));
        Ok(report)
    }

    async fn query(
        &self,
        client: &reqwest::Client,
        query: &str,
        (start, end): (i128, i128),
    ) -> anyhow::Result<Vec<LogLine>> {
        let (start, end, limit) = (start.to_string(), end.to_string(), LINE_LIMIT.to_string());
        let mut response = client
            .get(&self.query_url)
            .query(&[
                ("query", query),
                ("start", start.as_str()),
                ("end", end.as_str()),
                ("limit", limit.as_str()),
                ("direction", "backward"),
            ])
            .send()
            .await?
            .error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                body.len() + chunk.len() <= MAX_BODY,
                "The logs answer is larger than 1 MiB"
            );
            body.extend_from_slice(&chunk);
        }
        let answer: Value = serde_json::from_slice(&body)?;
        Ok(parse_answer(&answer)?)
    }
}

/// An HTTPS base URL (HTTP only on loopback) without credentials, query or fragment.
fn safe_base(url: &str) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url)?;
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback),
        "logs need HTTPS outside loopback"
    );
    ensure!(
        parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "the logs URL must not contain credentials, a query, or a fragment"
    );
    if parsed.host_str().is_none() {
        return Err(anyhow!("the logs URL has no host"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
