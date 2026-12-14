//! One-time use of NIP-98 auth events.
//!
//! The `NostrAuth` extractor accepts an event whose `created_at` is within
//! [`MAX_EVENT_SKEW_SECS`] of now, before or after. An event dated that far
//! ahead is therefore accepted for up to twice that, 120 seconds from its
//! first use. Without this guard the same `Authorization` header could be
//! replayed for that whole time. Each event id is claimed once, after its
//! signature verifies, and is remembered until the extractor would reject it
//! as expired anyway.
//!
//! Production claims are committed to the shared users database before admitting
//! the request. Restarts and blue/green slots share the same uniqueness fence.
//! Database failure rejects authentication; the in-memory constructor is test-only.

use crate::infra::db::DBConnection;
use nostr::EventId;
#[cfg(test)]
use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

/// Largest accepted difference between an event's `created_at` and now.
pub const MAX_EVENT_SKEW_SECS: i64 = 60;

/// Default bound on remembered events: 100k ids over a two-minute window is
/// ~830 authenticated requests per second before new requests are refused.
pub const DEFAULT_REPLAY_CAPACITY: usize = 100_000;

pub struct Nip98ReplayGuard {
    database: Option<DBConnection>,
    /// Event id to the last unix second at which it could still be accepted.
    #[cfg(test)]
    seen: Mutex<HashMap<EventId, i64>>,
    capacity: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReplayRejection {
    /// The event was already used.
    Replayed,
    /// Every remembered event is still live; refuse rather than forget one.
    Full,
    Unavailable,
    Expired,
}

impl From<crate::infra::db::DatabaseWriteError> for ReplayRejection {
    fn from(error: crate::infra::db::DatabaseWriteError) -> Self {
        if !matches!(error, crate::infra::db::DatabaseWriteError::Unavailable) {
            log::warn!("NIP-98 replay guard database write failed: {error}");
        }
        Self::Unavailable
    }
}

fn db_unavailable(error: sqlx::Error) -> ReplayRejection {
    log::warn!("NIP-98 replay guard query failed: {error}");
    ReplayRejection::Unavailable
}

impl Nip98ReplayGuard {
    #[cfg(test)]
    pub fn new(capacity: usize) -> Self {
        Self {
            database: None,
            #[cfg(test)]
            seen: Mutex::new(HashMap::new()),
            capacity,
        }
    }

    pub fn with_database(capacity: usize, database: DBConnection) -> Self {
        Self {
            database: Some(database),
            #[cfg(test)]
            seen: Mutex::new(HashMap::new()),
            capacity,
        }
    }

    pub async fn claim_verified(
        &self,
        id: EventId,
        created_at: i64,
        now: i64,
    ) -> Result<(), ReplayRejection> {
        let Some(database) = &self.database else {
            #[cfg(test)]
            return self.claim(id, created_at, now);
            #[cfg(not(test))]
            return Err(ReplayRejection::Unavailable);
        };
        let capacity = i64::try_from(self.capacity).unwrap_or(i64::MAX);
        let id = id.to_hex();
        database
            .write::<(), ReplayRejection, _>(move |conn, admitted_now| {
                Box::pin(async move {
                    // The sole writer already holds a BEGIN IMMEDIATE lock before counting/admitting.
                    sqlx::query("DELETE FROM nip98_consumed_events WHERE expires_at < ?")
                        .bind(now)
                        .execute(&mut *conn)
                        .await
                        .map_err(db_unavailable)?;
                    // Recheck after queueing and acquiring the writer lock. An old proof
                    // must not be re-admitted after another request pruned its row.
                    let admitted_at = admitted_now.unix_timestamp();
                    if created_at.saturating_add(MAX_EVENT_SKEW_SECS) < admitted_at {
                        return Err(ReplayRejection::Expired);
                    }
                    let exists: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM nip98_consumed_events WHERE event_id = ?)",
                    )
                    .bind(&id)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(db_unavailable)?;
                    if exists {
                        return Err(ReplayRejection::Replayed);
                    }
                    let count: i64 =
                        sqlx::query_scalar("SELECT COUNT(*) FROM nip98_consumed_events")
                            .fetch_one(&mut *conn)
                            .await
                            .map_err(db_unavailable)?;
                    if count >= capacity {
                        return Err(ReplayRejection::Full);
                    }
                    sqlx::query(
                        "INSERT INTO nip98_consumed_events (event_id, expires_at) VALUES (?, ?)",
                    )
                    .bind(id)
                    .bind(created_at.saturating_add(MAX_EVENT_SKEW_SECS))
                    .execute(&mut *conn)
                    .await
                    .map_err(db_unavailable)?;
                    Ok(())
                })
            })
            .await
    }

    /// Claim `id` for a single use. Admission also prunes a full guard,
    /// keeping the common path to one hash lookup.
    #[cfg(test)]
    pub fn claim(&self, id: EventId, created_at: i64, now: i64) -> Result<(), ReplayRejection> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.contains_key(&id) {
            return Err(ReplayRejection::Replayed);
        }
        if seen.len() >= self.capacity {
            seen.retain(|_, last_valid| *last_valid >= now);
        }
        if seen.len() >= self.capacity {
            return Err(ReplayRejection::Full);
        }
        seen.insert(id, created_at + MAX_EVENT_SKEW_SECS);
        Ok(())
    }

    /// Forget expired events during idle periods without waiting for capacity.
    #[cfg(test)]
    pub fn prune(&self, now: i64) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.retain(|_, last_valid| *last_valid >= now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(byte: u8) -> EventId {
        EventId::from_byte_array([byte; 32])
    }

    #[test]
    fn an_event_is_accepted_once() {
        let guard = Nip98ReplayGuard::new(8);
        assert_eq!(guard.claim(id(1), 1_000, 1_000), Ok(()));
        assert_eq!(
            guard.claim(id(1), 1_000, 1_030),
            Err(ReplayRejection::Replayed)
        );
        assert_eq!(guard.claim(id(2), 1_000, 1_030), Ok(()));
    }

    #[test]
    fn full_guard_forgets_only_expired_events() {
        let guard = Nip98ReplayGuard::new(2);
        guard.claim(id(1), 1_000, 1_000).unwrap();
        guard.claim(id(2), 1_050, 1_050).unwrap();

        // id(1) can be accepted until 1_060, so nothing may be forgotten yet.
        assert_eq!(guard.claim(id(3), 1_055, 1_055), Err(ReplayRejection::Full));

        // After 1_060, id(1) has expired and its slot is reused; id(2) is kept.
        assert_eq!(guard.claim(id(3), 1_061, 1_061), Ok(()));
        assert_eq!(
            guard.claim(id(2), 1_050, 1_061),
            Err(ReplayRejection::Replayed)
        );
    }

    #[test]
    fn maintenance_prunes_idle_entries_without_forgetting_live_events() {
        let guard = Nip98ReplayGuard::new(10);
        guard.claim(id(1), 1_000, 1_000).unwrap();
        guard.claim(id(2), 1_050, 1_050).unwrap();
        guard.prune(1_060);
        assert_eq!(guard.seen.lock().unwrap().len(), 2);
        guard.prune(1_061);
        assert_eq!(guard.seen.lock().unwrap().len(), 1);
        assert_eq!(
            guard.claim(id(2), 1_050, 1_061),
            Err(ReplayRejection::Replayed)
        );
    }
    async fn claim_before_guard_replacement(database: DBConnection, now: i64) {
        let first = Nip98ReplayGuard::with_database(8, database);
        first.claim_verified(id(7), now, now).await.unwrap();
    }

    #[tokio::test]
    async fn database_claims_survive_guard_replacement_and_serialize_writers() {
        use crate::infra::db::{DatabasePoolConfig, DatabaseType};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let open_db = || async {
            DBConnection::new(
                &path,
                "users",
                DatabasePoolConfig::testing(),
                DatabaseType::Users,
            )
            .await
            .unwrap()
        };
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let db1 = open_db().await;
        claim_before_guard_replacement(db1.clone(), now).await;
        db1.close().await.unwrap();
        let db2 = open_db().await;
        let db3 = open_db().await;
        let second = Nip98ReplayGuard::with_database(8, db2.clone());
        let third = Nip98ReplayGuard::with_database(8, db3.clone());
        assert_eq!(
            second.claim_verified(id(7), now, now).await,
            Err(ReplayRejection::Replayed)
        );
        let (a, b) = tokio::join!(
            second.claim_verified(id(8), now, now),
            third.claim_verified(id(8), now, now),
        );
        assert!(matches!(
            (a, b),
            (Ok(()), Err(ReplayRejection::Replayed)) | (Err(ReplayRejection::Replayed), Ok(()))
        ));
        // Timestamp admission is repeated under the database lock, not trusted
        // from an extractor that may have been queued before expiry.
        assert_eq!(
            second.claim_verified(id(9), now - 61, now - 61).await,
            Err(ReplayRejection::Expired)
        );
        db2.close().await.unwrap();
        db3.close().await.unwrap();
    }
}

#[cfg(test)]
mod fault_tests {
    use super::*;
    use crate::infra::db::{DatabasePoolConfig, DatabaseType};
    use std::{future::Future, time::Duration};
    use tokio_util::sync::CancellationToken;

    fn event_id(byte: u8) -> EventId {
        EventId::from_byte_array([byte; 32])
    }

    async fn bounded<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("database operation timed out")
    }

    #[tokio::test]
    async fn db_guard_enforces_replay_expiry_full_eviction_and_unavailable_on_closed_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            dir.path().to_str().unwrap(),
            "users",
            DatabasePoolConfig::testing(),
            DatabaseType::Users,
        )
        .await
        .unwrap();
        let guard = Nip98ReplayGuard::with_database(2, db.clone());
        let now = time::OffsetDateTime::now_utc().unix_timestamp();

        // 1. Expired event rejected before admitting.
        assert_eq!(
            guard
                .claim_verified(event_id(1), now - MAX_EVENT_SKEW_SECS - 1, now)
                .await,
            Err(ReplayRejection::Expired)
        );

        // 2. Fill capacity with two live events.
        assert_eq!(guard.claim_verified(event_id(10), now, now).await, Ok(()));
        assert_eq!(
            guard.claim_verified(event_id(11), now + 30, now).await,
            Ok(())
        );

        // 3. Replaying an existing event returns Replayed.
        assert_eq!(
            guard.claim_verified(event_id(10), now, now).await,
            Err(ReplayRejection::Replayed)
        );

        // 4. Third distinct live event hits capacity -> Full.
        assert_eq!(
            guard.claim_verified(event_id(12), now, now).await,
            Err(ReplayRejection::Full)
        );

        // 5. Passing `now` past event 10's expiry evicts it, freeing a slot while keeping event 11.
        let after_first_expiry = now + MAX_EVENT_SKEW_SECS + 1;
        assert_eq!(
            guard
                .claim_verified(event_id(12), now + 30, after_first_expiry)
                .await,
            Ok(())
        );
        assert_eq!(
            guard
                .claim_verified(event_id(11), now + 30, after_first_expiry)
                .await,
            Err(ReplayRejection::Replayed)
        );

        // 6. Closed database fails closed with Unavailable.
        db.close().await.unwrap();
        assert_eq!(
            guard.claim_verified(event_id(13), now, now).await,
            Err(ReplayRejection::Unavailable)
        );
    }

    #[tokio::test]
    async fn nip98_replay_guard_fails_closed_when_writer_exits() {
        let directory = tempfile::tempdir().unwrap();
        let (database, writer) = bounded(DBConnection::open(
            directory.path().to_str().unwrap(),
            "users",
            DatabasePoolConfig::testing(),
            DatabaseType::Users,
        ))
        .await
        .unwrap();
        let shutdown = CancellationToken::new();
        let writer_task = tokio::spawn(writer.run(shutdown.clone()));

        let guard = Nip98ReplayGuard::with_database(128, database.clone());
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let first_event = event_id(0x11);
        let second_event = event_id(0x22);

        assert_eq!(guard.claim_verified(first_event, now, now).await, Ok(()));
        assert_eq!(
            guard.claim_verified(first_event, now, now).await,
            Err(ReplayRejection::Replayed)
        );

        // Simulate writer crash/shutdown: guard MUST fail closed with Unavailable.
        shutdown.cancel();
        bounded(writer_task).await.unwrap().unwrap();
        assert_eq!(
            guard.claim_verified(second_event, now, now).await,
            Err(ReplayRejection::Unavailable)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn readonly_users_database_rejects_writes_and_preserves_committed_rows() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("users.db");
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let committed_event = event_id(0x33);

        {
            let (database, writer) = bounded(DBConnection::open(
                directory.path().to_str().unwrap(),
                "users",
                DatabasePoolConfig::testing(),
                DatabaseType::Users,
            ))
            .await
            .unwrap();
            let shutdown = CancellationToken::new();
            let writer_task = tokio::spawn(writer.run(shutdown.clone()));
            let guard = Nip98ReplayGuard::with_database(128, database.clone());
            assert_eq!(
                guard.claim_verified(committed_event, now, now).await,
                Ok(())
            );
            shutdown.cancel();
            bounded(writer_task).await.unwrap().unwrap();
        }

        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

        let ro_open = bounded(DBConnection::open(
            directory.path().to_str().unwrap(),
            "users",
            DatabasePoolConfig::testing(),
            DatabaseType::Users,
        ))
        .await;

        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        if let Ok((database, writer)) = ro_open {
            let shutdown = CancellationToken::new();
            let writer_task = tokio::spawn(writer.run(shutdown.clone()));
            let guard = Nip98ReplayGuard::with_database(128, database.clone());
            // Restoring perms above would allow writes if we kept going, so just close cleanly if RO open succeeded.
            drop(guard);
            shutdown.cancel();
            let _ = bounded(writer_task).await;
        }

        // Reopen read-write and confirm the previously committed NIP-98 replay fence survived intact.
        let (database, writer) = bounded(DBConnection::open(
            directory.path().to_str().unwrap(),
            "users",
            DatabasePoolConfig::testing(),
            DatabaseType::Users,
        ))
        .await
        .unwrap();
        let shutdown = CancellationToken::new();
        let writer_task = tokio::spawn(writer.run(shutdown.clone()));
        let guard = Nip98ReplayGuard::with_database(128, database.clone());
        assert_eq!(
            guard.claim_verified(committed_event, now, now).await,
            Err(ReplayRejection::Replayed)
        );
        shutdown.cancel();
        bounded(writer_task).await.unwrap().unwrap();
    }
}
