//! Persisted oracle event snapshots (`competition_oracle_snapshots`).
//!
//! Captures readings, Par lines, entry `base_score`s, pre-settlement block reasons, incomplete
//! station/metric pairs, and post-window reading revisions locally in SQLite. Once an event is
//! attested, its snapshot locks immutable — preserving block and revision history that the oracle
//! clears when it signs.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{CompetitionStore, Coordinator};
use crate::{
    domain::Error,
    infra::{
        db::DatabaseWriteError,
        oracle_weather::{EventLine, EventReadings, Reading},
    },
};

/// Cap persisted reading revisions per competition so noisy backfills stay bounded.
const MAX_REVISIONS_PER_EVENT: usize = 50;
/// Float tolerance when checking whether a post-window reading actually changed.
const REVISION_EPSILON: f64 = 1e-6;

/// A station + metric pair that lacked a forecast or observation while settlement was blocked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompletePair {
    pub station: String,
    pub metric: String,
    pub no_forecast: bool,
    pub no_observation: bool,
}

/// One pre-attestation post-window change in an oracle reading (backfill or reviewed correction).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingRevision {
    pub station: String,
    pub metric: String,
    pub prev_baseline: Option<f64>,
    pub new_baseline: Option<f64>,
    pub prev_observed: Option<f64>,
    pub new_observed: Option<f64>,
    pub recorded_at: i64,
}

/// Persisted snapshot of one competition's oracle readings, scores, and settlement audit trail.
#[derive(Clone, Debug, PartialEq)]
pub struct OracleSnapshot {
    pub event_id: Uuid,
    pub signing_date: OffsetDateTime,
    pub readings: Vec<Reading>,
    pub lines: Vec<EventLine>,
    pub scores: HashMap<Uuid, u64>,
    pub entry_count: usize,
    pub attested: bool,
    pub finalized_at: Option<OffsetDateTime>,
    pub first_blocked_at: Option<OffsetDateTime>,
    pub last_blocked_at: Option<OffsetDateTime>,
    pub last_block_code: Option<String>,
    pub last_block_message: Option<String>,
    pub last_block_checked_at: Option<String>,
    pub block_count: u64,
    pub incomplete_pairs: Vec<IncompletePair>,
    pub readings_revised_count: u64,
    pub revisions: Vec<ReadingRevision>,
    pub updated_at: OffsetDateTime,
}

impl OracleSnapshot {
    /// Seconds between `signing_date` and when coordinator first saw the attested snapshot.
    pub fn signing_delay_secs(&self) -> Option<i64> {
        self.finalized_at
            .map(|at| (at - self.signing_date).whole_seconds().max(0))
    }

    pub fn had_block(&self) -> bool {
        self.block_count > 0 || self.first_blocked_at.is_some()
    }

    pub fn had_revision(&self) -> bool {
        self.readings_revised_count > 0 || !self.revisions.is_empty()
    }
}

fn changed(prev: Option<f64>, next: Option<f64>) -> bool {
    match (prev, next) {
        (Some(a), Some(b)) => (a - b).abs() > REVISION_EPSILON,
        // A value disappearing after the window closed (e.g. report rejected) is a revision too.
        (Some(_), None) => true,
        _ => false,
    }
}

fn diff_readings(
    previous: &[Reading],
    current: &[Reading],
    recorded_at: i64,
) -> Vec<ReadingRevision> {
    let prev_map: BTreeMap<(&str, &str), &Reading> = previous
        .iter()
        .map(|r| ((r.target.as_str(), r.metric.as_str()), r))
        .collect();
    let mut diffs = Vec::new();
    for cur in current {
        let Some(prev) = prev_map.get(&(cur.target.as_str(), cur.metric.as_str())) else {
            continue;
        };
        if changed(prev.baseline, cur.baseline) || changed(prev.observed, cur.observed) {
            diffs.push(ReadingRevision {
                station: cur.target.clone(),
                metric: cur.metric.clone(),
                prev_baseline: prev.baseline,
                new_baseline: cur.baseline,
                prev_observed: prev.observed,
                new_observed: cur.observed,
                recorded_at,
            });
        }
    }
    diffs
}

fn collect_incomplete_pairs(
    locations: &[String],
    metrics: &[&'static str],
    event: &EventReadings,
) -> Vec<IncompletePair> {
    let mut pairs = Vec::new();
    for station in locations {
        for metric in metrics {
            let reading = event.reading(station, metric);
            let no_forecast = reading.is_none_or(|r| r.baseline.is_none());
            let no_observation = reading.is_none_or(|r| r.observed.is_none());
            if no_forecast || no_observation {
                pairs.push(IncompletePair {
                    station: station.clone(),
                    metric: (*metric).to_owned(),
                    no_forecast,
                    no_observation,
                });
            }
        }
    }
    pairs
}

fn merge_incomplete_pairs(existing: &mut Vec<IncompletePair>, incoming: Vec<IncompletePair>) {
    for pair in incoming {
        if let Some(slot) = existing
            .iter_mut()
            .find(|p| p.station == pair.station && p.metric == pair.metric)
        {
            slot.no_forecast |= pair.no_forecast;
            slot.no_observation |= pair.no_observation;
        } else {
            existing.push(pair);
        }
    }
}

fn parse_snapshot_row(row: &sqlx::sqlite::SqliteRow) -> Result<OracleSnapshot, sqlx::Error> {
    let event_id_str: String = row.try_get("event_id")?;
    let event_id = Uuid::parse_str(&event_id_str).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    let ts = |col: &str| -> Result<OffsetDateTime, sqlx::Error> {
        let secs: i64 = row.try_get(col)?;
        OffsetDateTime::from_unix_timestamp(secs).map_err(|e| sqlx::Error::Decode(Box::new(e)))
    };
    let opt_ts = |col: &str| -> Result<Option<OffsetDateTime>, sqlx::Error> {
        let secs: Option<i64> = row.try_get(col)?;
        secs.map(|s| {
            OffsetDateTime::from_unix_timestamp(s).map_err(|e| sqlx::Error::Decode(Box::new(e)))
        })
        .transpose()
    };

    let readings_json: String = row.try_get("readings_json")?;
    let lines_json: String = row.try_get("lines_json")?;
    let scores_json: String = row.try_get("scores_json")?;
    let incomplete_json: String = row.try_get("incomplete_pairs_json")?;
    let revisions_json: String = row.try_get("revisions_json")?;

    let scores_map: HashMap<String, u64> = serde_json::from_str(&scores_json).unwrap_or_default();
    let scores: HashMap<Uuid, u64> = scores_map
        .into_iter()
        .filter_map(|(k, v)| Some((Uuid::parse_str(&k).ok()?, v)))
        .collect();

    Ok(OracleSnapshot {
        event_id,
        signing_date: ts("signing_date")?,
        readings: serde_json::from_str(&readings_json).unwrap_or_default(),
        lines: serde_json::from_str(&lines_json).unwrap_or_default(),
        scores,
        entry_count: row.try_get::<i64, _>("entry_count")?.max(0) as usize,
        attested: row.try_get::<i64, _>("attested")? != 0,
        finalized_at: opt_ts("finalized_at")?,
        first_blocked_at: opt_ts("first_blocked_at")?,
        last_blocked_at: opt_ts("last_blocked_at")?,
        last_block_code: row.try_get("last_block_code")?,
        last_block_message: row.try_get("last_block_message")?,
        last_block_checked_at: row.try_get("last_block_checked_at")?,
        block_count: row.try_get::<i64, _>("block_count")?.max(0) as u64,
        incomplete_pairs: serde_json::from_str(&incomplete_json).unwrap_or_default(),
        readings_revised_count: row.try_get::<i64, _>("readings_revised_count")?.max(0) as u64,
        revisions: serde_json::from_str(&revisions_json).unwrap_or_default(),
        updated_at: ts("updated_at")?,
    })
}

impl CompetitionStore {
    /// Persist or update the oracle snapshot for `event_id`.
    ///
    /// Returns `Ok(true)` if the row was written, or `Ok(false)` if the event was already
    /// finalized (attested snapshots are immutable) or the oracle returned empty provisional data.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_oracle_snapshot(
        &self,
        event_id: Uuid,
        signing_date: OffsetDateTime,
        end_observation_date: OffsetDateTime,
        locations: Vec<String>,
        metrics: Vec<&'static str>,
        event: EventReadings,
        now: OffsetDateTime,
    ) -> Result<bool, DatabaseWriteError> {
        let has_data = !event.readings.is_empty()
            || !event.lines.is_empty()
            || !event.scores.is_empty()
            || event.settlement_block.is_some()
            || event.attested;
        if !has_data {
            return Ok(false);
        }
        let now_ts = now.unix_timestamp();
        let signing_ts = signing_date.unix_timestamp();
        let end_ts = end_observation_date.unix_timestamp();
        let is_final = event.is_final();

        self.db_connection
            .execute_write(move |conn| {
                Box::pin(async move {
                    let id_str = event_id.to_string();

                    let existing_row = sqlx::query(
                        "SELECT event_id, signing_date, readings_json, lines_json, scores_json,
                                entry_count, attested, finalized_at, first_blocked_at, last_blocked_at,
                                last_block_code, last_block_message, last_block_checked_at,
                                block_count, incomplete_pairs_json, readings_revised_count,
                                revisions_json, updated_at
                         FROM competition_oracle_snapshots
                         WHERE event_id = ?",
                    )
                    .bind(&id_str)
                    .fetch_optional(&mut *conn)
                    .await?;

                    let existing = existing_row
                        .as_ref()
                        .map(parse_snapshot_row)
                        .transpose()?;

                    if existing.as_ref().is_some_and(|s| s.finalized_at.is_some()) {
                        return Ok(false);
                    }

                    // Skip writing if competition row doesn't exist (e.g. deleted unpaid test game).
                    let exists: bool =
                        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM competitions WHERE id = ?)")
                            .bind(&id_str)
                            .fetch_one(&mut *conn)
                            .await?;
                    if !exists {
                        return Ok(false);
                    }

                    let mut first_blocked_at = existing
                        .as_ref()
                        .and_then(|s| s.first_blocked_at.map(OffsetDateTime::unix_timestamp));
                    let mut last_blocked_at = existing
                        .as_ref()
                        .and_then(|s| s.last_blocked_at.map(OffsetDateTime::unix_timestamp));
                    let mut last_block_code = existing
                        .as_ref()
                        .and_then(|s| s.last_block_code.clone());
                    let mut last_block_message = existing
                        .as_ref()
                        .and_then(|s| s.last_block_message.clone());
                    let mut last_block_checked_at = existing
                        .as_ref()
                        .and_then(|s| s.last_block_checked_at.clone());
                    let mut block_count = existing.as_ref().map_or(0, |s| s.block_count);
                    let mut incomplete_pairs = existing
                        .as_ref()
                        .map(|s| s.incomplete_pairs.clone())
                        .unwrap_or_default();
                    let mut readings_revised_count =
                        existing.as_ref().map_or(0, |s| s.readings_revised_count);
                    let mut revisions = existing
                        .as_ref()
                        .map(|s| s.revisions.clone())
                        .unwrap_or_default();

                    // Detect post-window reading revisions only when comparing against a previous
                    // snapshot that was also recorded after the observation window closed.
                    if let Some(prev) = &existing {
                        if now_ts >= end_ts && prev.updated_at.unix_timestamp() >= end_ts {
                            let new_diffs = diff_readings(&prev.readings, &event.readings, now_ts);
                            if !new_diffs.is_empty() {
                                readings_revised_count =
                                    readings_revised_count.saturating_add(new_diffs.len() as u64);
                                for diff in new_diffs {
                                    if revisions.len() < MAX_REVISIONS_PER_EVENT {
                                        revisions.push(diff);
                                    }
                                }
                            }
                        }
                    }

                    if let Some(block) = &event.settlement_block {
                        let code = block.code().to_owned();
                        let is_new_check = block_count == 0
                            || last_block_code.as_deref() != Some(code.as_str())
                            || last_block_checked_at != block.checked_at;
                        if first_blocked_at.is_none() {
                            first_blocked_at = Some(now_ts);
                        }
                        last_blocked_at = Some(now_ts);
                        if is_new_check {
                            block_count = block_count.saturating_add(1);
                        }
                        last_block_code = Some(code);
                        last_block_message = (!block.message.is_empty()).then(|| block.message.clone());
                        last_block_checked_at = block.checked_at.clone();
                        merge_incomplete_pairs(
                            &mut incomplete_pairs,
                            collect_incomplete_pairs(&locations, &metrics, &event),
                        );
                    } else if !is_final && now_ts >= signing_ts && !event.readings.is_empty() {
                        merge_incomplete_pairs(
                            &mut incomplete_pairs,
                            collect_incomplete_pairs(&locations, &metrics, &event),
                        );
                    }

                    let readings_json =
                        serde_json::to_string(&event.readings).unwrap_or_else(|_| "[]".into());
                    let lines_json =
                        serde_json::to_string(&event.lines).unwrap_or_else(|_| "[]".into());
                    let scores_string_map: BTreeMap<String, u64> = event
                        .scores
                        .iter()
                        .map(|(k, v)| (k.to_string(), *v))
                        .collect();
                    let scores_json =
                        serde_json::to_string(&scores_string_map).unwrap_or_else(|_| "{}".into());
                    let incomplete_json =
                        serde_json::to_string(&incomplete_pairs).unwrap_or_else(|_| "[]".into());
                    let revisions_json =
                        serde_json::to_string(&revisions).unwrap_or_else(|_| "[]".into());
                    let finalized_at = is_final.then_some(now_ts);

                    sqlx::query(
                        "INSERT INTO competition_oracle_snapshots (
                             event_id, signing_date, readings_json, lines_json, scores_json,
                             entry_count, attested, finalized_at, first_blocked_at, last_blocked_at,
                             last_block_code, last_block_message, last_block_checked_at,
                             block_count, incomplete_pairs_json, readings_revised_count,
                             revisions_json, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                         ON CONFLICT(event_id) DO UPDATE SET
                             readings_json = excluded.readings_json,
                             lines_json = excluded.lines_json,
                             scores_json = excluded.scores_json,
                             entry_count = excluded.entry_count,
                             attested = excluded.attested,
                             finalized_at = COALESCE(competition_oracle_snapshots.finalized_at, excluded.finalized_at),
                             first_blocked_at = COALESCE(competition_oracle_snapshots.first_blocked_at, excluded.first_blocked_at),
                             last_blocked_at = excluded.last_blocked_at,
                             last_block_code = excluded.last_block_code,
                             last_block_message = excluded.last_block_message,
                             last_block_checked_at = excluded.last_block_checked_at,
                             block_count = excluded.block_count,
                             incomplete_pairs_json = excluded.incomplete_pairs_json,
                             readings_revised_count = excluded.readings_revised_count,
                             revisions_json = excluded.revisions_json,
                             updated_at = excluded.updated_at",
                    )
                    .bind(&id_str)
                    .bind(signing_ts)
                    .bind(&readings_json)
                    .bind(&lines_json)
                    .bind(&scores_json)
                    .bind(event.entry_count as i64)
                    .bind(i64::from(event.attested))
                    .bind(finalized_at)
                    .bind(first_blocked_at)
                    .bind(last_blocked_at)
                    .bind(&last_block_code)
                    .bind(&last_block_message)
                    .bind(&last_block_checked_at)
                    .bind(block_count as i64)
                    .bind(&incomplete_json)
                    .bind(readings_revised_count as i64)
                    .bind(&revisions_json)
                    .bind(now_ts)
                    .execute(&mut *conn)
                    .await?;

                    Ok(true)
                })
            })
            .await
    }

    /// Load every persisted oracle snapshot keyed by competition `event_id`.
    pub async fn list_oracle_snapshots(
        &self,
    ) -> Result<HashMap<Uuid, OracleSnapshot>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT event_id, signing_date, readings_json, lines_json, scores_json,
                    entry_count, attested, finalized_at, first_blocked_at, last_blocked_at,
                    last_block_code, last_block_message, last_block_checked_at,
                    block_count, incomplete_pairs_json, readings_revised_count,
                    revisions_json, updated_at
             FROM competition_oracle_snapshots",
        )
        .fetch_all(self.db_connection.read())
        .await?;

        let mut snapshots = HashMap::with_capacity(rows.len());
        for row in &rows {
            let snap = parse_snapshot_row(row)?;
            snapshots.insert(snap.event_id, snap);
        }
        Ok(snapshots)
    }

    /// Settled or expired leaf competitions that do not yet have a finalized (or post-expiry)
    /// local oracle snapshot, newest first. Used for gradual background backfill.
    pub async fn competitions_needing_oracle_snapshot(
        &self,
        limit: usize,
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT c.id
             FROM competitions c
             LEFT JOIN competition_oracle_snapshots s ON s.event_id = c.id
             WHERE c.kind != 'queued'
               AND (
                    (c.attestation IS NOT NULL AND (s.event_id IS NULL OR s.finalized_at IS NULL))
                    OR (c.expiry_broadcasted_at IS NOT NULL AND s.event_id IS NULL)
               )
             ORDER BY c.created_at DESC, c.id DESC
             LIMIT ?",
        )
        .bind(limit as i64)
        .fetch_all(self.db_connection.read())
        .await?;

        rows.into_iter()
            .map(|id| Uuid::parse_str(&id).map_err(|e| sqlx::Error::Decode(Box::new(e))))
            .collect()
    }
}

impl Coordinator {
    #[allow(clippy::too_many_arguments)]
    pub async fn record_oracle_snapshot(
        &self,
        event_id: Uuid,
        signing_date: OffsetDateTime,
        end_observation_date: OffsetDateTime,
        locations: Vec<String>,
        metrics: Vec<&'static str>,
        event: EventReadings,
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        self.competition_store
            .record_oracle_snapshot(
                event_id,
                signing_date,
                end_observation_date,
                locations,
                metrics,
                event,
                now,
            )
            .await
            .map_err(Error::DatabaseWrite)
    }

    pub async fn list_oracle_snapshots(&self) -> Result<HashMap<Uuid, OracleSnapshot>, Error> {
        self.competition_store
            .list_oracle_snapshots()
            .await
            .map_err(Error::DbError)
    }

    pub async fn competitions_needing_oracle_snapshot(
        &self,
        limit: usize,
    ) -> Result<Vec<Uuid>, Error> {
        self.competition_store
            .competitions_needing_oracle_snapshot(limit)
            .await
            .map_err(Error::DbError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::competitions::{Competition, CoordinatorFee, CreateEvent};
    use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
    use crate::infra::oracle_weather::SettlementBlock;
    use time::Duration;

    fn test_competition(now: OffsetDateTime) -> Competition {
        Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now - Duration::minutes(10),
            start_observation_date: now - Duration::hours(25),
            end_observation_date: now - Duration::minutes(15),
            locations: vec!["KDEN".into(), "KSEA".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 4,
            entry_fee: 5_000,
            coordinator_fee: CoordinatorFee::whole_percent(3),
            total_competition_pool: 20_000,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        })
    }

    #[tokio::test]
    async fn snapshot_preserves_pre_signing_blocks_revisions_and_locks_immutable_once_attested() {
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
        let comp = test_competition(now);
        let id = comp.id;
        let signing = comp.event_submission.signing_date;
        let end = comp.event_submission.end_observation_date;
        store
            .add_competition_with_tickets(comp, vec![])
            .await
            .unwrap();

        let entry_id = Uuid::now_v7();
        // 1. Blocked check after window closed (missing KSEA wind_speed observation)
        let blocked = EventReadings {
            readings: vec![
                Reading {
                    target: "KDEN".into(),
                    metric: "temp_high".into(),
                    baseline: Some(70.0),
                    observed: Some(72.0),
                },
                Reading {
                    target: "KSEA".into(),
                    metric: "wind_speed".into(),
                    baseline: Some(10.0),
                    observed: None,
                },
            ],
            lines: vec![EventLine {
                target: "KDEN".into(),
                metric: "temp_high".into(),
                lower: -2.0,
                upper: 2.0,
            }],
            scores: HashMap::new(),
            entry_count: 1,
            attested: false,
            settlement_block: Some(SettlementBlock {
                code: "incomplete_readings".into(),
                message: "KSEA wind_speed missing".into(),
                checked_at: Some("2026-12-10T10:00:00Z".into()),
            }),
            expiry: None,
        };
        assert!(store
            .record_oracle_snapshot(
                id,
                signing,
                end,
                vec!["KDEN".into(), "KSEA".into()],
                vec!["temp_high", "wind_speed"],
                blocked.clone(),
                now - Duration::minutes(5),
            )
            .await
            .unwrap());

        // Repeat with exact same checked_at should NOT bump block_count.
        store
            .record_oracle_snapshot(
                id,
                signing,
                end,
                vec!["KDEN".into(), "KSEA".into()],
                vec!["temp_high", "wind_speed"],
                blocked,
                now - Duration::minutes(3),
            )
            .await
            .unwrap();

        // 2. Final attested result arrives where KDEN temp_high was revised from 72.0 -> 74.0
        let final_event = EventReadings {
            readings: vec![
                Reading {
                    target: "KDEN".into(),
                    metric: "temp_high".into(),
                    baseline: Some(70.0),
                    observed: Some(74.0),
                },
                Reading {
                    target: "KSEA".into(),
                    metric: "wind_speed".into(),
                    baseline: Some(10.0),
                    observed: Some(12.0),
                },
            ],
            lines: vec![EventLine {
                target: "KDEN".into(),
                metric: "temp_high".into(),
                lower: -2.0,
                upper: 2.0,
            }],
            scores: HashMap::from([(entry_id, 20)]),
            entry_count: 1,
            attested: true,
            settlement_block: None,
            expiry: None,
        };
        assert!(store
            .record_oracle_snapshot(
                id,
                signing,
                end,
                vec!["KDEN".into(), "KSEA".into()],
                vec!["temp_high", "wind_speed"],
                final_event,
                now,
            )
            .await
            .unwrap());

        // 3. Subsequent write after finalization is ignored (immutable).
        let tampered = EventReadings {
            readings: vec![Reading {
                target: "KDEN".into(),
                metric: "temp_high".into(),
                baseline: Some(70.0),
                observed: Some(99.0),
            }],
            scores: HashMap::from([(entry_id, 0)]),
            entry_count: 1,
            attested: true,
            ..Default::default()
        };
        assert!(!store
            .record_oracle_snapshot(
                id,
                signing,
                end,
                vec!["KDEN".into(), "KSEA".into()],
                vec!["temp_high", "wind_speed"],
                tampered,
                now + Duration::minutes(5),
            )
            .await
            .unwrap());

        let snaps = store.list_oracle_snapshots().await.unwrap();
        let snap = snaps.get(&id).expect("snapshot stored");
        assert!(snap.attested);
        assert!(snap.finalized_at.is_some());
        assert_eq!(snap.block_count, 1);
        assert_eq!(snap.last_block_code.as_deref(), Some("incomplete_readings"));
        assert_eq!(snap.readings_revised_count, 1);
        assert_eq!(snap.revisions.len(), 1);
        assert_eq!(snap.revisions[0].station, "KDEN");
        assert_eq!(snap.revisions[0].prev_observed, Some(72.0));
        assert_eq!(snap.revisions[0].new_observed, Some(74.0));
        assert_eq!(snap.scores.get(&entry_id), Some(&20));
        assert!(snap
            .incomplete_pairs
            .iter()
            .any(|p| p.station == "KSEA" && p.metric == "wind_speed" && p.no_observation));
    }
}
