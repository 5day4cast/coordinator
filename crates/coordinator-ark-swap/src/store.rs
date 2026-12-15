//! Swaps, persisted in SQLite so a restart resumes every swap where it stopped.

use std::path::Path;
use std::str::FromStr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use anyhow::Context;

use serde::Serialize;
use sole_writer::{Database, NoopObserver, OpenOptions, Writer};
use sqlx::{Row, SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::preimages::{PreimageKey, Row as PreimageRow};

const WRITE_QUEUE_CAPACITY: usize = 256;
const READER_CONNECTIONS: u32 = 4;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const QUEUE_WAIT: Duration = Duration::from_secs(5);

/// Where a swap is.
///
/// `AwaitingPayment` → `PayingEscrow` → `EscrowPaid` → `Settled`.
/// A swap ends `Expired` if nobody pays, or `Failed` if the escrow could not be paid and the invoice was cancelled.
/// `Unsettled` means the escrow was paid but the invoice could not be settled; it needs an operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapState {
    AwaitingPayment,
    PayingEscrow,
    EscrowPaid,
    Settled,
    Expired,
    Failed,
    Unsettled,
}

impl SwapState {
    pub fn is_final(self) -> bool {
        matches!(
            self,
            SwapState::Settled | SwapState::Expired | SwapState::Failed | SwapState::Unsettled
        )
    }

    fn as_str(self) -> &'static str {
        match self {
            SwapState::AwaitingPayment => "awaiting_payment",
            SwapState::PayingEscrow => "paying_escrow",
            SwapState::EscrowPaid => "escrow_paid",
            SwapState::Settled => "settled",
            SwapState::Expired => "expired",
            SwapState::Failed => "failed",
            SwapState::Unsettled => "unsettled",
        }
    }
}

impl FromStr for SwapState {
    type Err = anyhow::Error;

    fn from_str(state: &str) -> anyhow::Result<Self> {
        Ok(match state {
            "awaiting_payment" => SwapState::AwaitingPayment,
            "paying_escrow" => SwapState::PayingEscrow,
            "escrow_paid" => SwapState::EscrowPaid,
            "settled" => SwapState::Settled,
            "expired" => SwapState::Expired,
            "failed" => SwapState::Failed,
            "unsettled" => SwapState::Unsettled,
            other => anyhow::bail!("unknown swap state {other}"),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Swap {
    pub id: Uuid,
    pub escrow_address: String,
    pub amount_sat: u64,
    pub payment_hash: String,
    /// Never leaves the service: revealing it lets anyone settle the invoice. Stored sealed; see
    /// `preimages.rs`.
    #[serde(skip)]
    pub preimage: String,
    pub invoice: String,
    pub state: SwapState,
    /// The escrow VTXO this swap paid.
    pub escrow_vtxo: Option<String>,
    /// While paying, the transaction reserved before SubmitTx. Only the state
    /// and matching escrow output establish whether payment completed.
    pub ark_txid: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
    /// Lookups of the escrow VTXO after the swap settled without it, the time the next is due
    /// (UNIX seconds), and when the service gave up looking.
    pub vtxo_lookups: u32,
    pub vtxo_lookup_after: Option<i64>,
    pub vtxo_lookup_gave_up_at: Option<i64>,
    /// Submission reservation time (UNIX seconds). Older rows may lack its txid.
    /// Attempts also count preparation failures that never reached SubmitTx.
    pub pay_attempted_at: Option<i64>,
    pub pay_attempts: u32,
}

/// Minimal metadata for an explicitly authorized recovery. Never load preimages.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct RecoveryCandidate {
    pub id: String,
    pub escrow_address: String,
    pub payment_hash: String,
    pub ark_txid: Option<String>,
}

/// Pure SQL queries for swaps, refunds, leases, and indexer budget/backoff.
/// Reads run against `&SqlitePool` and writes run against `&mut SqliteConnection`
/// inside the sole writer's `BEGIN IMMEDIATE` transaction.
#[derive(Clone)]
struct SwapSql {
    preimages: PreimageKey,
}

impl SwapSql {
    async fn reserve_indexer_request(
        &self,
        conn: &mut SqliteConnection,
        now_ms: i64,
        priority: ark_grpc::VtxoRequestPriority,
    ) -> anyhow::Result<Option<Duration>> {
        use crate::indexer_budget::{BACKGROUND_REQUESTS, REQUESTS, WINDOW_MS};
        let ceiling = match priority {
            ark_grpc::VtxoRequestPriority::Payment => REQUESTS,
            ark_grpc::VtxoRequestPriority::Background => BACKGROUND_REQUESTS,
        };
        let cutoff = now_ms.saturating_sub(WINDOW_MS);
        sqlx::query("DELETE FROM indexer_request_budget WHERE requested_at_ms <= ?")
            .bind(cutoff)
            .execute(&mut *conn)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO indexer_request_budget (requested_at_ms)
             SELECT ? WHERE (SELECT COUNT(*) FROM indexer_request_budget) < ?",
        )
        .bind(now_ms)
        .bind(ceiling)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if inserted == 1 {
            return Ok(None);
        }
        let oldest: Option<i64> =
            sqlx::query_scalar("SELECT MIN(requested_at_ms) FROM indexer_request_budget")
                .fetch_one(&mut *conn)
                .await?;
        // A concurrent caller may have just expired the rows. Retry locally;
        // never grant without successfully recording the INSERT above.
        let wait_ms = oldest
            .map(|oldest| oldest.saturating_add(WINDOW_MS).saturating_sub(now_ms))
            .unwrap_or(1)
            .max(1) as u64;
        Ok(Some(Duration::from_millis(wait_ms)))
    }

    async fn is_indexer_lookup_due(
        &self,
        pool: &SqlitePool,
        purpose: &str,
        id: Uuid,
        now: i64,
    ) -> anyhow::Result<bool> {
        let retry_after: Option<i64> = sqlx::query_scalar(
            "SELECT retry_after FROM indexer_backoff WHERE purpose = ? AND id = ?",
        )
        .bind(purpose)
        .bind(id.to_string())
        .fetch_optional(pool)
        .await?;
        Ok(retry_after.is_none_or(|after| after <= now))
    }

    async fn reserve_indexer_lookup(
        &self,
        conn: &mut SqliteConnection,
        purpose: &str,
        id: Uuid,
        now: i64,
    ) -> anyhow::Result<bool> {
        let key = id.to_string();
        let previous = sqlx::query(
            "SELECT attempts, retry_after FROM indexer_backoff WHERE purpose = ? AND id = ?",
        )
        .bind(purpose)
        .bind(&key)
        .fetch_optional(&mut *conn)
        .await?;
        if previous
            .as_ref()
            .is_some_and(|row| row.get::<i64, _>("retry_after") > now)
        {
            return Ok(false);
        }
        let attempts = previous.map(|row| row.get::<i64, _>("attempts"));
        let next_attempt = attempts
            .unwrap_or(0)
            .saturating_add(1)
            .min(i64::from(u32::MAX));
        let wait =
            crate::indexer_backoff::delay_secs(next_attempt as u32, &mut rand08::thread_rng());
        let changed = sqlx::query(
            "INSERT INTO indexer_backoff (purpose, id, attempts, retry_after) VALUES (?, ?, ?, ?)
             ON CONFLICT (purpose, id) DO UPDATE SET attempts = excluded.attempts, retry_after = excluded.retry_after
             WHERE indexer_backoff.retry_after <= ? AND indexer_backoff.attempts = ?",
        )
        .bind(purpose)
        .bind(&key)
        .bind(next_attempt)
        .bind(now.saturating_add(wait))
        .bind(now)
        .bind(attempts.unwrap_or(0))
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed == 1 {
            log::info!("ark_indexer_lookup purpose={purpose} id={id} attempt={next_attempt} next_in_secs={wait}");
        }
        Ok(changed == 1)
    }

    async fn clear_indexer_lookup(
        &self,
        conn: &mut SqliteConnection,
        purpose: &str,
        id: Uuid,
    ) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM indexer_backoff WHERE purpose = ? AND id = ?")
            .bind(purpose)
            .bind(id.to_string())
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    async fn take_lease(
        &self,
        conn: &mut SqliteConnection,
        holder: &str,
        now_ms: i64,
        expires_at_ms: i64,
    ) -> anyhow::Result<bool> {
        let taken = sqlx::query(
            "INSERT INTO worker_lease (id, holder, expires_at) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET holder = excluded.holder, expires_at = excluded.expires_at
             WHERE worker_lease.holder = excluded.holder OR worker_lease.expires_at <= ?3",
        )
        .bind(holder)
        .bind(expires_at_ms)
        .bind(now_ms)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        Ok(taken == 1)
    }

    async fn holds_lease(&self, pool: &SqlitePool, holder: &str) -> anyhow::Result<bool> {
        let row = sqlx::query("SELECT 1 FROM worker_lease WHERE holder = ? AND expires_at > ?")
            .bind(holder)
            .bind(now_ms())
            .fetch_optional(pool)
            .await?;
        Ok(row.is_some())
    }

    async fn release_lease(&self, conn: &mut SqliteConnection, holder: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE worker_lease SET expires_at = 0 WHERE holder = ?")
            .bind(holder)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    async fn insert_swap(
        &self,
        conn: &mut SqliteConnection,
        swap: &Swap,
        sealed_preimage: &[u8],
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO swaps (id, escrow_address, amount_sat, payment_hash, preimage,
                preimage_ciphertext, invoice, state, escrow_vtxo, ark_txid, error, created_at,
                updated_at, expires_at, vtxo_lookups, vtxo_lookup_after, vtxo_lookup_gave_up_at,
                pay_attempted_at, pay_attempts)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(swap.id.to_string())
        .bind(&swap.escrow_address)
        .bind(swap.amount_sat as i64)
        .bind(&swap.payment_hash)
        // Only the sealed copy is kept. The column predates sealing and cannot be null.
        .bind("")
        .bind(sealed_preimage)
        .bind(&swap.invoice)
        .bind(swap.state.as_str())
        .bind(&swap.escrow_vtxo)
        .bind(&swap.ark_txid)
        .bind(&swap.error)
        .bind(swap.created_at)
        .bind(swap.updated_at)
        .bind(swap.expires_at)
        .bind(swap.vtxo_lookups)
        .bind(swap.vtxo_lookup_after)
        .bind(swap.vtxo_lookup_gave_up_at)
        .bind(swap.pay_attempted_at)
        .bind(swap.pay_attempts)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn update_swap(&self, conn: &mut SqliteConnection, swap: &Swap) -> anyhow::Result<()> {
        // Refuse to downgrade a terminal swap (settled/failed) back to an active state or
        // wipe an already-recorded escrow_vtxo/ark_txid if a stale former lease holder writes.
        let target_is_final = i64::from(swap.state.is_final());
        let changed = sqlx::query(
            "UPDATE swaps
             SET state = ?,
                 escrow_vtxo = COALESCE(?, escrow_vtxo),
                 ark_txid = COALESCE(?, ark_txid),
                 error = ?,
                 updated_at = ?,
                 vtxo_lookups = ?,
                 vtxo_lookup_after = ?,
                 vtxo_lookup_gave_up_at = ?,
                 pay_attempted_at = COALESCE(?, pay_attempted_at),
                 pay_attempts = MAX(pay_attempts, ?)
             WHERE id = ?
               AND (state NOT IN ('settled', 'failed') OR ? = 1)
               AND (ark_txid IS NULL OR ark_txid = ?)
               AND NOT (state = 'escrow_paid' AND ? = 'paying_escrow')",
        )
        .bind(swap.state.as_str())
        .bind(&swap.escrow_vtxo)
        .bind(&swap.ark_txid)
        .bind(&swap.error)
        .bind(swap.updated_at)
        .bind(swap.vtxo_lookups)
        .bind(swap.vtxo_lookup_after)
        .bind(swap.vtxo_lookup_gave_up_at)
        .bind(swap.pay_attempted_at)
        .bind(swap.pay_attempts)
        .bind(swap.id.to_string())
        .bind(target_is_final)
        .bind(&swap.ark_txid)
        .bind(swap.state.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed == 0 {
            anyhow::bail!(
                "swap {} changed; refusing stale update to {:?}",
                swap.id,
                swap.state
            );
        }
        Ok(())
    }

    async fn get(&self, pool: &SqlitePool, id: Uuid) -> anyhow::Result<Option<Swap>> {
        let row = sqlx::query("SELECT * FROM swaps WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await?;
        row.map(|row| self.swap_row(&row)).transpose()
    }

    async fn open_for_escrow(
        &self,
        pool: &SqlitePool,
        escrow_address: &str,
    ) -> anyhow::Result<Option<Swap>> {
        let rows =
            sqlx::query("SELECT * FROM swaps WHERE escrow_address = ? ORDER BY created_at DESC")
                .bind(escrow_address)
                .fetch_all(pool)
                .await?;
        for row in rows {
            let swap = self.swap_row(&row)?;
            if !swap.state.is_final() {
                return Ok(Some(swap));
            }
        }
        Ok(None)
    }

    async fn for_payment_hash(
        &self,
        pool: &SqlitePool,
        payment_hash: &str,
    ) -> anyhow::Result<Option<Swap>> {
        let row = sqlx::query("SELECT * FROM swaps WHERE payment_hash = ?")
            .bind(payment_hash)
            .fetch_optional(pool)
            .await?;
        row.map(|row| self.swap_row(&row)).transpose()
    }

    async fn without_escrow_vtxo(&self, pool: &SqlitePool) -> anyhow::Result<Vec<Swap>> {
        let rows = sqlx::query(
            "SELECT * FROM swaps WHERE escrow_vtxo IS NULL
             AND state IN ('escrow_paid', 'settled', 'unsettled') ORDER BY created_at",
        )
        .fetch_all(pool)
        .await?;
        rows.iter().map(|row| self.swap_row(row)).collect()
    }

    async fn payment_hash_used(
        &self,
        pool: &SqlitePool,
        payment_hash: &str,
    ) -> anyhow::Result<bool> {
        let row = sqlx::query("SELECT 1 FROM swaps WHERE payment_hash = ?")
            .bind(payment_hash)
            .fetch_optional(pool)
            .await?;
        Ok(row.is_some())
    }

    async fn unpaid_swap_sat(&self, pool: &SqlitePool) -> anyhow::Result<u64> {
        let row = sqlx::query(
            "SELECT COALESCE(SUM(amount_sat), 0) AS promised FROM swaps
             WHERE state IN ('awaiting_payment', 'paying_escrow')",
        )
        .fetch_one(pool)
        .await?;
        Ok(row.try_get::<i64, _>("promised")? as u64)
    }

    async fn unfinished(&self, pool: &SqlitePool) -> anyhow::Result<Vec<Swap>> {
        let rows = sqlx::query(
            "SELECT * FROM swaps
             WHERE state IN ('awaiting_payment', 'paying_escrow', 'escrow_paid')
             ORDER BY CASE state WHEN 'escrow_paid' THEN 0 WHEN 'paying_escrow' THEN 1 ELSE 2 END,
                      created_at",
        )
        .fetch_all(pool)
        .await?;
        Ok(self.decode_healthy_swaps("unfinished", &rows))
    }

    async fn vtxo_lookups_due(&self, pool: &SqlitePool, now: i64) -> anyhow::Result<Vec<Swap>> {
        let rows = sqlx::query(
            "SELECT * FROM swaps
             WHERE state = 'settled' AND escrow_vtxo IS NULL AND ark_txid IS NOT NULL
               AND vtxo_lookup_gave_up_at IS NULL
               AND (vtxo_lookup_after IS NULL OR vtxo_lookup_after <= ?)
             ORDER BY created_at",
        )
        .bind(now)
        .fetch_all(pool)
        .await?;
        Ok(self.decode_healthy_swaps("vtxo_lookups_due", &rows))
    }

    /// Decode a batch of swap rows, isolating any single corrupted/unreadable row so healthy swaps
    /// keep advancing instead of stalling the whole worker loop.
    fn decode_healthy_swaps(&self, query: &str, rows: &[sqlx::sqlite::SqliteRow]) -> Vec<Swap> {
        let mut swaps = Vec::with_capacity(rows.len());
        for row in rows {
            match self.swap_row(row) {
                Ok(swap) => swaps.push(swap),
                Err(error) => {
                    let row_id = row
                        .try_get::<String, _>("id")
                        .unwrap_or_else(|_| "<unknown>".to_string());
                    log::error!(
                        "skipping corrupted swap row {row_id} in {query} so healthy swaps can proceed: {error:#}"
                    );
                }
            }
        }
        swaps
    }

    async fn insert_refund(
        &self,
        conn: &mut SqliteConnection,
        refund: &Refund,
        sealed_preimage: Option<&[u8]>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO refunds (id, payment_hash, amount_sat, player_key, deadline,
                swap_tap_tree, swap_address, state, preimage, preimage_ciphertext, swap_vtxo,
                claim_txid, error, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(refund.id.to_string())
        .bind(&refund.payment_hash)
        .bind(refund.amount_sat as i64)
        .bind(&refund.player_key)
        .bind(refund.deadline)
        .bind(&refund.swap_tap_tree)
        .bind(&refund.swap_address)
        .bind(refund.state.as_str())
        .bind(None::<String>)
        .bind(sealed_preimage)
        .bind(&refund.swap_vtxo)
        .bind(&refund.claim_txid)
        .bind(&refund.error)
        .bind(refund.created_at)
        .bind(refund.updated_at)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn update_refund(
        &self,
        conn: &mut SqliteConnection,
        refund: &Refund,
        sealed_preimage: Option<&[u8]>,
    ) -> anyhow::Result<()> {
        // Never wipe an already-sealed preimage, swap_vtxo, or claim_txid, and never revert
        // a claimed refund back to an earlier state.
        sqlx::query(
            "UPDATE refunds
             SET state = ?,
                 preimage = NULL,
                 preimage_ciphertext = COALESCE(?, preimage_ciphertext),
                 swap_vtxo = COALESCE(?, swap_vtxo),
                 claim_txid = COALESCE(?, claim_txid),
                 error = ?,
                 updated_at = ?
             WHERE id = ?
               AND (state <> 'claimed' OR ? = 'claimed')",
        )
        .bind(refund.state.as_str())
        .bind(sealed_preimage)
        .bind(&refund.swap_vtxo)
        .bind(&refund.claim_txid)
        .bind(&refund.error)
        .bind(refund.updated_at)
        .bind(refund.id.to_string())
        .bind(refund.state.as_str())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn record_refund_preimage(
        &self,
        conn: &mut SqliteConnection,
        id: Uuid,
        preimage: [u8; 32],
        updated_at: i64,
    ) -> anyhow::Result<Refund> {
        use sha2::{Digest, Sha256};
        let row = sqlx::query("SELECT * FROM refunds WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .with_context(|| format!("no refund {id}"))?;
        let current = self.refund_row(&row)?;
        let hash: [u8; 32] = Sha256::digest(preimage).into();
        anyhow::ensure!(
            hex::encode(hash) == current.payment_hash,
            "this preimage does not settle the refund's invoice"
        );
        if current.preimage.is_none() && current.state != RefundState::Claimed {
            let preimage_hex = hex::encode(preimage);
            let sealed = self.seal(
                PreimageRow::Refund,
                id,
                &current.payment_hash,
                &preimage_hex,
            )?;
            sqlx::query(
                "UPDATE refunds
                 SET state = 'paid',
                     preimage = NULL,
                     preimage_ciphertext = ?,
                     error = NULL,
                     updated_at = ?
                 WHERE id = ? AND state <> 'claimed' AND preimage_ciphertext IS NULL",
            )
            .bind(&sealed)
            .bind(updated_at)
            .bind(id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        let reloaded = sqlx::query("SELECT * FROM refunds WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *conn)
            .await?;
        self.refund_row(&reloaded)
    }

    async fn mark_refund_reclaimable(
        &self,
        conn: &mut SqliteConnection,
        id: Uuid,
        had_preimage: bool,
        error: Option<&str>,
        updated_at: i64,
    ) -> anyhow::Result<bool> {
        let changed = if had_preimage {
            sqlx::query(
                "UPDATE refunds
                 SET state = 'reclaimable', error = ?, updated_at = ?
                 WHERE id = ? AND state = 'paid' AND claim_txid IS NULL",
            )
            .bind(error)
            .bind(updated_at)
            .bind(id.to_string())
            .execute(&mut *conn)
            .await?
            .rows_affected()
        } else {
            sqlx::query(
                "UPDATE refunds
                 SET state = 'reclaimable', error = ?, updated_at = ?
                 WHERE id = ? AND state = 'minted'
                   AND preimage IS NULL AND preimage_ciphertext IS NULL",
            )
            .bind(error)
            .bind(updated_at)
            .bind(id.to_string())
            .execute(&mut *conn)
            .await?
            .rows_affected()
        };
        Ok(changed == 1)
    }

    async fn refund(&self, pool: &SqlitePool, id: Uuid) -> anyhow::Result<Option<Refund>> {
        let row = sqlx::query("SELECT * FROM refunds WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await?;
        row.as_ref().map(|row| self.refund_row(row)).transpose()
    }

    async fn refund_for_hash(
        &self,
        pool: &SqlitePool,
        payment_hash: &str,
    ) -> anyhow::Result<Option<Refund>> {
        let row = sqlx::query("SELECT * FROM refunds WHERE payment_hash = ?")
            .bind(payment_hash)
            .fetch_optional(pool)
            .await?;
        row.as_ref().map(|row| self.refund_row(row)).transpose()
    }

    async fn unclaimed_refunds(&self, pool: &SqlitePool) -> anyhow::Result<Vec<Refund>> {
        let rows = sqlx::query(
            "SELECT * FROM refunds
             WHERE state IN ('minted', 'paid')
                OR (state = 'reclaimable' AND claim_txid IS NULL
                    AND (preimage IS NOT NULL OR preimage_ciphertext IS NOT NULL))
             ORDER BY created_at",
        )
        .fetch_all(pool)
        .await?;
        let mut refunds = Vec::with_capacity(rows.len());
        for row in &rows {
            match self.refund_row(row) {
                Ok(refund) => refunds.push(refund),
                Err(error) => {
                    let row_id = row
                        .try_get::<String, _>("id")
                        .unwrap_or_else(|_| "<unknown>".to_string());
                    log::error!(
                        "skipping corrupted refund row {row_id} in unclaimed_refunds so healthy refunds can proceed: {error:#}"
                    );
                }
            }
        }
        Ok(refunds)
    }

    async fn apply_sealed_batch(
        &self,
        conn: &mut SqliteConnection,
        update_sql: &'static str,
        updates: &[(String, Vec<u8>)],
    ) -> anyhow::Result<u64> {
        let mut sealed = 0;
        for (id, ciphertext) in updates {
            sealed += sqlx::query(update_sql)
                .bind(ciphertext)
                .bind(id)
                .execute(&mut *conn)
                .await?
                .rows_affected();
        }
        Ok(sealed)
    }

    /// Seal `preimage` (hex) for a row, refusing one that does not pay to its hash.
    fn seal(
        &self,
        row: PreimageRow,
        id: Uuid,
        payment_hash: &str,
        preimage: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let preimage = crate::preimages::from_hex(id, preimage)?;
        crate::preimages::checked(id, payment_hash, &preimage)?;
        self.preimages.seal(row, id, payment_hash, &preimage)
    }

    fn seal_refund(&self, refund: &Refund) -> anyhow::Result<Option<Vec<u8>>> {
        refund
            .preimage
            .as_deref()
            .map(|preimage| {
                self.seal(
                    PreimageRow::Refund,
                    refund.id,
                    &refund.payment_hash,
                    preimage,
                )
            })
            .transpose()
    }

    fn swap_row(&self, row: &sqlx::sqlite::SqliteRow) -> anyhow::Result<Swap> {
        swap(row, &self.preimages)
    }

    fn refund_row(&self, row: &sqlx::sqlite::SqliteRow) -> anyhow::Result<Refund> {
        refund(row, &self.preimages)
    }
}

#[derive(Clone)]
pub struct Store {
    db: Database,
    sql: SwapSql,
}

impl Store {
    /// Reserve before network access. Runs atomically inside one sole-writer
    /// `BEGIN IMMEDIATE` transaction so concurrent callers and sibling
    /// processes sharing this database serialize cleanly.
    /// Failed/cancelled requests retain their reservation; a restart cannot refill it.
    #[sole_writer::write(conn)]
    pub async fn reserve_indexer_request(
        &self,
        now_ms: i64,
        priority: ark_grpc::VtxoRequestPriority,
    ) -> anyhow::Result<Option<Duration>> {
        self.sql
            .reserve_indexer_request(conn, now_ms, priority)
            .await
    }

    /// Read-only check for whether `id`'s indexer backoff window has elapsed at `now`.
    pub async fn is_indexer_lookup_due(
        &self,
        purpose: &str,
        id: Uuid,
        now: i64,
    ) -> anyhow::Result<bool> {
        self.sql
            .is_indexer_lookup_due(self.db.readers(), purpose, id, now)
            .await
    }

    /// Claim a due lookup and persist its next earliest start before contacting Arkade.
    /// Runs inside one sole-writer `BEGIN IMMEDIATE` transaction so concurrent callers
    /// sharing this database serialize cleanly.
    pub async fn reserve_indexer_lookup(
        &self,
        purpose: &str,
        id: Uuid,
        now: i64,
    ) -> anyhow::Result<bool> {
        self.reserve_indexer_lookup_owned(purpose.to_owned(), id, now)
            .await
    }

    #[sole_writer::write(conn)]
    async fn reserve_indexer_lookup_owned(
        &self,
        purpose: String,
        id: Uuid,
        now: i64,
    ) -> anyhow::Result<bool> {
        self.sql
            .reserve_indexer_lookup(conn, &purpose, id, now)
            .await
    }

    pub async fn clear_indexer_lookup(&self, purpose: &str, id: Uuid) -> anyhow::Result<()> {
        self.clear_indexer_lookup_owned(purpose.to_owned(), id)
            .await
    }

    #[sole_writer::write(conn)]
    async fn clear_indexer_lookup_owned(&self, purpose: String, id: Uuid) -> anyhow::Result<()> {
        self.sql.clear_indexer_lookup(conn, &purpose, id).await
    }

    pub async fn open(path: &Path, preimages: PreimageKey) -> anyhow::Result<(Self, Writer)> {
        let options = OpenOptions::new(path, WRITE_QUEUE_CAPACITY)
            .reader_max_connections(READER_CONNECTIONS)
            .lock_wait(LOCK_WAIT)
            .queue_wait(QUEUE_WAIT);
        let (db, writer) = Database::open(
            options,
            async |conn| {
                // A database a newer release migrated still opens, so this release can be rolled back to.
                let mut migrator = sqlx::migrate!("./migrations");
                migrator.set_ignore_missing(true);
                migrator.run_direct(None, conn, false).await?;
                Ok(())
            },
            Arc::new(NoopObserver),
        )
        .await?;
        Ok((
            Self {
                db,
                sql: SwapSql { preimages },
            },
            writer,
        ))
    }

    /// Check that the database health connection responds, readiness is still open, and the sole
    /// writer is accepting writes.
    pub async fn ping(&self) -> anyhow::Result<()> {
        if self.db.mutations().is_closed() {
            anyhow::bail!("database writer is closed");
        }
        if !self.db.is_ready().await {
            anyhow::bail!("database is not ready");
        }
        Ok(())
    }

    /// Fail readiness probes immediately once shutdown begins.
    pub fn stop_readiness(&self) {
        self.db.stop_readiness();
    }

    /// Take or keep the worker lease for `ttl`. False while another instance holds it.
    pub async fn take_lease(&self, holder: &str, ttl: Duration) -> anyhow::Result<bool> {
        self.take_lease_owned(holder.to_owned(), ttl).await
    }

    #[sole_writer::write(conn, now)]
    async fn take_lease_owned(&self, holder: String, ttl: Duration) -> anyhow::Result<bool> {
        let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as i64;
        let expires_at_ms = now_ms.saturating_add(ttl.as_millis() as i64);
        self.sql
            .take_lease(conn, &holder, now_ms, expires_at_ms)
            .await
    }

    /// Commit the exact transaction under the current lease. A second caller,
    /// even one with a stale pre-send snapshot, cannot reserve another payment.
    pub async fn reserve_submission(
        &self,
        swap: &mut Swap,
        txid: bitcoin::Txid,
        holder: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            swap.pay_attempts < crate::swap::PAY_ATTEMPTS,
            "preparation attempts exhausted"
        );
        let txid = txid.to_string();
        let at = self
            .reserve_submission_owned(swap.id, swap.pay_attempts, txid.clone(), holder.to_owned())
            .await?;
        swap.ark_txid = Some(txid);
        swap.pay_attempted_at = Some(at);
        swap.pay_attempts += 1;
        swap.updated_at = at;
        swap.error = None;
        Ok(())
    }

    #[sole_writer::write(conn, now)]
    async fn reserve_submission_owned(
        &self,
        id: Uuid,
        attempts: u32,
        txid: String,
        holder: String,
    ) -> anyhow::Result<i64> {
        let at = now.unix_timestamp();
        let result = sqlx::query(
            "UPDATE swaps SET ark_txid = ?, pay_attempted_at = ?, updated_at = ?,
                    pay_attempts = pay_attempts + 1, error = NULL
             WHERE id = ? AND state = 'paying_escrow' AND escrow_vtxo IS NULL
               AND ark_txid IS NULL AND pay_attempted_at IS NULL AND pay_attempts = ?
               AND EXISTS (SELECT 1 FROM worker_lease WHERE holder = ? AND expires_at > ?)",
        )
        .bind(txid)
        .bind(at)
        .bind(at)
        .bind(id.to_string())
        .bind(attempts)
        .bind(holder)
        .bind((now.unix_timestamp_nanos() / 1_000_000) as i64)
        .execute(&mut *conn)
        .await?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "escrow submission refused: swap changed or worker lease lost"
        );
        Ok(at)
    }

    /// Independent of Arkade, its request budget and the progress of the payment worker.
    pub async fn unresolved_submissions(&self, cutoff: i64) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM swaps WHERE state = 'paying_escrow'
             AND (pay_attempted_at IS NOT NULL OR ark_txid IS NOT NULL)
             AND COALESCE(pay_attempted_at, updated_at) <= ?",
        )
        .bind(cutoff)
        .fetch_one(self.db.readers())
        .await?)
    }

    /// Pre-upgrade failed attempts or an unresolved reservation. The caller
    /// must still prove cancellation in LND and match the approved transaction.
    pub(crate) async fn recovery_candidates(
        &self,
        amount_sat: u64,
    ) -> anyhow::Result<Vec<RecoveryCandidate>> {
        Ok(sqlx::query_as(
            "SELECT id, escrow_address, payment_hash, ark_txid FROM swaps
             WHERE amount_sat = ? AND pay_attempts > 0 AND escrow_vtxo IS NULL
             AND ((state = 'failed' AND ark_txid IS NULL)
               OR (state = 'paying_escrow' AND pay_attempted_at IS NOT NULL))",
        )
        .bind(i64::try_from(amount_sat)?)
        .fetch_all(self.db.readers())
        .await?)
    }

    /// Whether `holder` holds the worker lease now.
    pub async fn holds_lease(&self, holder: &str) -> anyhow::Result<bool> {
        self.sql.holds_lease(self.db.readers(), holder).await
    }

    /// Hand the worker lease over at once, on shutdown.
    pub async fn release_lease(&self, holder: &str) -> anyhow::Result<()> {
        self.release_lease_owned(holder.to_owned()).await
    }

    #[sole_writer::write(conn)]
    async fn release_lease_owned(&self, holder: String) -> anyhow::Result<()> {
        self.sql.release_lease(conn, &holder).await
    }

    /// Renew the worker lease every `every` until `stop` changes, then release it.
    ///
    /// This runs apart from the work the lease guards, so a tick longer than `ttl` does not let the
    /// lease lapse mid-tick: the API would refuse boards, and another instance could take over
    /// while this one still works. `holding` says whether the lease was held at the last renewal;
    /// a renewal that fails clears it, so the work pauses before the lease can expire.
    pub async fn keep_lease(
        &self,
        holder: &str,
        ttl: Duration,
        every: Duration,
        holding: &AtomicBool,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = stop.changed() => break,
            }
            match self.take_lease(holder, ttl).await {
                Ok(true) => {
                    if !holding.swap(true, Ordering::SeqCst) {
                        log::info!("{holder} runs the swaps");
                    }
                }
                Ok(false) => {
                    if holding.swap(false, Ordering::SeqCst) {
                        log::warn!("another ark-swapd instance took over the swaps");
                    }
                }
                Err(error) => {
                    holding.store(false, Ordering::SeqCst);
                    log::warn!("cannot take the worker lease: {error:#}");
                }
            }
        }
        holding.store(false, Ordering::SeqCst);
        if let Err(error) = self.release_lease(holder).await {
            log::warn!("cannot release the worker lease: {error:#}");
        }
    }

    pub async fn insert(&self, swap: &Swap) -> anyhow::Result<()> {
        let sealed = self.sql.seal(
            PreimageRow::Swap,
            swap.id,
            &swap.payment_hash,
            &swap.preimage,
        )?;
        self.insert_owned(swap.clone(), sealed).await
    }

    #[sole_writer::write(conn)]
    async fn insert_owned(&self, swap: Swap, sealed: Vec<u8>) -> anyhow::Result<()> {
        self.sql.insert_swap(conn, &swap, &sealed).await
    }

    pub async fn update(&self, swap: &Swap) -> anyhow::Result<()> {
        self.update_owned(swap.clone()).await
    }

    #[sole_writer::write(conn)]
    async fn update_owned(&self, swap: Swap) -> anyhow::Result<()> {
        self.sql.update_swap(conn, &swap).await
    }

    pub async fn get(&self, id: Uuid) -> anyhow::Result<Option<Swap>> {
        self.sql.get(self.db.readers(), id).await
    }

    /// The newest swap for `escrow_address` that has not ended.
    pub async fn open_for_escrow(&self, escrow_address: &str) -> anyhow::Result<Option<Swap>> {
        self.sql
            .open_for_escrow(self.db.readers(), escrow_address)
            .await
    }

    /// The swap whose invoice pays to `payment_hash`, open or finished. There is at most one.
    pub async fn for_payment_hash(&self, payment_hash: &str) -> anyhow::Result<Option<Swap>> {
        self.sql
            .for_payment_hash(self.db.readers(), payment_hash)
            .await
    }

    /// Swaps that paid an escrow, or say they did, without recording the escrow output they
    /// paid, oldest first: money a debugger has to find by hand.
    pub async fn without_escrow_vtxo(&self) -> anyhow::Result<Vec<Swap>> {
        self.sql.without_escrow_vtxo(self.db.readers()).await
    }

    /// Whether any swap, open or finished, used `payment_hash`. LND never reuses one.
    pub async fn payment_hash_used(&self, payment_hash: &str) -> anyhow::Result<bool> {
        self.sql
            .payment_hash_used(self.db.readers(), payment_hash)
            .await
    }

    /// What the swaps not yet paid promise to pay into escrows, in sats: those awaiting a payment
    /// and those holding one while the escrow is paid.
    pub async fn unpaid_swap_sat(&self) -> anyhow::Result<u64> {
        self.sql.unpaid_swap_sat(self.db.readers()).await
    }

    /// Swaps that have not ended. Those holding a payer's HTLC while the escrow is paid or
    /// settled come first, then those awaiting payment, oldest first within each.
    pub async fn unfinished(&self) -> anyhow::Result<Vec<Swap>> {
        self.sql.unfinished(self.db.readers()).await
    }

    /// Settled swaps whose escrow VTXO is still to be looked up at `now` (UNIX seconds): they
    /// paid the escrow before the indexer listed it, and the coordinator counts the entry only
    /// once it knows the VTXO. Swaps the service gave up on are left to an operator.
    pub async fn vtxo_lookups_due(&self, now: i64) -> anyhow::Result<Vec<Swap>> {
        self.sql.vtxo_lookups_due(self.db.readers(), now).await
    }

    pub async fn insert_refund(&self, refund: &Refund) -> anyhow::Result<()> {
        let sealed = self.sql.seal_refund(refund)?;
        self.insert_refund_owned(refund.clone(), sealed).await
    }

    #[sole_writer::write(conn)]
    async fn insert_refund_owned(
        &self,
        refund: Refund,
        sealed: Option<Vec<u8>>,
    ) -> anyhow::Result<()> {
        self.sql
            .insert_refund(conn, &refund, sealed.as_deref())
            .await
    }

    pub async fn update_refund(&self, refund: &Refund) -> anyhow::Result<()> {
        let sealed = self.sql.seal_refund(refund)?;
        self.update_refund_owned(refund.clone(), sealed).await
    }

    #[sole_writer::write(conn)]
    async fn update_refund_owned(
        &self,
        refund: Refund,
        sealed: Option<Vec<u8>>,
    ) -> anyhow::Result<()> {
        self.sql
            .update_refund(conn, &refund, sealed.as_deref())
            .await
    }

    /// Atomically validate and store `preimage` for refund `id` inside the write transaction,
    /// without overwriting a concurrently claimed refund.
    #[sole_writer::write(conn)]
    pub async fn record_refund_preimage(
        &self,
        id: Uuid,
        preimage: [u8; 32],
        updated_at: i64,
    ) -> anyhow::Result<Refund> {
        self.sql
            .record_refund_preimage(conn, id, preimage, updated_at)
            .await
    }

    /// Atomically mark refund `id` as `reclaimable` inside the write transaction, guarded so a
    /// stale unpaid snapshot can never overwrite a concurrently recorded preimage.
    #[sole_writer::write(conn)]
    pub async fn mark_refund_reclaimable(
        &self,
        id: Uuid,
        had_preimage: bool,
        error: Option<String>,
        updated_at: i64,
    ) -> anyhow::Result<bool> {
        self.sql
            .mark_refund_reclaimable(conn, id, had_preimage, error.as_deref(), updated_at)
            .await
    }

    pub async fn refund(&self, id: Uuid) -> anyhow::Result<Option<Refund>> {
        self.sql.refund(self.db.readers(), id).await
    }

    /// The refund minted for `payment_hash`, if this service already minted one.
    ///
    /// A repeated request returns the same swap, so a coordinator that retries never mints a
    /// second swap for one invoice and strands the first.
    pub async fn refund_for_hash(&self, payment_hash: &str) -> anyhow::Result<Option<Refund>> {
        self.sql
            .refund_for_hash(self.db.readers(), payment_hash)
            .await
    }

    /// Refunds still to claim, oldest first: with those past their deadline that paid the
    /// player, whose swap the claim leaf can still take until the player takes it back.
    pub async fn unclaimed_refunds(&self) -> anyhow::Result<Vec<Refund>> {
        self.sql.unclaimed_refunds(self.db.readers()).await
    }

    /// Seal the preimages still stored in plaintext, `batch` rows at a time, and clear the
    /// plaintext; return how many rows were cleared. Releases before this one wrote both, so a
    /// rollback and a redeploy leave such rows. The plaintext of a row already sealed is cleared
    /// only once its sealed copy opens to a preimage that pays to the row's hash. A row that
    /// fails either check is left as it is, and refused when it is read. This can run any number
    /// of times.
    pub async fn seal_plaintext_preimages(&self, batch: u32) -> anyhow::Result<u64> {
        let mut cleared = 0;
        for (row_kind, select, update) in [
            (
                PreimageRow::Swap,
                "SELECT id, payment_hash, preimage, preimage_ciphertext FROM swaps
                 WHERE preimage <> '' AND id > ?
                 ORDER BY id LIMIT ?",
                "UPDATE swaps SET preimage_ciphertext = ?, preimage = '' WHERE id = ?",
            ),
            (
                PreimageRow::Refund,
                "SELECT id, payment_hash, preimage, preimage_ciphertext FROM refunds
                 WHERE preimage IS NOT NULL AND preimage <> '' AND id > ?
                 ORDER BY id LIMIT ?",
                "UPDATE refunds SET preimage_ciphertext = ?, preimage = NULL WHERE id = ?",
            ),
        ] {
            let mut after = String::new();
            loop {
                let rows = sqlx::query(select)
                    .bind(&after)
                    .bind(batch)
                    .fetch_all(self.db.readers())
                    .await?;
                let Some(last) = rows.last() else {
                    break;
                };
                after = last.try_get("id")?;
                let mut updates = Vec::with_capacity(rows.len());
                for row in &rows {
                    let id_str: &str = row.try_get("id")?;
                    let id = Uuid::parse_str(id_str)?;
                    let payment_hash: String = row.try_get("payment_hash")?;
                    let preimage: String = row.try_get("preimage")?;
                    let sealed: Option<Vec<u8>> = row.try_get("preimage_ciphertext")?;
                    let ciphertext = match sealed {
                        Some(sealed) => self
                            .sql
                            .preimages
                            .stored(row_kind, id, &payment_hash, Some(sealed.clone()), None)
                            .map(|_| sealed),
                        None => self.sql.seal(row_kind, id, &payment_hash, &preimage),
                    };
                    match ciphertext {
                        Ok(ciphertext) => updates.push((id.to_string(), ciphertext)),
                        Err(error) => {
                            log::error!("cannot seal the stored preimage of {id}: {error:#}");
                        }
                    }
                }
                if !updates.is_empty() {
                    cleared += self.apply_sealed_batch(update, updates).await?;
                }
                tokio::task::yield_now().await;
            }
        }
        Ok(cleared)
    }

    #[sole_writer::write(conn)]
    async fn apply_sealed_batch(
        &self,
        update_sql: &'static str,
        updates: Vec<(String, Vec<u8>)>,
    ) -> anyhow::Result<u64> {
        self.sql
            .apply_sealed_batch(conn, update_sql, &updates)
            .await
    }
}

/// Where a refund swap is.
///
/// `Minted` → `Paid` → `Claimed`. It ends `Reclaimable` if the service never claimed it before
/// the player's deadline, which needs an operator: by then the player may have taken it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefundState {
    /// Minted and waiting for the refund to pay it.
    Minted,
    /// The coordinator paid the player's invoice and gave up the preimage.
    Paid,
    /// Claimed into this service's wallet.
    Claimed,
    Reclaimable,
}

impl RefundState {
    fn as_str(self) -> &'static str {
        match self {
            RefundState::Minted => "minted",
            RefundState::Paid => "paid",
            RefundState::Claimed => "claimed",
            RefundState::Reclaimable => "reclaimable",
        }
    }
}

impl FromStr for RefundState {
    type Err = anyhow::Error;

    fn from_str(state: &str) -> anyhow::Result<Self> {
        Ok(match state {
            "minted" => RefundState::Minted,
            "paid" => RefundState::Paid,
            "claimed" => RefundState::Claimed,
            "reclaimable" => RefundState::Reclaimable,
            other => anyhow::bail!("unknown refund state {other}"),
        })
    }
}

/// One escrow's refund, on its way to the player's Lightning Address.
#[derive(Debug, Clone, Serialize)]
pub struct Refund {
    pub id: Uuid,
    pub payment_hash: String,
    pub amount_sat: u64,
    pub player_key: String,
    pub deadline: i64,
    pub swap_tap_tree: String,
    pub swap_address: String,
    pub state: RefundState,
    /// Never leaves the service: it is what claims the swap.
    #[serde(skip)]
    pub preimage: Option<String>,
    pub swap_vtxo: Option<String>,
    pub claim_txid: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

fn swap(row: &sqlx::sqlite::SqliteRow, preimages: &PreimageKey) -> anyhow::Result<Swap> {
    let id = Uuid::parse_str(row.try_get("id")?)?;
    let payment_hash: String = row.try_get("payment_hash")?;
    let preimage = preimages
        .stored(
            PreimageRow::Swap,
            id,
            &payment_hash,
            row.try_get("preimage_ciphertext")?,
            row.try_get("preimage")?,
        )?
        .with_context(|| format!("swap {id} has no preimage"))?;
    Ok(Swap {
        id,
        escrow_address: row.try_get("escrow_address")?,
        amount_sat: row.try_get::<i64, _>("amount_sat")? as u64,
        payment_hash,
        preimage,
        invoice: row.try_get("invoice")?,
        state: row.try_get::<&str, _>("state")?.parse()?,
        escrow_vtxo: row.try_get("escrow_vtxo")?,
        ark_txid: row.try_get("ark_txid")?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        expires_at: row.try_get("expires_at")?,
        vtxo_lookups: row.try_get::<i64, _>("vtxo_lookups")? as u32,
        vtxo_lookup_after: row.try_get("vtxo_lookup_after")?,
        vtxo_lookup_gave_up_at: row.try_get("vtxo_lookup_gave_up_at")?,
        pay_attempted_at: row.try_get("pay_attempted_at")?,
        pay_attempts: row.try_get::<i64, _>("pay_attempts")? as u32,
    })
}

fn refund(row: &sqlx::sqlite::SqliteRow, preimages: &PreimageKey) -> anyhow::Result<Refund> {
    let id = Uuid::parse_str(row.try_get("id")?)?;
    let payment_hash: String = row.try_get("payment_hash")?;
    let preimage = preimages.stored(
        PreimageRow::Refund,
        id,
        &payment_hash,
        row.try_get("preimage_ciphertext")?,
        row.try_get("preimage")?,
    )?;
    Ok(Refund {
        id,
        payment_hash,
        amount_sat: row.try_get::<i64, _>("amount_sat")? as u64,
        player_key: row.try_get("player_key")?,
        deadline: row.try_get("deadline")?,
        swap_tap_tree: row.try_get("swap_tap_tree")?,
        swap_address: row.try_get("swap_address")?,
        state: row.try_get::<&str, _>("state")?.parse()?,
        preimage,
        swap_vtxo: row.try_get("swap_vtxo")?,
        claim_txid: row.try_get("claim_txid")?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) struct TestStore {
    store: Store,
    shutdown: tokio_util::sync::CancellationToken,
    writer: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

#[cfg(test)]
impl TestStore {
    pub(crate) async fn open(path: &Path, preimages: PreimageKey) -> anyhow::Result<Self> {
        let (store, writer) = Store::open(path, preimages).await?;
        let shutdown = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(writer.run(shutdown.clone()));
        Ok(Self {
            store,
            shutdown,
            writer: Some(handle),
        })
    }
}

#[cfg(test)]
impl std::ops::Deref for TestStore {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

#[cfg(test)]
impl Drop for TestStore {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.writer.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::time::Duration;

    fn test_key() -> PreimageKey {
        PreimageKey::from_wallet_secret(&[1u8; 32])
    }

    async fn open(path: &Path) -> TestStore {
        TestStore::open(path, test_key()).await.unwrap()
    }

    #[tokio::test]
    async fn indexer_backoff_survives_restart_and_gates_every_worker_tick() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("swaps.sqlite");
        let store = open(&path).await;
        let id = Uuid::now_v7();
        let mut now = 1_800_000_000;
        for attempt in 1..=6 {
            assert!(store
                .reserve_indexer_lookup("payment", id, now)
                .await
                .unwrap());
            let row = sqlx::query("SELECT attempts, retry_after FROM indexer_backoff WHERE purpose = 'payment' AND id = ?")
                .bind(id.to_string()).fetch_one(store.db.readers()).await.unwrap();
            assert_eq!(row.get::<i64, _>("attempts"), attempt);
            let next = row.get::<i64, _>("retry_after");
            let ceiling = (20_i64 << (attempt - 1).min(4)).min(300);
            assert!((ceiling / 2..=ceiling).contains(&(next - now)));
            // Reopen the same DB, as another slot or restarted process would.
            let reopened = open(&path).await;
            for tick in now..next {
                assert!(
                    !reopened
                        .reserve_indexer_lookup("payment", id, tick)
                        .await
                        .unwrap(),
                    "an empty result or failure cannot allow the next worker tick to poll"
                );
            }
            now = next;
        }
        assert!(
            store
                .reserve_indexer_lookup("refund", id, now)
                .await
                .unwrap(),
            "separate operations have separate backoffs"
        );
        store.clear_indexer_lookup("payment", id).await.unwrap();
        assert!(store
            .reserve_indexer_lookup("payment", id, now)
            .await
            .unwrap());
        assert!(!store
            .reserve_indexer_lookup("refund", id, now)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn concurrent_indexer_lookups_reserve_only_one_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("swaps.sqlite");
        let first = open(&path).await;
        let second = open(&path).await;
        let id = Uuid::now_v7();
        let now = 1_800_000_000;
        let (a, b) = tokio::join!(
            first.reserve_indexer_lookup("refund", id, now),
            second.reserve_indexer_lookup("refund", id, now)
        );
        assert_ne!(a.unwrap(), b.unwrap());
        let next: i64 = sqlx::query_scalar(
            "SELECT retry_after FROM indexer_backoff WHERE purpose = 'refund' AND id = ?",
        )
        .bind(id.to_string())
        .fetch_one(first.db.readers())
        .await
        .unwrap();
        let (a, b) = tokio::join!(
            first.reserve_indexer_lookup("refund", id, next),
            second.reserve_indexer_lookup("refund", id, next)
        );
        assert_ne!(a.unwrap(), b.unwrap());
    }

    /// The preimage `byte` repeated, and its payment hash, both hex.
    fn preimage_and_hash(byte: u8) -> (String, String) {
        let preimage = [byte; 32];
        (hex::encode(preimage), hex::encode(Sha256::digest(preimage)))
    }

    fn refund_for(payment_hash: &str) -> Refund {
        Refund {
            id: Uuid::now_v7(),
            payment_hash: payment_hash.into(),
            amount_sat: 20_000,
            player_key: "14".repeat(32),
            deadline: 1_790_003_600,
            swap_tap_tree: "aa".into(),
            swap_address: "tark1refund".into(),
            state: RefundState::Minted,
            preimage: None,
            swap_vtxo: None,
            claim_txid: None,
            error: None,
            created_at: 1_790_000_000,
            updated_at: 1_790_000_000,
        }
    }

    #[tokio::test]
    async fn a_refund_is_claimed_once_and_kept_per_invoice() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let (preimage, payment_hash) = preimage_and_hash(0xef);
        let mut refund = refund_for(&payment_hash);
        store.insert_refund(&refund).await.unwrap();

        // One swap per invoice: a retried request finds the one already minted.
        assert_eq!(
            store
                .refund_for_hash(&refund.payment_hash)
                .await
                .unwrap()
                .map(|found| found.id),
            Some(refund.id)
        );
        assert!(store
            .insert_refund(&refund_for(&refund.payment_hash))
            .await
            .is_err());
        assert!(store
            .refund_for_hash(&"cd".repeat(32))
            .await
            .unwrap()
            .is_none());

        // It waits to be claimed while it is minted or paid, and not afterwards.
        let unclaimed = |store: Store| async move {
            store
                .unclaimed_refunds()
                .await
                .unwrap()
                .into_iter()
                .map(|refund| refund.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(unclaimed(store.clone()).await, vec![refund.id]);
        refund.preimage = Some(preimage);
        refund.state = RefundState::Paid;
        store.update_refund(&refund).await.unwrap();
        assert_eq!(unclaimed(store.clone()).await, vec![refund.id]);

        refund.state = RefundState::Claimed;
        refund.claim_txid = Some("00".repeat(32));
        store.update_refund(&refund).await.unwrap();
        assert!(unclaimed(store.clone()).await.is_empty());

        // The preimage is kept for the operator, but never served.
        let stored = store.refund(refund.id).await.unwrap().unwrap();
        assert_eq!(stored.preimage, refund.preimage);
        assert_eq!(stored.state, RefundState::Claimed);
        let served = serde_json::to_value(&stored).unwrap();
        assert!(served.get("preimage").is_none(), "{served}");
    }

    /// A swap whose preimage is `byte` repeated.
    fn swap_for(byte: u8, created_at: i64) -> Swap {
        let (preimage, payment_hash) = preimage_and_hash(byte);
        Swap {
            id: Uuid::now_v7(),
            escrow_address: "tark1escrow".into(),
            amount_sat: 6_300,
            payment_hash,
            preimage,
            invoice: "lntb1".into(),
            state: SwapState::AwaitingPayment,
            escrow_vtxo: None,
            ark_txid: None,
            error: None,
            created_at,
            updated_at: created_at,
            expires_at: created_at + 600,
            vtxo_lookups: 0,
            vtxo_lookup_after: None,
            vtxo_lookup_gave_up_at: None,
            pay_attempted_at: None,
            pay_attempts: 0,
        }
    }

    #[tokio::test]
    async fn only_failed_unrecorded_payment_attempts_are_recovery_candidates() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let mut failed = swap_for(1, 1_790_000_000);
        failed.state = SwapState::Failed;
        failed.pay_attempts = 1;
        let mut paid = swap_for(2, failed.created_at);
        paid.state = SwapState::Failed;
        paid.pay_attempts = 1;
        paid.ark_txid = Some("ab".repeat(32));
        let mut active = swap_for(3, failed.created_at);
        active.pay_attempts = 1;
        let mut no_send = swap_for(4, failed.created_at);
        no_send.state = SwapState::Failed;
        for swap in [&failed, &paid, &active, &no_send] {
            store.insert(swap).await.unwrap();
        }
        assert!(store.recovery_candidates(1).await.unwrap().is_empty());
        let candidates = store.recovery_candidates(failed.amount_sat).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, failed.id.to_string());
        assert_eq!(candidates[0].escrow_address, failed.escrow_address);
        assert_eq!(candidates[0].payment_hash, failed.payment_hash);
        assert!(candidates[0].ark_txid.is_none());
    }

    #[tokio::test]
    async fn swaps_holding_a_payment_come_before_those_awaiting_one() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let awaiting = swap_for(0xa1, 1_790_000_000);
        let mut paying = swap_for(0xa2, 1_790_000_100);
        paying.state = SwapState::PayingEscrow;
        let mut paid = swap_for(0xa3, 1_790_000_200);
        paid.state = SwapState::EscrowPaid;
        let mut settled = swap_for(0xa4, 1_789_999_000);
        settled.state = SwapState::Settled;
        settled.ark_txid = Some("ef".repeat(32));
        for swap in [&awaiting, &paying, &paid, &settled] {
            store.insert(swap).await.unwrap();
        }
        let order: Vec<Uuid> = store
            .unfinished()
            .await
            .unwrap()
            .into_iter()
            .map(|swap| swap.id)
            .collect();
        assert_eq!(
            order,
            vec![paid.id, paying.id, awaiting.id],
            "a settled swap is not live, even without its VTXO"
        );
    }

    #[tokio::test]
    async fn unpaid_swaps_promise_their_amounts_until_they_pay() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        assert_eq!(store.unpaid_swap_sat().await.unwrap(), 0);
        let awaiting = swap_for(0xb1, 1_790_000_000);
        let mut paying = swap_for(0xb2, 1_790_000_100);
        paying.state = SwapState::PayingEscrow;
        paying.amount_sat = 7_000;
        let mut paid = swap_for(0xb3, 1_790_000_200);
        paid.state = SwapState::EscrowPaid;
        let mut expired = swap_for(0xb4, 1_789_999_000);
        expired.state = SwapState::Expired;
        for swap in [&awaiting, &paying, &paid, &expired] {
            store.insert(swap).await.unwrap();
        }
        assert_eq!(store.unpaid_swap_sat().await.unwrap(), 6_300 + 7_000);
    }

    #[tokio::test]
    async fn only_one_current_lease_holder_can_reserve_a_payment() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir.path().join("swaps.sqlite")).await;
        let mut swap = swap_for(7, 1_790_000_000);
        swap.state = SwapState::PayingEscrow;
        store.insert(&swap).await.unwrap();
        assert!(store
            .take_lease("blue", Duration::from_secs(60))
            .await
            .unwrap());
        let txid = "ab".repeat(32).parse().unwrap();
        let other = "cd".repeat(32).parse().unwrap();
        assert!(store
            .reserve_submission(&mut swap, txid, "green")
            .await
            .is_err());
        let mut first = swap.clone();
        let mut second = swap.clone();
        let (a, b) = tokio::join!(
            store.reserve_submission(&mut first, txid, "blue"),
            store.reserve_submission(&mut second, other, "blue")
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let winner = if a.is_ok() { first } else { second };
        let at = winner.pay_attempted_at.unwrap();
        assert_eq!(store.unresolved_submissions(at - 1).await.unwrap(), 0);
        assert_eq!(store.unresolved_submissions(at).await.unwrap(), 1);
        assert_eq!(
            store.recovery_candidates(swap.amount_sat).await.unwrap()[0].ark_txid,
            winner.ark_txid
        );
        store.release_lease("blue").await.unwrap();
        assert!(store
            .take_lease("green", Duration::from_secs(60))
            .await
            .unwrap());
        assert!(store
            .reserve_submission(&mut swap, other, "green")
            .await
            .is_err());
        swap.state = SwapState::Failed;
        assert!(store.update(&swap).await.is_err());
        let mut saved = store.get(swap.id).await.unwrap().unwrap();
        assert_eq!(saved.ark_txid, winner.ark_txid);
        assert_eq!(saved.pay_attempts, 1);
        saved.state = SwapState::EscrowPaid;
        store.update(&saved).await.unwrap();
        assert!(store.update(&winner).await.is_err());
        assert_eq!(store.unresolved_submissions(i64::MAX).await.unwrap(), 0);
        assert!(store
            .recovery_candidates(swap.amount_sat)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn legacy_timestamp_alone_blocks_submission_and_remains_visible() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let mut swap = swap_for(0xef, 1_790_000_000);
        swap.state = SwapState::PayingEscrow;
        store.insert(&swap).await.unwrap();
        swap.pay_attempted_at = Some(1_790_000_005);
        swap.pay_attempts = 1;
        store.update(&swap).await.unwrap();
        let stored = store.get(swap.id).await.unwrap().unwrap();
        assert_eq!(
            store.unresolved_submissions(1_790_000_065).await.unwrap(),
            1
        );
        assert!(store
            .take_lease("blue", Duration::from_secs(60))
            .await
            .unwrap());
        assert!(store
            .reserve_submission(&mut swap, "aa".repeat(32).parse().unwrap(), "blue")
            .await
            .is_err());
        assert_eq!(
            (stored.pay_attempted_at, stored.pay_attempts),
            (Some(1_790_000_005), 1),
            "a restart sees the payment that may have been sent"
        );
    }

    #[tokio::test]
    async fn a_settled_swap_is_looked_up_on_its_backoff_until_found_or_given_up() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let now = 1_790_000_000;
        let due = |store: Store, at: i64| async move {
            store
                .vtxo_lookups_due(at)
                .await
                .unwrap()
                .into_iter()
                .map(|swap| swap.id)
                .collect::<Vec<_>>()
        };
        let mut swap = swap_for(0xab, now - 60);
        store.insert(&swap).await.unwrap();
        assert!(due(store.clone(), now).await.is_empty(), "not settled yet");

        // Paid and settled before the indexer listed the VTXO: looked up at once.
        swap.state = SwapState::Settled;
        swap.ark_txid = Some("ef".repeat(32));
        store.update(&swap).await.unwrap();
        assert_eq!(due(store.clone(), now).await, vec![swap.id]);

        // A lookup that missed waits out its backoff.
        swap.vtxo_lookups = 1;
        swap.vtxo_lookup_after = Some(now + 10);
        store.update(&swap).await.unwrap();
        assert!(due(store.clone(), now).await.is_empty());
        assert_eq!(due(store.clone(), now + 10).await, vec![swap.id]);

        let stored = store.get(swap.id).await.unwrap().unwrap();
        assert_eq!(
            (stored.vtxo_lookups, stored.vtxo_lookup_after),
            (1, Some(now + 10))
        );

        // Found: nothing left to look up.
        swap.escrow_vtxo = Some(format!("{}:0", "ef".repeat(32)));
        store.update(&swap).await.unwrap();
        assert!(due(store.clone(), now + 10).await.is_empty());

        // Given up: left to an operator, never looked up again.
        let mut abandoned = swap_for(0xcd, now);
        abandoned.state = SwapState::Settled;
        abandoned.ark_txid = Some("12".repeat(32));
        abandoned.vtxo_lookup_gave_up_at = Some(now);
        store.insert(&abandoned).await.unwrap();
        assert!(due(store.clone(), now + 1_000_000).await.is_empty());

        // A swap that ended without paying an escrow has nothing to look up.
        let mut expired = swap_for(0x34, now);
        expired.state = SwapState::Expired;
        store.insert(&expired).await.unwrap();
        assert!(due(store.clone(), now + 1_000_000).await.is_empty());
    }

    /// Whoever paid an invoice can find the swap it funded, and the escrow it paid, from the
    /// payment hash alone.
    #[tokio::test]
    async fn a_swap_is_found_by_its_invoice_payment_hash() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let mut swap = swap_for(0xab, 1_790_000_000);
        swap.amount_sat = 1_100;
        swap.state = SwapState::Settled;
        swap.escrow_vtxo = Some(format!("{}:0", "ef".repeat(32)));
        swap.ark_txid = Some("ef".repeat(32));
        store.insert(&swap).await.unwrap();

        let found = store
            .for_payment_hash(&swap.payment_hash)
            .await
            .unwrap()
            .expect("the swap is found by its hash");
        assert_eq!(found.id, swap.id);
        assert_eq!(found.escrow_vtxo, swap.escrow_vtxo);
        assert!(store
            .for_payment_hash(&"00".repeat(32))
            .await
            .unwrap()
            .is_none());
        let served = serde_json::to_value(&found).unwrap();
        assert!(served.get("preimage").is_none(), "{served}");

        // A swap that paid its escrow without recording the output is listed; one that
        // recorded it, or never paid, is not.
        assert!(store.without_escrow_vtxo().await.unwrap().is_empty());
        let (preimage, payment_hash) = preimage_and_hash(0x12);
        let unrecorded = Swap {
            id: Uuid::now_v7(),
            payment_hash,
            preimage,
            escrow_vtxo: None,
            ..swap.clone()
        };
        store.insert(&unrecorded).await.unwrap();
        let (preimage, payment_hash) = preimage_and_hash(0x34);
        let waiting = Swap {
            id: Uuid::now_v7(),
            payment_hash,
            preimage,
            escrow_vtxo: None,
            state: SwapState::AwaitingPayment,
            ..swap.clone()
        };
        store.insert(&waiting).await.unwrap();
        let listed = store.without_escrow_vtxo().await.unwrap();
        assert_eq!(
            listed.iter().map(|swap| swap.id).collect::<Vec<_>>(),
            [unrecorded.id]
        );
    }

    async fn stored_preimages(
        store: &Store,
        table: &str,
        id: Uuid,
    ) -> (Option<String>, Option<Vec<u8>>) {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT preimage, preimage_ciphertext FROM {table} WHERE id = ?"
        )))
        .bind(id.to_string())
        .fetch_one(store.db.readers())
        .await
        .unwrap();
        (
            row.try_get("preimage").unwrap(),
            row.try_get("preimage_ciphertext").unwrap(),
        )
    }

    async fn exec_test_sql(store: &Store, sql: &'static str, binds: Vec<String>) {
        store
            .db
            .write::<(), sole_writer::WriteError, _>(move |conn, _| {
                Box::pin(async move {
                    let mut q = sqlx::query(sql);
                    for bind in binds {
                        q = q.bind(bind);
                    }
                    q.execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn preimages_are_stored_only_sealed() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let swap = swap_for(0x51, 1_790_000_000);
        store.insert(&swap).await.unwrap();
        let (plaintext, sealed) = stored_preimages(&store, "swaps", swap.id).await;
        assert_eq!(plaintext.as_deref(), Some(""));
        let sealed = sealed.expect("sealed on insert");
        assert!(!hex::encode(sealed).contains(&swap.preimage));
        assert_eq!(
            store.get(swap.id).await.unwrap().unwrap().preimage,
            swap.preimage
        );

        let (preimage, payment_hash) = preimage_and_hash(0x52);
        let mut refund = refund_for(&payment_hash);
        store.insert_refund(&refund).await.unwrap();
        assert_eq!(
            stored_preimages(&store, "refunds", refund.id).await,
            (None, None)
        );
        refund.preimage = Some(preimage.clone());
        store.update_refund(&refund).await.unwrap();
        let (plaintext, sealed) = stored_preimages(&store, "refunds", refund.id).await;
        assert_eq!(plaintext, None);
        assert!(sealed.is_some());
        assert_eq!(
            store.refund(refund.id).await.unwrap().unwrap().preimage,
            Some(preimage)
        );

        // A preimage that does not pay to the row's hash is never written.
        let mut wrong = swap_for(0x53, 1_790_000_000);
        wrong.preimage = "54".repeat(32);
        assert!(store.insert(&wrong).await.is_err());
        refund.preimage = Some("54".repeat(32));
        assert!(store.update_refund(&refund).await.is_err());
    }

    #[tokio::test]
    async fn plaintext_preimages_are_read_until_sealed_then_cleared_once() {
        let directory = tempfile::tempdir().unwrap();
        let store = open(&directory.path().join("swaps.sqlite")).await;
        let mut swaps = Vec::new();
        for byte in 0x60..0x65 {
            let swap = swap_for(byte, 1_790_000_000);
            store.insert(&swap).await.unwrap();
            swaps.push(swap);
        }
        let (preimage, payment_hash) = preimage_and_hash(0x66);
        let mut refund = refund_for(&payment_hash);
        refund.preimage = Some(preimage.clone());
        refund.state = RefundState::Paid;
        store.insert_refund(&refund).await.unwrap();
        let unpaid = refund_for(&preimage_and_hash(0x67).1);
        store.insert_refund(&unpaid).await.unwrap();

        // As earlier releases left them: plaintext only, or plaintext and a sealed copy.
        for (index, swap) in swaps.iter().enumerate() {
            let sql = if index < 3 {
                "UPDATE swaps SET preimage = ?, preimage_ciphertext = NULL WHERE id = ?"
            } else {
                "UPDATE swaps SET preimage = ? WHERE id = ?"
            };
            exec_test_sql(
                &store,
                sql,
                vec![swap.preimage.clone(), swap.id.to_string()],
            )
            .await;
        }
        exec_test_sql(
            &store,
            "UPDATE refunds SET preimage = ?, preimage_ciphertext = NULL WHERE id = ?",
            vec![preimage.clone(), refund.id.to_string()],
        )
        .await;
        for swap in &swaps {
            assert_eq!(
                store.get(swap.id).await.unwrap().unwrap().preimage,
                swap.preimage
            );
        }
        assert_eq!(
            store.refund(refund.id).await.unwrap().unwrap().preimage,
            Some(preimage.clone())
        );

        // Sealed and cleared in batches smaller than the table, then nothing left to do.
        assert_eq!(store.seal_plaintext_preimages(2).await.unwrap(), 6);
        assert_eq!(store.seal_plaintext_preimages(2).await.unwrap(), 0);
        for swap in &swaps {
            let (plaintext, sealed) = stored_preimages(&store, "swaps", swap.id).await;
            assert_eq!(plaintext.as_deref(), Some(""));
            assert!(sealed.is_some());
            assert_eq!(
                store.get(swap.id).await.unwrap().unwrap().preimage,
                swap.preimage
            );
        }
        let (plaintext, sealed) = stored_preimages(&store, "refunds", refund.id).await;
        assert_eq!(plaintext, None);
        assert!(sealed.is_some());
        assert_eq!(
            stored_preimages(&store, "refunds", unpaid.id).await,
            (None, None)
        );
        assert_eq!(
            store.refund(refund.id).await.unwrap().unwrap().preimage,
            Some(preimage)
        );
    }

    #[tokio::test]
    async fn a_preimage_that_does_not_match_its_row_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swaps.sqlite");
        let store = open(&path).await;
        let first = swap_for(0x71, 1_790_000_000);
        let second = swap_for(0x72, 1_790_000_000);
        store.insert(&first).await.unwrap();
        store.insert(&second).await.unwrap();

        // Another wallet's key opens none of them.
        let other = TestStore::open(&path, PreimageKey::from_wallet_secret(&[2u8; 32]))
            .await
            .unwrap();
        assert!(other.get(first.id).await.is_err());

        // A sealed preimage moved to another row does not open there.
        exec_test_sql(
            &store,
            "UPDATE swaps SET preimage_ciphertext =
                (SELECT preimage_ciphertext FROM swaps WHERE id = ?1) WHERE id = ?2",
            vec![first.id.to_string(), second.id.to_string()],
        )
        .await;
        assert!(store.get(second.id).await.is_err());
        assert!(store.get(first.id).await.is_ok());

        // A plaintext preimage that does not pay to the hash is refused, and left unsealed.
        exec_test_sql(
            &store,
            "UPDATE swaps SET preimage = ?, preimage_ciphertext = NULL WHERE id = ?",
            vec!["73".repeat(32), first.id.to_string()],
        )
        .await;
        assert!(store.get(first.id).await.is_err());

        // The plaintext of a row whose sealed copy does not open is kept.
        exec_test_sql(
            &store,
            "UPDATE swaps SET preimage = ? WHERE id = ?",
            vec![second.preimage.clone(), second.id.to_string()],
        )
        .await;
        assert!(store.get(second.id).await.is_err());

        // Neither is sealed or cleared.
        assert_eq!(store.seal_plaintext_preimages(10).await.unwrap(), 0);
        assert_eq!(
            stored_preimages(&store, "swaps", first.id).await,
            (Some("73".repeat(32)), None)
        );
        assert_eq!(
            stored_preimages(&store, "swaps", second.id).await.0,
            Some(second.preimage.clone())
        );
    }

    #[tokio::test]
    async fn a_database_a_later_release_migrated_still_opens() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swaps.sqlite");
        let store = open(&path).await;
        exec_test_sql(
            &store,
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (99999, 'a later release', 1, x'00', 0)",
            vec![],
        )
        .await;
        open(&path).await;
    }

    #[tokio::test]
    async fn one_instance_runs_the_swaps_until_it_hands_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swaps.sqlite");
        let blue = open(&path).await;
        let green = open(&path).await;
        let ttl = Duration::from_secs(15);

        assert!(blue.take_lease("blue", ttl).await.unwrap());
        assert!(!green.take_lease("green", ttl).await.unwrap());
        assert!(
            blue.take_lease("blue", ttl).await.unwrap(),
            "the holder renews"
        );
        assert!(blue.holds_lease("blue").await.unwrap());
        assert!(!green.holds_lease("green").await.unwrap());

        blue.release_lease("blue").await.unwrap();
        assert!(green.take_lease("green", ttl).await.unwrap());
        assert!(!blue.take_lease("blue", ttl).await.unwrap());

        // A holder that stops renewing loses the lease when it expires.
        green.release_lease("green").await.unwrap();
        assert!(blue
            .take_lease("blue", Duration::from_millis(50))
            .await
            .unwrap());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(green.take_lease("green", ttl).await.unwrap());
    }

    #[tokio::test]
    async fn the_lease_is_kept_through_work_that_outlasts_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swaps.sqlite");
        let blue = open(&path).await;
        let green = open(&path).await;
        let ttl = Duration::from_secs(1);
        let holding = std::sync::Arc::new(AtomicBool::new(false));
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let keeper = {
            let blue = blue.clone();
            let holding = holding.clone();
            tokio::spawn(async move {
                blue.keep_lease("blue", ttl, Duration::from_millis(50), &holding, stopped)
                    .await
            })
        };

        // Work three times as long as the lease lives, as a slow tick is.
        tokio::time::sleep(ttl * 3).await;
        assert!(holding.load(Ordering::SeqCst));
        assert!(blue.holds_lease("blue").await.unwrap());
        assert!(!green.take_lease("green", ttl).await.unwrap());

        // Stopping hands the lease over at once.
        stop.send(true).unwrap();
        keeper.await.unwrap();
        assert!(!holding.load(Ordering::SeqCst));
        assert!(green.take_lease("green", ttl).await.unwrap());
    }

    #[tokio::test]
    async fn ping_fails_after_stop_readiness_or_writer_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("swaps.sqlite");
        let (store, writer) = Store::open(&path, PreimageKey::from_wallet_secret(&[7u8; 32]))
            .await
            .unwrap();
        store.ping().await.unwrap();

        let shutdown = tokio_util::sync::CancellationToken::new();
        shutdown.cancel();
        writer.run(shutdown).await.unwrap();
        assert!(store.ping().await.is_err());

        let path2 = directory.path().join("swaps-readiness.sqlite");
        let (store2, writer2) = Store::open(&path2, PreimageKey::from_wallet_secret(&[8u8; 32]))
            .await
            .unwrap();
        store2.ping().await.unwrap();
        store2.stop_readiness();
        assert!(store2.ping().await.is_err());

        let shutdown2 = tokio_util::sync::CancellationToken::new();
        shutdown2.cancel();
        writer2.run(shutdown2).await.unwrap();
    }
}
