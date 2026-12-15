//! Anonymous hourly browser telemetry rollups and UX funnel reporting for `/admin/visitors`.
//!
//! Stores strictly aggregate `(hour_ts, kind, key, count)` counters in SQLite — zero IPs,
//! zero session ids, zero request ids, zero user keys, and zero raw input values. Every
//! key is scrubbed and path-normalized before buffering.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::Instant,
};

use sqlx::Row;
use time::{Duration, OffsetDateTime};

use super::{CompetitionStore, Coordinator};
use crate::Error;
use coordinator_infra::db::DatabaseWriteError;

/// Distinct `(hour, kind, key)` buckets held in memory before folding new keys into `(other)`.
const MAX_PENDING_BUCKETS: usize = 2_000;
/// Maximum distinct keys stored per `(hour_ts, kind)` bucket; excess keys fold into `(other)`.
const MAX_KEYS_PER_HOUR_KIND: usize = 64;
/// Overflow key name when per-`(hour_ts, kind)` distinct-key cap is reached.
const OVERFLOW_KEY: &str = "(other)";
/// Flush in-memory counters to SQLite after this many events accumulate or this interval passes.
const FLUSH_EVENT_THRESHOLD: u64 = 100;
const FLUSH_INTERVAL_SECS: u64 = 15;
/// Retention window for anonymous hourly rollups.
const RETENTION_DAYS: i64 = 31;
/// Top Pareto rows returned per defect category.
const MAX_PARETO_ROWS: usize = 15;

pub use coordinator_core::admin_reports::ux::{
    floor_hour, is_known_mark, normalize_path, UxAndonSummary, UxBucket, UxReport, UxWindow,
    KNOWN_MARKS,
};

/// In-memory buffer coalescing anonymous rollup increments before periodic/on-read SQLite flush.
pub struct TelemetryRollupBuffer {
    inner: Mutex<BufferState>,
}

struct BufferState {
    counts: HashMap<(i64, String, String), u64>,
    pending_events: u64,
    last_flush: Instant,
}

impl Default for TelemetryRollupBuffer {
    fn default() -> Self {
        Self {
            inner: Mutex::new(BufferState {
                counts: HashMap::new(),
                pending_events: 0,
                last_flush: Instant::now(),
            }),
        }
    }
}

impl TelemetryRollupBuffer {
    /// Increment one `(hour, kind, key)` bucket in memory. Returns `true` when enough events
    /// or time have elapsed that the caller should kick off a background SQLite flush.
    pub fn record(&self, ts_secs: i64, kind: &str, key: &str) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        let hour = floor_hour(ts_secs);
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        let mut bucket_key = (
            hour,
            kind.to_owned(),
            key.chars().take(120).collect::<String>(),
        );
        if !guard.counts.contains_key(&bucket_key) {
            let distinct_for_kind = guard
                .counts
                .keys()
                .filter(|(h, k, _)| *h == hour && k == kind)
                .count();
            if distinct_for_kind >= MAX_KEYS_PER_HOUR_KIND
                || guard.counts.len() >= MAX_PENDING_BUCKETS
            {
                bucket_key.2 = OVERFLOW_KEY.to_owned();
                if !guard.counts.contains_key(&bucket_key)
                    && guard.counts.len() >= MAX_PENDING_BUCKETS
                {
                    return guard.pending_events >= FLUSH_EVENT_THRESHOLD;
                }
            }
        }
        *guard.counts.entry(bucket_key).or_insert(0) += 1;
        guard.pending_events += 1;
        guard.pending_events >= FLUSH_EVENT_THRESHOLD
            || guard.last_flush.elapsed().as_secs() >= FLUSH_INTERVAL_SECS
    }

    /// Drain all buffered counts for persistence.
    pub fn take_pending(&self) -> Vec<(i64, String, String, u64)> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        if guard.counts.is_empty() {
            return Vec::new();
        }
        guard.pending_events = 0;
        guard.last_flush = Instant::now();
        guard
            .counts
            .drain()
            .map(|((h, kind, key), count)| (h, kind, key, count))
            .collect()
    }
}

fn to_pareto(map: BTreeMap<String, u64>, total: u64) -> Vec<UxBucket> {
    let mut rows: Vec<UxBucket> = map
        .into_iter()
        .map(|(key, count)| UxBucket {
            key,
            count,
            share_pct: if total == 0 {
                0.0
            } else {
                (count as f64 / total as f64) * 100.0
            },
        })
        .collect();
    rows.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
    rows.truncate(MAX_PARETO_ROWS);
    rows
}

impl CompetitionStore {
    /// Persist drained anonymous telemetry rollup increments and prune rows older than 31 days.
    pub async fn flush_telemetry_rollups(
        &self,
        entries: Vec<(i64, String, String, u64)>,
        now: OffsetDateTime,
    ) -> Result<(), DatabaseWriteError> {
        if entries.is_empty() {
            return Ok(());
        }
        let prune_before = floor_hour((now - Duration::days(RETENTION_DAYS)).unix_timestamp());
        self.db_connection
            .execute_write(move |conn| {
                Box::pin(async move {
                    for (hour_ts, kind, key, count) in entries {
                        let exists: bool = sqlx::query_scalar(
                            "SELECT EXISTS(
                                 SELECT 1 FROM telemetry_rollups
                                 WHERE hour_ts = ?1 AND kind = ?2 AND key = ?3
                             )",
                        )
                        .bind(hour_ts)
                        .bind(&kind)
                        .bind(&key)
                        .fetch_one(&mut *conn)
                        .await?;
                        let target_key = if exists {
                            key
                        } else {
                            let existing_keys: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM telemetry_rollups
                                 WHERE hour_ts = ?1 AND kind = ?2",
                            )
                            .bind(hour_ts)
                            .bind(&kind)
                            .fetch_one(&mut *conn)
                            .await?;
                            if existing_keys >= MAX_KEYS_PER_HOUR_KIND as i64 {
                                OVERFLOW_KEY.to_owned()
                            } else {
                                key
                            }
                        };
                        sqlx::query(
                            "INSERT INTO telemetry_rollups (hour_ts, kind, key, count)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT(hour_ts, kind, key) DO UPDATE SET
                                 count = telemetry_rollups.count + excluded.count",
                        )
                        .bind(hour_ts)
                        .bind(kind)
                        .bind(target_key)
                        .bind(count as i64)
                        .execute(&mut *conn)
                        .await?;
                    }
                    sqlx::query("DELETE FROM telemetry_rollups WHERE hour_ts < ?")
                        .bind(prune_before)
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .await
    }

    /// Read the aggregated UX & Funnel report for `window`.
    pub async fn admin_ux_report(
        &self,
        window: UxWindow,
        now: OffsetDateTime,
        telemetry_enabled: bool,
    ) -> Result<UxReport, sqlx::Error> {
        let cutoff = window.cutoff_hour_ts(now);
        let rows = sqlx::query(
            "SELECT kind, key, SUM(count) AS total
             FROM telemetry_rollups
             WHERE hour_ts >= ?
             GROUP BY kind, key",
        )
        .bind(cutoff)
        .fetch_all(self.db_connection.read())
        .await?;

        let mut pages: BTreeMap<String, u64> = BTreeMap::new();
        let mut marks: BTreeMap<String, u64> = BTreeMap::new();
        let mut js_errors: BTreeMap<String, u64> = BTreeMap::new();
        let mut htmx_errors: BTreeMap<String, u64> = BTreeMap::new();
        let mut slow_htmx: BTreeMap<String, u64> = BTreeMap::new();
        let mut slow_pages: BTreeMap<String, u64> = BTreeMap::new();
        let mut htmx_5xx_total = 0u64;

        for row in rows {
            let kind: String = row.try_get("kind")?;
            let key: String = row.try_get("key")?;
            let count = row.try_get::<i64, _>("total")?.max(0) as u64;
            match kind.as_str() {
                "page_view" => {
                    *pages.entry(key).or_insert(0) += count;
                }
                "mark" => {
                    *marks.entry(key).or_insert(0) += count;
                }
                "js_error" => {
                    *js_errors.entry(key).or_insert(0) += count;
                }
                "htmx_err" => {
                    if let Some(code) = key
                        .rsplit_once("-> ")
                        .and_then(|(_, status)| status.parse::<i64>().ok())
                    {
                        if code == 0 || (500..600).contains(&code) {
                            htmx_5xx_total += count;
                        }
                    }
                    *htmx_errors.entry(key).or_insert(0) += count;
                }
                "htmx_slow" => {
                    *slow_htmx.entry(key).or_insert(0) += count;
                }
                "page_slow" => {
                    *slow_pages.entry(key).or_insert(0) += count;
                }
                _ => {}
            }
        }

        let page_views_total: u64 = pages.values().sum();
        let game_page_views: u64 = pages
            .iter()
            .filter(|(p, _)| {
                p.as_str() == "/competitions/:id" || p.starts_with("/competitions/:id/")
            })
            .map(|(_, c)| *c)
            .sum();
        let js_errors_total: u64 = js_errors.values().sum();
        let htmx_errors_total: u64 = htmx_errors.values().sum();
        let slow_htmx_total: u64 = slow_htmx.values().sum();
        let slow_pages_total: u64 = slow_pages.values().sum();

        Ok(UxReport {
            window,
            generated_at: now,
            telemetry_enabled,
            page_views_total,
            game_page_views,
            top_pages: to_pareto(pages, page_views_total),
            marks,
            js_errors_total,
            js_error_pareto: to_pareto(js_errors, js_errors_total),
            htmx_errors_total,
            htmx_5xx_total,
            htmx_error_pareto: to_pareto(htmx_errors, htmx_errors_total),
            slow_htmx_total,
            slow_htmx_pareto: to_pareto(slow_htmx, slow_htmx_total),
            slow_pages_total,
            slow_pages_pareto: to_pareto(slow_pages, slow_pages_total),
        })
    }
}

impl Coordinator {
    pub async fn flush_telemetry_rollups(
        &self,
        buffer: &TelemetryRollupBuffer,
    ) -> Result<(), Error> {
        let pending = buffer.take_pending();
        if pending.is_empty() {
            return Ok(());
        }
        self.competition_store
            .flush_telemetry_rollups(pending, OffsetDateTime::now_utc())
            .await
            .map_err(Error::DatabaseWrite)
    }

    pub async fn admin_ux_report(
        &self,
        buffer: &TelemetryRollupBuffer,
        window: UxWindow,
        telemetry_enabled: bool,
    ) -> Result<UxReport, Error> {
        if let Err(err) = self.flush_telemetry_rollups(buffer).await {
            log::warn!("Flushing telemetry rollups before UX read failed: {err}");
        }
        self.competition_store
            .admin_ux_report(window, OffsetDateTime::now_utc(), telemetry_enabled)
            .await
            .map_err(Error::DbError)
    }

    pub async fn admin_ux_andon_summary(
        &self,
        buffer: &TelemetryRollupBuffer,
        telemetry_enabled: bool,
    ) -> Result<UxAndonSummary, Error> {
        let report = self
            .admin_ux_report(buffer, UxWindow::Day, telemetry_enabled)
            .await?;
        Ok(UxAndonSummary {
            telemetry_enabled,
            page_views_24h: report.page_views_total,
            js_errors_24h: report.js_errors_total,
            htmx_5xx_24h: report.htmx_5xx_total,
            htmx_errors_24h: report.htmx_errors_total,
            pay_shown_24h: report.mark("pay_shown"),
            entry_done_24h: report.mark("entry_done"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coordinator_infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};

    #[test]
    fn normalize_path_collapses_uuids_and_ids() {
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(
            normalize_path("/competitions/0199c1a2-0000-7000-8000-000000000001?tab=picks"),
            "/competitions/:id"
        );
        assert_eq!(
            normalize_path("/competitions/0199c1a2-0000-7000-8000-000000000001/tickets/0199c1a2-0000-7000-8000-000000000002/status"),
            "/competitions/:id/tickets/:id/status"
        );
        assert_eq!(
            normalize_path(
                "https://5day4cast.com/competitions/0199c1a2-0000-7000-8000-000000000001?tab=picks"
            ),
            "/competitions/:id"
        );
        assert_eq!(normalize_path("https://5day4cast.com"), "/");
        assert_eq!(normalize_path("/payouts"), "/payouts");
    }

    #[tokio::test]
    async fn rollup_buffer_flushes_aggregates_and_prunes_old_hours() {
        let dir = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            dir.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let store = CompetitionStore::new(db);
        let now = OffsetDateTime::now_utc();
        let buf = TelemetryRollupBuffer::default();

        // Stale row older than 31 days should be pruned on flush.
        let ancient = (now - Duration::days(40)).unix_timestamp();
        buf.record(ancient, "mark", "old_mark");
        buf.record(now.unix_timestamp(), "page_view", "/competitions/:id");
        buf.record(now.unix_timestamp(), "page_view", "/competitions/:id");
        buf.record(now.unix_timestamp(), "mark", "pay_shown");
        buf.record(now.unix_timestamp(), "mark", "pay_ok");
        buf.record(now.unix_timestamp(), "mark", "entry_done");
        buf.record(
            now.unix_timestamp(),
            "js_error",
            "entry_form.js:42 · TypeError",
        );
        buf.record(
            now.unix_timestamp(),
            "htmx_err",
            "POST /api/v1/tickets -> 503",
        );

        store
            .flush_telemetry_rollups(buf.take_pending(), now)
            .await
            .unwrap();
        assert!(buf.take_pending().is_empty());

        let report = store
            .admin_ux_report(UxWindow::Day, now, true)
            .await
            .unwrap();
        assert_eq!(report.page_views_total, 2);
        assert_eq!(report.game_page_views, 2);
        assert_eq!(report.mark("pay_shown"), 1);
        assert_eq!(report.mark("entry_done"), 1);
        assert_eq!(report.mark("old_mark"), 0);
        assert_eq!(report.js_errors_total, 1);
        assert_eq!(report.htmx_errors_total, 1);
        assert_eq!(report.htmx_5xx_total, 1);

        // Distinct keys per (hour, kind) are capped and excess keys fold into "(other)".
        for i in 0..(MAX_KEYS_PER_HOUR_KIND + 25) {
            buf.record(
                now.unix_timestamp(),
                "js_error",
                &format!("app.js:{i} · err-{i}"),
            );
        }
        store
            .flush_telemetry_rollups(buf.take_pending(), now)
            .await
            .unwrap();
        let distinct: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM telemetry_rollups WHERE kind = 'js_error'")
                .fetch_one(store.db_connection.read())
                .await
                .unwrap();
        assert!(
            distinct <= (MAX_KEYS_PER_HOUR_KIND + 1) as i64,
            "expected <= {} distinct js_error keys, got {distinct}",
            MAX_KEYS_PER_HOUR_KIND + 1
        );
    }
}
