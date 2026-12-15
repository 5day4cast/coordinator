//! Leases on work that only one coordinator process may do at a time.
//!
//! During a blue/green deploy two coordinators share one database. Each competition, and each
//! singleton worker, is driven only by the process holding its lease. A lease expires unless its
//! holder renews it, so a crashed process's work moves to the other one. Taking a lease from
//! another holder raises its token, and state writes are fenced on the token, so a process that
//! lost a lease while working cannot overwrite the new holder's state.

use dashmap::DashMap;
use log::warn;
#[cfg(any(test, feature = "test-support"))]
use sqlx::Row;
use std::future::Future;
use std::time::Duration;
use time::OffsetDateTime;

use crate::db::{DBConnection, DatabaseWriteError};

/// A held lease. `token` fences writes made under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub resource: String,
    pub holder: String,
    pub token: i64,
}

impl Lease {
    /// The lease on driving one competition.
    pub fn competition_resource(competition_id: uuid::Uuid) -> String {
        format!("competition:{competition_id}")
    }
}

/// Leases count UNIX milliseconds, so a short lease is not cut short by rounding.
fn unix_now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn expiry(ttl: Duration) -> i64 {
    unix_now_ms().saturating_add(ttl.as_millis() as i64)
}

/// Take `resource` for `holder` until `ttl` from now, if nobody else holds it.
///
/// The holder's own lease is extended with the same token. An expired or released lease
/// passes to `holder` with a higher token.
pub async fn acquire_lease(
    db: &DBConnection,
    resource: &str,
    holder: &str,
    ttl: Duration,
) -> Result<Option<Lease>, DatabaseWriteError> {
    let (resource, holder) = (resource.to_owned(), holder.to_owned());
    db.execute_write(move |conn| {
        Box::pin(async move {
            let (expires_at, now) = (expiry(ttl), unix_now_ms());
            let token: Option<i64> = sqlx::query_scalar(
                "INSERT INTO leases (resource, holder, token, expires_at) VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT (resource) DO UPDATE SET
                     token = CASE WHEN leases.holder = excluded.holder
                         THEN leases.token ELSE leases.token + 1 END,
                     holder = excluded.holder,
                     expires_at = excluded.expires_at
                 WHERE leases.holder = excluded.holder OR leases.expires_at <= ?4
                 RETURNING token",
            )
            .bind(&resource)
            .bind(&holder)
            .bind(expires_at)
            .bind(now)
            .fetch_optional(&mut *conn)
            .await?;
            Ok(token.map(|token| Lease {
                resource,
                holder,
                token,
            }))
        })
    })
    .await
}

/// Extend a held lease. False if another holder has taken it.
async fn renew_lease_inner(
    db: &DBConnection,
    lease: &Lease,
    ttl: Duration,
) -> Result<bool, DatabaseWriteError> {
    let lease = lease.clone();
    db.execute_write(move |conn| {
        Box::pin(async move {
            let expires_at = expiry(ttl);
            let renewed = sqlx::query(
                "UPDATE leases SET expires_at = ?
                 WHERE resource = ? AND holder = ? AND token = ?",
            )
            .bind(expires_at)
            .bind(&lease.resource)
            .bind(&lease.holder)
            .bind(lease.token)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            Ok(renewed == 1)
        })
    })
    .await
}

/// Extend a held lease. False if another holder has taken it.
#[cfg(any(test, feature = "test-support"))]
pub async fn renew_lease(
    db: &DBConnection,
    lease: &Lease,
    ttl: Duration,
) -> Result<bool, DatabaseWriteError> {
    renew_lease_inner(db, lease, ttl).await
}

/// Give up a held lease, so another process can take it at once.
pub async fn release_lease(db: &DBConnection, lease: &Lease) -> Result<(), DatabaseWriteError> {
    let lease = lease.clone();
    db.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE leases SET expires_at = 0
                 WHERE resource = ? AND holder = ? AND token = ?",
            )
            .bind(&lease.resource)
            .bind(&lease.holder)
            .bind(lease.token)
            .execute(&mut *conn)
            .await?;
            Ok(())
        })
    })
    .await
}

/// Who holds `resource` now, if anyone.
#[cfg(any(test, feature = "test-support"))]
pub async fn lease_holder(db: &DBConnection, resource: &str) -> Result<Option<Lease>, sqlx::Error> {
    let row = sqlx::query("SELECT holder, token FROM leases WHERE resource = ? AND expires_at > ?")
        .bind(resource)
        .bind(unix_now_ms())
        .fetch_optional(db.read())
        .await?;
    row.map(|row| {
        Ok(Lease {
            resource: resource.to_owned(),
            holder: row.try_get("holder")?,
            token: row.try_get("token")?,
        })
    })
    .transpose()
}

/// Another coordinator took the lease while this one worked.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("another coordinator took the lease")]
pub struct LeaseLost;

/// Drive `work` to completion, renewing `lease` every third of `ttl` meanwhile.
///
/// The work always completes, since it may have side effects in flight. If the lease was lost
/// meanwhile, the result is `LeaseLost`, and fenced writes made under it will have failed.
pub async fn while_leased<F: Future>(
    db: &DBConnection,
    lease: &Lease,
    ttl: Duration,
    work: F,
) -> Result<F::Output, LeaseLost> {
    tokio::pin!(work);
    let every = (ttl / 3).max(Duration::from_millis(100));
    let mut renew = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut lost = false;
    loop {
        tokio::select! {
            output = &mut work => return if lost { Err(LeaseLost) } else { Ok(output) },
            _ = renew.tick(), if !lost => match renew_lease_inner(db, lease, ttl).await {
                Ok(true) => {}
                Ok(false) => lost = true,
                // A fenced write decides if the database stays unreachable.
                Err(e) => warn!("Cannot renew lease {}: {e}", lease.resource),
            },
        }
    }
}

/// Leases on background workers that must run in one coordinator process at a time, such as
/// the ones that pay winners. Each keeps its lease between ticks, so work stays in one process
/// until it stops.
///
/// A lease is extended at most every third of its `ttl`, as `while_leased` renews it, not on
/// every tick: a worker that ticks every few seconds would otherwise commit a write each time.
pub struct WorkerLeases {
    db: DBConnection,
    holder: String,
    ttl: Duration,
    /// Each held lease, and when its expiry was last set (taken before the write).
    held: DashMap<String, (Lease, tokio::time::Instant)>,
}

impl WorkerLeases {
    pub fn new(db: DBConnection, holder: String, ttl: Duration) -> Self {
        Self {
            db,
            holder,
            ttl,
            held: DashMap::new(),
        }
    }

    /// Run one tick of `worker`, if this process holds or can take its lease.
    /// `None` if another coordinator runs it.
    pub async fn tick<F: Future>(&self, worker: &str, work: F) -> Option<F::Output> {
        let resource = format!("worker:{worker}");
        let recent = self
            .held
            .get(&resource)
            .filter(|held| held.1.elapsed() < self.ttl / 3)
            .map(|held| held.0.clone());
        let lease = match recent {
            // Still held for at least two thirds of its ttl; fenced writes check it anyway.
            Some(lease) => lease,
            None => {
                let extended_at = tokio::time::Instant::now();
                let lease = match acquire_lease(&self.db, &resource, &self.holder, self.ttl).await {
                    Ok(Some(lease)) => lease,
                    Ok(None) => {
                        self.held.remove(&resource);
                        return None;
                    }
                    Err(e) => {
                        warn!("Cannot take the {worker} lease: {e}");
                        return None;
                    }
                };
                self.held
                    .insert(resource.clone(), (lease.clone(), extended_at));
                lease
            }
        };
        match while_leased(&self.db, &lease, self.ttl, work).await {
            Ok(output) => Some(output),
            Err(LeaseLost) => {
                warn!("Another coordinator took over the {worker}");
                self.held.remove(&resource);
                None
            }
        }
    }

    /// Hand `worker` over at once, when it stops.
    pub async fn release(&self, worker: &str) {
        if let Some((_, (lease, _))) = self.held.remove(&format!("worker:{worker}")) {
            if let Err(e) = release_lease(&self.db, &lease).await {
                warn!("Cannot release lease {}: {e}", lease.resource);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::db::{DatabasePoolConfig, DatabaseType};

    async fn open_db() -> (TempDir, DBConnection) {
        let dir = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            dir.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::testing(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        (dir, db)
    }

    #[tokio::test]
    async fn lease_acquisition_fences_competing_holders_and_raises_token_on_handover() {
        let (_dir, db) = open_db().await;
        let resource = Lease::competition_resource(uuid::Uuid::now_v7());
        let ttl = Duration::from_secs(30);

        let blue = acquire_lease(&db, &resource, "blue", ttl)
            .await
            .unwrap()
            .expect("blue acquires unowned lease");
        assert_eq!(blue.token, 1);
        assert_eq!(
            lease_holder(&db, &resource).await.unwrap(),
            Some(blue.clone())
        );
        assert!(
            acquire_lease(&db, &resource, "green", ttl)
                .await
                .unwrap()
                .is_none(),
            "green cannot steal active lease"
        );
        // Re-acquiring by the same holder keeps its token.
        let blue_again = acquire_lease(&db, &resource, "blue", ttl)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blue_again.token, blue.token);

        release_lease(&db, &blue).await.unwrap();
        assert_eq!(lease_holder(&db, &resource).await.unwrap(), None);

        let green = acquire_lease(&db, &resource, "green", ttl)
            .await
            .unwrap()
            .expect("green takes released lease");
        assert!(green.token > blue.token);
        assert!(!renew_lease(&db, &blue, ttl).await.unwrap());
        assert!(renew_lease(&db, &green, ttl).await.unwrap());

        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn worker_leases_run_singleton_workers_and_hand_over_on_release() {
        let (_dir, db) = open_db().await;
        let ttl = Duration::from_secs(30);
        let blue = WorkerLeases::new(db.clone(), "blue".into(), ttl);
        let green = WorkerLeases::new(db.clone(), "green".into(), ttl);

        assert_eq!(blue.tick("feedback-alerts", async { 1 }).await, Some(1));
        assert_eq!(green.tick("feedback-alerts", async { 2 }).await, None);

        blue.release("feedback-alerts").await;
        assert_eq!(green.tick("feedback-alerts", async { 3 }).await, Some(3));
        green.release("feedback-alerts").await;
        assert_eq!(blue.tick("feedback-alerts", async { 4 }).await, Some(4));

        db.close().await.unwrap();
    }
}
