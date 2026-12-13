//! Aggregate counts for the metrics listener. Each query is a single pass that returns a
//! handful of numbers; the listener caches the results between scrapes.

use sqlx::Row;
use time::OffsetDateTime;

use super::{states::CompetitionStatus, CompetitionStore, TicketStatus};

/// Counts of entries, tickets, payouts and payout jobs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoreCounts {
    /// Entries whose ticket has been paid (`EntryStatus::Paid`).
    pub entries_paid: i64,
    /// Entries whose owner completed signing (`EntryStatus::Signed`).
    pub entries_signed: i64,
    /// Tickets by the status `Ticket::get_status` reports.
    pub tickets: Vec<(TicketStatus, i64)>,
    pub payouts_pending: i64,
    pub payouts_succeeded: i64,
    pub payouts_failed: i64,
    /// Automatic payout jobs neither completed nor failed.
    pub payout_jobs_open: i64,
    /// Failed jobs whose entry is still unpaid and has no other job, open or completed. A job
    /// that failed and was replaced by one that paid, or is still trying, is not counted.
    pub payout_jobs_failed: i64,
    /// Open jobs that have failed at least once and wait for another try.
    pub payout_jobs_retrying: i64,
    /// Age of the oldest open job, 0 when none is open.
    pub oldest_open_payout_job_age_secs: i64,
}

/// Competitions by state, from one read of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompetitionCounts {
    /// Competitions by the state name their runner reports.
    pub states: Vec<(&'static str, i64)>,
    /// Competitions waiting for their funding to confirm whose last check could not read the
    /// chain. They are tried again, backing off, and never fail for it.
    pub funding_checks_failing: i64,
}

impl CompetitionStore {
    /// Competitions by the state name their runner reports, and those whose funding checks fail.
    pub async fn competition_state_counts(&self) -> Result<CompetitionCounts, sqlx::Error> {
        let mut counts = CompetitionCounts::default();
        // Counts need lifecycle fields and retained funding-check errors, not contracts.
        for competition in self.list_operator_competitions().await? {
            let status = CompetitionStatus::from(competition);
            let state = status.state_name();
            if let CompetitionStatus::FundingBroadcasted(waiting) = &status {
                use super::states::HasCompetitionData;
                if waiting.competition().failed_funding_checks() > 0 {
                    counts.funding_checks_failing += 1;
                }
            }
            match counts.states.iter_mut().find(|(name, _)| *name == state) {
                Some((_, count)) => *count += 1,
                None => counts.states.push((state, 1)),
            }
        }
        Ok(counts)
    }

    pub async fn store_counts(&self) -> Result<StoreCounts, sqlx::Error> {
        let pool = self.db_connection.read();

        let entries = sqlx::query(
            "SELECT
                COALESCE(SUM(tickets.paid_at IS NOT NULL), 0) AS paid,
                COALESCE(SUM(entries.signed_at IS NOT NULL), 0) AS signed
             FROM entries LEFT JOIN tickets ON entries.ticket_id = tickets.id",
        )
        .fetch_one(pool)
        .await?;

        // Mirrors `Ticket::get_status`: loaded tickets never reach their expiry, so a
        // ticket expires only when its unpaid reservation is older than 10 minutes.
        let ticket_rows = sqlx::query(
            "SELECT
                CASE
                    WHEN entries.id IS NOT NULL THEN 'used'
                    WHEN tickets.settled_at IS NOT NULL THEN 'settled'
                    WHEN tickets.paid_at IS NOT NULL THEN 'paid'
                    WHEN tickets.reserved_at IS NOT NULL
                         AND julianday(tickets.reserved_at) < julianday('now', '-10 minutes')
                        THEN 'expired'
                    WHEN tickets.reserved_at IS NOT NULL THEN 'reserved'
                    ELSE 'created'
                END AS status,
                COUNT(*) AS count
             FROM tickets LEFT JOIN entries ON entries.ticket_id = tickets.id
             GROUP BY status",
        )
        .fetch_all(pool)
        .await?;
        let mut tickets = Vec::with_capacity(ticket_rows.len());
        for row in ticket_rows {
            let status = match row.try_get::<String, _>("status")?.as_str() {
                "used" => TicketStatus::Used,
                "settled" => TicketStatus::Settled,
                "paid" => TicketStatus::Paid,
                "expired" => TicketStatus::Expired,
                "reserved" => TicketStatus::Reserved,
                _ => TicketStatus::Created,
            };
            tickets.push((status, row.try_get("count")?));
        }

        let payouts = sqlx::query(
            "SELECT
                COALESCE(SUM(succeed_at IS NOT NULL), 0) AS succeeded,
                COALESCE(SUM(succeed_at IS NULL AND failed_at IS NOT NULL), 0) AS failed,
                COALESCE(SUM(succeed_at IS NULL AND failed_at IS NULL), 0) AS pending
             FROM payouts",
        )
        .fetch_one(pool)
        .await?;

        // A failed job counts while nothing has made up for it: its entry has no payout that
        // succeeded and no job that is open or completed. At most one job per entry is not
        // failed (`one_live_payout_job_per_entry`).
        let jobs = sqlx::query(
            "SELECT
                COALESCE(SUM(completed_at IS NULL AND failed_at IS NULL), 0) AS open,
                COALESCE(SUM(failed_at IS NOT NULL
                    AND NOT EXISTS (SELECT 1 FROM payout_jobs AS later
                                    WHERE later.entry_id = payout_jobs.entry_id
                                      AND later.failed_at IS NULL)
                    AND NOT EXISTS (SELECT 1 FROM payouts
                                    WHERE payouts.entry_id = payout_jobs.entry_id
                                      AND payouts.succeed_at IS NOT NULL)), 0) AS failed,
                COALESCE(SUM(completed_at IS NULL AND failed_at IS NULL AND attempts > 0), 0)
                    AS retrying,
                MIN(CASE WHEN completed_at IS NULL AND failed_at IS NULL THEN created_at END)
                    AS oldest_open
             FROM payout_jobs",
        )
        .fetch_one(pool)
        .await?;
        let oldest_open: Option<i64> = jobs.try_get("oldest_open")?;
        let now = OffsetDateTime::now_utc().unix_timestamp();

        Ok(StoreCounts {
            entries_paid: entries.try_get("paid")?,
            entries_signed: entries.try_get("signed")?,
            tickets,
            payouts_pending: payouts.try_get("pending")?,
            payouts_succeeded: payouts.try_get("succeeded")?,
            payouts_failed: payouts.try_get("failed")?,
            payout_jobs_open: jobs.try_get("open")?,
            payout_jobs_failed: jobs.try_get("failed")?,
            payout_jobs_retrying: jobs.try_get("retrying")?,
            oldest_open_payout_job_age_secs: oldest_open
                .map(|created| now.saturating_sub(created).max(0))
                .unwrap_or(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::competitions::{Competition, CreateEvent};
    use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
    use uuid::Uuid;

    fn competition() -> Competition {
        let start = OffsetDateTime::now_utc() + time::Duration::days(1);
        Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: start + time::Duration::days(2),
            start_observation_date: start,
            end_observation_date: start + time::Duration::DAY,
            locations: vec!["KORD".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 6,
            entry_fee: 1_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(10),
            total_competition_pool: 4_500,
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
    async fn counts_follow_the_domain_statuses() {
        let directory = tempfile::tempdir().unwrap();
        let database = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let store = CompetitionStore::new(database.clone());

        assert_eq!(
            store.competition_state_counts().await.unwrap(),
            CompetitionCounts::default()
        );
        assert_eq!(store.store_counts().await.unwrap(), StoreCounts::default());

        let event = competition();
        let event_id = event.id;
        store
            .add_competition_with_tickets(event, vec![])
            .await
            .unwrap();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    let event = event_id.to_string();
                    for (ticket, reserved, paid, settled) in [
                        ("t-created", None, None, None),
                        ("t-reserved", Some("-1 minutes"), None, None),
                        ("t-expired", Some("-30 minutes"), None, None),
                        ("t-paid", Some("-2 minutes"), Some("-1 minutes"), None),
                        (
                            "t-used-1",
                            Some("-9 minutes"),
                            Some("-8 minutes"),
                            Some("-7 minutes"),
                        ),
                        ("t-used-2", Some("-9 minutes"), Some("-8 minutes"), None),
                        ("t-used-3", Some("-9 minutes"), Some("-8 minutes"), None),
                        ("t-used-4", Some("-9 minutes"), Some("-8 minutes"), None),
                        ("t-used-5", Some("-9 minutes"), Some("-8 minutes"), None),
                    ] {
                        sqlx::query(
                            "INSERT INTO tickets (id, event_id, encrypted_preimage, hash,
                                 reserved_at, paid_at, settled_at)
                             VALUES (?, ?, 'encrypted', ?,
                                 datetime('now', ?), datetime('now', ?), datetime('now', ?))",
                        )
                        .bind(ticket)
                        .bind(&event)
                        .bind(format!("hash-{ticket}"))
                        .bind(reserved)
                        .bind(paid)
                        .bind(settled)
                        .execute(&mut *conn)
                        .await?;
                    }
                    for (entry, ticket, signed) in [
                        ("e-1", "t-used-1", true),
                        ("e-2", "t-used-2", false),
                        ("e-3", "t-used-3", false),
                        ("e-4", "t-used-4", false),
                        ("e-5", "t-used-5", false),
                    ] {
                        sqlx::query(
                            "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey,
                                 payout_hash, entry_submission, signed_at)
                             VALUES (?, ?, ?, 'owner', ?, ?, '{}',
                                 CASE WHEN ? THEN datetime('now') END)",
                        )
                        .bind(entry)
                        .bind(&event)
                        .bind(ticket)
                        .bind(format!("pubkey-{entry}"))
                        .bind(format!("hash-{entry}"))
                        .bind(signed)
                        .execute(&mut *conn)
                        .await?;
                    }
                    for (payout, entry, succeeded, failed) in [
                        ("p-failed", "e-1", false, true),
                        ("p-succeeded", "e-1", true, false),
                        ("p-pending", "e-2", false, false),
                        ("p-by-invoice", "e-5", true, false),
                    ] {
                        sqlx::query(
                            "INSERT INTO payouts (id, entry_id, payout_payment_request,
                                 payout_amount_sats, initiated_at, succeed_at, failed_at)
                             VALUES (?, ?, 'lnbc', 1, datetime('now'),
                                 CASE WHEN ? THEN datetime('now') END,
                                 CASE WHEN ? THEN datetime('now') END)",
                        )
                        .bind(payout)
                        .bind(entry)
                        .bind(succeeded)
                        .bind(failed)
                        .execute(&mut *conn)
                        .await?;
                    }
                    // e-1's failed job was replaced by one that paid, e-3's by one still trying,
                    // and e-5 was paid by a payout no job records; only e-4's stands.
                    for (job, entry, age, attempts, completed, failed) in [
                        ("j-done", "e-1", 900, 0, true, false),
                        ("j-gave-up", "e-1", 800, 3, false, true),
                        ("j-open", "e-2", 600, 0, false, false),
                        ("j-retrying", "e-3", 60, 2, false, false),
                        ("j-replaced", "e-3", 700, 1, false, true),
                        ("j-failed", "e-4", 500, 1, false, true),
                        ("j-failed-then-paid", "e-5", 400, 1, false, true),
                    ] {
                        sqlx::query(
                            "INSERT INTO payout_jobs (id, entry_id, request_json, created_at,
                                 retry_at, attempts, completed_at, failed_at)
                             VALUES (?, ?, '{}', ?, ?, ?,
                                 CASE WHEN ? THEN ? END, CASE WHEN ? THEN ? END)",
                        )
                        .bind(job)
                        .bind(entry)
                        .bind(now - age)
                        .bind(now)
                        .bind(attempts)
                        .bind(completed)
                        .bind(now)
                        .bind(failed)
                        .bind(now)
                        .execute(&mut *conn)
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();

        // Five entries without a full field: the competition still collects entries.
        assert_eq!(
            store.competition_state_counts().await.unwrap().states,
            vec![("collecting_entries", 1)]
        );
        let mut counts = store.store_counts().await.unwrap();
        counts
            .tickets
            .sort_by_key(|(status, _)| format!("{status:?}"));
        let mut expected_tickets = vec![
            (TicketStatus::Created, 1),
            (TicketStatus::Reserved, 1),
            (TicketStatus::Expired, 1),
            (TicketStatus::Paid, 1),
            (TicketStatus::Used, 5),
        ];
        expected_tickets.sort_by_key(|(status, _)| format!("{status:?}"));
        assert!(
            (600..700).contains(&counts.oldest_open_payout_job_age_secs),
            "{counts:?}"
        );
        assert_eq!(
            counts,
            StoreCounts {
                entries_paid: 5,
                entries_signed: 1,
                tickets: expected_tickets,
                payouts_pending: 1,
                payouts_succeeded: 2,
                payouts_failed: 1,
                payout_jobs_open: 2,
                payout_jobs_failed: 1,
                payout_jobs_retrying: 1,
                oldest_open_payout_job_age_secs: counts.oldest_open_payout_job_age_secs,
            }
        );
        // Finished competitions must not decode their historical contract blobs at scrape time.
        database.execute_write(move |conn| Box::pin(async move {
            sqlx::query("UPDATE competitions SET completed_at = '2026-10-08T00:00:00Z', signed_contract = 'not-json' WHERE id = ?")
                .bind(event_id.to_string()).execute(&mut *conn).await?;
            Ok(())
        })).await.unwrap();
        assert_eq!(
            store.competition_state_counts().await.unwrap().states,
            vec![("completed", 1)]
        );
        database.close().await.unwrap();
    }
}
