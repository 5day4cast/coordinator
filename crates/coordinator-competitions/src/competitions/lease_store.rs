//! Competition lease helpers and cross-process competition wake log.
//!
//! Generic SQLite lease storage and [`WorkerLeases`] live in `coordinator_infra::lease_store`
//! so both competition/payment/recovery workers and `coordinator_social` share them without
//! coupling back to `CompetitionStore`.

use log::warn;
use sqlx::Row;
use std::future::Future;
use std::time::Duration;
use time::OffsetDateTime;

use super::CompetitionStore;
use coordinator_infra::db::DatabaseWriteError;

pub use coordinator_infra::lease_store::{Lease, LeaseLost, WorkerLeases};

fn unix_now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

impl CompetitionStore {
    /// Admit one Arkade kickoff across all coordinator processes. Pools share
    /// enclave CPU, so competing kickoffs must wait before joining a timed batch.
    /// Keep renewing until work completes, including when it returns an error;
    /// never cancel financial side effects because another lease was observed.
    pub async fn with_arkade_kickoff<F: Future>(
        &self,
        work: F,
    ) -> Result<Option<F::Output>, anyhow::Error> {
        const TTL: Duration = Duration::from_secs(300);
        // A distinct holder per invocation also excludes competing pools in one
        // process: acquire_lease otherwise permits the holder to renew itself.
        let holder = uuid::Uuid::now_v7().to_string();
        let Some(lease) = self.acquire_lease("arkade:kickoff", &holder, TTL).await? else {
            return Ok(None);
        };
        let result = while_leased(self, &lease, TTL, work).await;
        if let Err(error) = self.release_lease(&lease).await {
            warn!("Cannot release Arkade kickoff capacity: {error}");
        }
        result
            .map(Some)
            .map_err(|_| anyhow::anyhow!("Arkade kickoff capacity lease was lost"))
    }

    /// Take `resource` for `holder` until `ttl` from now, if nobody else holds it.
    ///
    /// The holder's own lease is extended with the same token. An expired or released lease
    /// passes to `holder` with a higher token.
    pub async fn acquire_lease(
        &self,
        resource: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>, DatabaseWriteError> {
        coordinator_infra::lease_store::acquire_lease(&self.db_connection, resource, holder, ttl)
            .await
    }

    /// Give up a held lease, so another process can take it at once.
    pub async fn release_lease(&self, lease: &Lease) -> Result<(), DatabaseWriteError> {
        coordinator_infra::lease_store::release_lease(&self.db_connection, lease).await
    }

    /// Record a wake, so another coordinator driving the competition sees it.
    pub async fn record_wake(
        &self,
        competition_id: uuid::Uuid,
        origin: &str,
    ) -> Result<(), DatabaseWriteError> {
        let origin = origin.to_owned();
        let now = unix_now();
        self.db_connection
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO competition_wakes (competition_id, origin, woken_at) VALUES (?, ?, ?)",
                    )
                    .bind(competition_id.to_string())
                    .bind(&origin)
                    .bind(now)
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
    }

    /// Wakes other coordinators recorded after `after`, and the last sequence number seen.
    pub async fn wakes_since(
        &self,
        after: i64,
        origin: &str,
    ) -> Result<(Vec<uuid::Uuid>, i64), sqlx::Error> {
        let rows = sqlx::query(
            "SELECT seq, competition_id, origin FROM competition_wakes WHERE seq > ? ORDER BY seq",
        )
        .bind(after)
        .fetch_all(self.db_connection.read())
        .await?;
        let mut last = after;
        let mut woken = Vec::new();
        for row in rows {
            last = last.max(row.try_get::<i64, _>("seq")?);
            if row.try_get::<String, _>("origin")? == origin {
                continue;
            }
            let id: String = row.try_get("competition_id")?;
            woken.push(uuid::Uuid::parse_str(&id).map_err(|e| sqlx::Error::Decode(Box::new(e)))?);
        }
        Ok((woken, last))
    }

    /// The latest wake's sequence number, where a starting coordinator begins polling.
    pub async fn last_wake(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM competition_wakes")
            .fetch_one(self.db_connection.read())
            .await
    }

    /// Forget wakes older than `age`; every coordinator has polled them by then.
    #[sole_writer::write(db = self.db_connection, conn, now)]
    pub async fn prune_wakes(&self, age: Duration) -> Result<(), DatabaseWriteError> {
        let before = now.unix_timestamp().saturating_sub(age.as_secs() as i64);
        sqlx::query("DELETE FROM competition_wakes WHERE woken_at < ?")
            .bind(before)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }
}

/// Drive `work` to completion, renewing `lease` every third of `ttl` meanwhile.
///
/// The work always completes, since it may have side effects in flight. If the lease was lost
/// meanwhile, the result is `LeaseLost`, and fenced writes made under it will have failed.
pub async fn while_leased<F: Future>(
    store: &CompetitionStore,
    lease: &Lease,
    ttl: Duration,
    work: F,
) -> Result<F::Output, LeaseLost> {
    coordinator_infra::lease_store::while_leased(&store.db_connection, lease, ttl, work).await
}

#[cfg(test)]
impl CompetitionStore {
    /// Extend a held lease. False if another holder has taken it.
    pub async fn renew_lease(
        &self,
        lease: &Lease,
        ttl: Duration,
    ) -> Result<bool, DatabaseWriteError> {
        coordinator_infra::lease_store::renew_lease(&self.db_connection, lease, ttl).await
    }

    /// Who holds `resource` now, if anyone.
    pub async fn lease_holder(&self, resource: &str) -> Result<Option<Lease>, sqlx::Error> {
        coordinator_infra::lease_store::lease_holder(&self.db_connection, resource).await
    }
}
