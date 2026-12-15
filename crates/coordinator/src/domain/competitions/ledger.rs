//! A player's money, entry by entry: what each entry cost, and what came back to them, as a
//! payout, a refund, or nothing yet. The entries page shows it, with its totals.
//!
//! Read in one query from the tables that already record it: the ticket (its price and when it
//! was paid, and whether its hold invoice settled or was cancelled), its Arkade escrow and that
//! escrow's refund, the entry's latest payout, and the outpoint that funded the contract.

use sqlx::{sqlite::SqliteRow, Row};
use time::OffsetDateTime;

use super::{
    ark_refund::refund_opens_at, CompetitionStore, Coordinator, CoordinatorFee,
    UnknownArkRefundState,
};
use crate::domain::Error;

pub use coordinator_core::competition::{
    ContractFunding, EntryPayment, EscrowRefund, LedgerEntry, LedgerEscrow, LedgerPayout,
    LedgerTotals, PayoutState, Refund, RefundKind, RefundState, Returned,
};

impl CompetitionStore {
    /// Every entry of the player with `pubkey` (hex) with its money, newest competition first,
    /// in one query.
    pub async fn player_ledger(&self, pubkey: &str) -> Result<Vec<LedgerEntry>, sqlx::Error> {
        let rows = sqlx::query(
            "WITH latest_payouts AS (
                SELECT entry_id, id, payout_amount_sats, initiated_at, succeed_at, failed_at,
                       ROW_NUMBER() OVER (
                           PARTITION BY entry_id
                           ORDER BY failed_at IS NOT NULL, unixepoch(initiated_at) DESC
                       ) AS rn
                FROM payouts
                WHERE entry_id IN (SELECT id FROM entries WHERE pubkey = ?1)
            )
            SELECT e.id AS entry_id, e.event_id AS competition_id,
                   json_extract(c.event_submission, '$.start_observation_date') AS start_time,
                   json_extract(c.event_submission, '$.entry_fee') AS entry_fee,
                   CAST(json_extract(c.event_submission, '$.coordinator_fee_basis_points') AS INTEGER)
                       AS fee_basis_points,
                   CAST(json_extract(c.event_submission, '$.coordinator_fee_percentage') AS REAL)
                       AS fee_percentage,
                   t.hash AS payment_hash, t.network_fee_sats AS network_fee_sats,
                   t.paid_at IS NOT NULL AS paid, unixepoch(t.paid_at) AS paid_at,
                   t.settled_at IS NOT NULL AS settled,
                   unixepoch(t.invoice_cancelled_at) AS released_at,
                   a.vtxo_sats AS escrow_sats, a.escrow_tap_tree AS escrow_tap_tree,
                   a.vtxo_outpoint AS escrow_vtxo,
                   f.commitment_tx IS NOT NULL AS spent_into_pool,
                   w.ticket_id IS NOT NULL AS written_off,
                   r.refund_id AS refund_id, r.payment_hash AS refund_payment_hash,
                   r.fee_sats AS refund_fee_sats, r.state AS refund_state,
                   r.updated_at AS refund_updated_at, r.ark_txid AS refund_ark_txid,
                   p.id AS payout_id, p.payout_amount_sats AS payout_sats,
                   unixepoch(p.initiated_at) AS payout_initiated_at,
                   p.succeed_at IS NOT NULL AS payout_settled,
                   unixepoch(p.succeed_at) AS payout_settled_at,
                   p.failed_at IS NOT NULL AS payout_failed,
                   CASE WHEN c.funding_broadcasted_at IS NOT NULL
                       THEN json_extract(c.funding_outpoint, '$') END AS funding_outpoint
            FROM entries e
            JOIN competitions c ON c.id = e.event_id
            JOIN tickets t ON t.id = e.ticket_id
            LEFT JOIN ticket_ark_escrows a
                ON a.ticket_id = t.id AND a.ticket_hash = t.hash AND a.funded_at IS NOT NULL
            LEFT JOIN ticket_ark_refunds r ON r.ticket_id = t.id
            LEFT JOIN ark_funded_competitions f ON f.event_id = t.event_id
            LEFT JOIN ticket_ark_refund_write_offs w
                ON w.ticket_id = t.id AND w.ticket_hash = t.hash
            LEFT JOIN latest_payouts p ON p.entry_id = e.id AND p.rn = 1
            WHERE e.pubkey = ?1
            ORDER BY json_extract(c.event_submission, '$.start_observation_date') DESC, e.id DESC",
        )
        .bind(pubkey)
        .fetch_all(self.db_connection.read())
        .await?;
        rows.iter().map(ledger_entry).collect()
    }
}

impl Coordinator {
    /// The player's entries with their money; see [`CompetitionStore::player_ledger`].
    pub async fn player_ledger(&self, pubkey: &str) -> Result<Vec<LedgerEntry>, Error> {
        Ok(self.competition_store.player_ledger(pubkey).await?)
    }
}

fn unix(row: &SqliteRow, column: &str) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    Ok(row
        .try_get::<Option<i64>, _>(column)?
        .and_then(|at| OffsetDateTime::from_unix_timestamp(at).ok()))
}

fn sats(row: &SqliteRow, column: &str) -> Result<Option<u64>, sqlx::Error> {
    Ok(row
        .try_get::<Option<i64>, _>(column)?
        .map(|value| value.max(0) as u64))
}

/// The coordinator fee as the event stores it: in basis points, or as a percentage in older
/// events.
fn coordinator_fee(row: &SqliteRow) -> Result<CoordinatorFee, sqlx::Error> {
    let basis_points: Option<i64> = row.try_get("fee_basis_points")?;
    let percentage: Option<f64> = row.try_get("fee_percentage")?;
    let fields = serde_json::json!({
        "coordinator_fee_basis_points": basis_points,
        "coordinator_fee_percentage": percentage,
    });
    serde_json::from_value(fields).map_err(|e| sqlx::Error::ColumnDecode {
        index: "coordinator_fee".into(),
        source: Box::new(e),
    })
}

fn ledger_entry(row: &SqliteRow) -> Result<LedgerEntry, sqlx::Error> {
    let payment = if row.try_get::<bool, _>("paid")? {
        let entry_fee_sats = sats(row, "entry_fee")?.unwrap_or_default();
        let service_fee_sats = coordinator_fee(row)?.fee_for(entry_fee_sats);
        let network_fee_sats = sats(row, "network_fee_sats")?.unwrap_or_default();
        Some(EntryPayment {
            entry_fee_sats,
            service_fee_sats,
            network_fee_sats,
            total_sats: entry_fee_sats + service_fee_sats + network_fee_sats,
            paid_at: unix(row, "paid_at")?,
        })
    } else {
        None
    };
    let refund = match row.try_get::<Option<String>, _>("refund_id")? {
        Some(id) => Some(EscrowRefund {
            id,
            payment_hash: row.try_get("refund_payment_hash")?,
            fee_sats: sats(row, "refund_fee_sats")?.unwrap_or_default(),
            state: row
                .try_get::<String, _>("refund_state")?
                .parse()
                .map_err(|e: UnknownArkRefundState| sqlx::Error::Decode(Box::new(e)))?,
            updated_at: unix(row, "refund_updated_at")?,
            ark_txid: row.try_get("refund_ark_txid")?,
        }),
        None => None,
    };
    let escrow = match sats(row, "escrow_sats")? {
        Some(sats) => {
            let spent_into_pool: bool = row.try_get("spent_into_pool")?;
            let written_off: bool = row.try_get("written_off")?;
            // Only an escrow still owed back needs its locktime, which takes its script.
            let opens_at = if spent_into_pool || written_off || refund.is_some() {
                None
            } else {
                row.try_get::<Option<String>, _>("escrow_tap_tree")?
                    .as_deref()
                    .and_then(refund_opens_at)
            };
            Some(LedgerEscrow {
                sats,
                opens_at,
                spent_into_pool,
                written_off,
                refund,
                vtxo: row.try_get("escrow_vtxo")?,
            })
        }
        None => None,
    };
    let payout = match row.try_get::<Option<String>, _>("payout_id")? {
        Some(id) => Some(LedgerPayout {
            id,
            sats: sats(row, "payout_sats")?.unwrap_or_default(),
            initiated_at: unix(row, "payout_initiated_at")?,
            state: if row.try_get::<bool, _>("payout_settled")? {
                PayoutState::Settled(unix(row, "payout_settled_at")?)
            } else if row.try_get::<bool, _>("payout_failed")? {
                PayoutState::Failed
            } else {
                PayoutState::Pending
            },
        }),
        None => None,
    };
    Ok(LedgerEntry {
        entry_id: row.try_get("entry_id")?,
        competition_id: row.try_get("competition_id")?,
        start_time: row
            .try_get::<Option<String>, _>("start_time")?
            .unwrap_or_default(),
        payment_hash: row.try_get("payment_hash")?,
        payment,
        lightning_settled: row.try_get("settled")?,
        lightning_released_at: unix(row, "released_at")?,
        escrow,
        payout,
        funding: row
            .try_get::<Option<String>, _>("funding_outpoint")?
            .as_deref()
            .and_then(ContractFunding::parse),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{leaderboard::Phase, ArkRefundState, Competition, CreateEvent};
    use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
    use coordinator_ark::testing::{keypair, xonly};
    use coordinator_ark_escrow::{EntryEscrow, RelativeTimelock, ServerRules};
    use time::Duration;
    use uuid::Uuid;

    const PLAYER: &str = "player";

    fn at(unix: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(unix).unwrap()
    }

    /// An escrow's tap tree, hex, whose refund opens at `refund_at`.
    fn escrow_tap_tree(refund_at: OffsetDateTime) -> String {
        let rules = ServerRules {
            signer: xonly(&keypair(3)),
            min_exit_delay: RelativeTimelock::Seconds(512),
            block_timelocks_allowed: false,
        };
        let refund_at = refund_at.unix_timestamp() as u32;
        let terms = coordinator_ark::escrow_terms(
            &rules,
            xonly(&keypair(1)),
            xonly(&keypair(2)),
            refund_at,
            refund_at - 3600,
        )
        .unwrap();
        hex::encode(
            EntryEscrow::new(terms)
                .unwrap()
                .vtxo_script()
                .encode_tap_tree(),
        )
    }

    async fn store() -> (CompetitionStore, DBConnection, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let database = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        (CompetitionStore::new(database.clone()), database, directory)
    }

    /// A competition with a 5,000 sat entry fee and a 5% service fee, whose window opened
    /// `days_ago` days ago.
    async fn competition(store: &CompetitionStore, days_ago: i64) -> Uuid {
        let start = OffsetDateTime::now_utc() - Duration::days(days_ago);
        let competition = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: start + Duration::days(2),
            start_observation_date: start,
            end_observation_date: start + Duration::hours(1),
            locations: vec!["KORD".into()],
            number_of_values_per_entry: 1,
            number_of_places_win: 1,
            total_allowed_entries: 3,
            entry_fee: 5_000,
            coordinator_fee: CoordinatorFee::whole_percent(5),
            total_competition_pool: 15_000,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        let id = competition.id;
        store
            .add_competition_with_tickets(competition, vec![])
            .await
            .unwrap();
        id
    }

    /// A paid entry in `event` by `pubkey`, whose ticket carries a network fee: the entry's id and
    /// its ticket's.
    async fn entry(database: &DBConnection, event: Uuid, pubkey: &str) -> (String, String) {
        let (ticket, entry) = (Uuid::now_v7().to_string(), Uuid::now_v7().to_string());
        let (event, pubkey) = (event.to_string(), pubkey.to_owned());
        let ids = (entry.clone(), ticket.clone());
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at,
                             paid_at, network_fee_sats)
                         VALUES (?, ?, 'encrypted', ?, datetime('now'), '2026-09-01 10:00:00', 50)",
                    )
                    .bind(&ticket)
                    .bind(&event)
                    .bind(format!("hash-{ticket}"))
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(
                        "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey,
                             payout_hash, entry_submission)
                         VALUES (?, ?, ?, ?, ?, ?, '{}')",
                    )
                    .bind(&entry)
                    .bind(&event)
                    .bind(&ticket)
                    .bind(&pubkey)
                    .bind(format!("pubkey-{entry}"))
                    .bind(format!("hash-{entry}"))
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        ids
    }

    async fn run(database: &DBConnection, sql: &'static str, binds: Vec<String>) {
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    let mut query = sqlx::query(sql);
                    for bind in binds {
                        query = query.bind(bind);
                    }
                    query.execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    async fn payout(database: &DBConnection, entry: &str, sats: i64, state: &str) {
        let settled = (state == "settled").then(|| "2026-09-03T12:00:00.5Z".to_owned());
        let failed = (state == "failed").then(|| "2026-09-03T11:00:00Z".to_owned());
        let (id, entry) = (Uuid::now_v7().to_string(), entry.to_owned());
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO payouts (id, entry_id, payout_payment_request,
                             payout_amount_sats, initiated_at, succeed_at, failed_at)
                         VALUES (?, ?, 'lnbc1', ?, '2026-09-03T10:00:00.123456789Z', ?, ?)",
                    )
                    .bind(id)
                    .bind(entry)
                    .bind(sats)
                    .bind(settled)
                    .bind(failed)
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    /// Funds the ticket's escrow with its price, refundable from `refund_at`.
    async fn escrow(database: &DBConnection, ticket: &str, refund_at: OffsetDateTime) {
        run(
            database,
            "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree,
                 escrow_address, vtxo_outpoint, vtxo_sats, funded_at)
             VALUES (?1, 'hash-' || ?1, ?2, 'tark1escrow', 'vtxo-' || ?1 || ':1', 5300,
                 1756720800)",
            vec![ticket.to_owned(), escrow_tap_tree(refund_at)],
        )
        .await;
        run(
            database,
            "UPDATE tickets SET settled_at = paid_at WHERE id = ?",
            vec![ticket.to_owned()],
        )
        .await;
    }

    #[tokio::test]
    async fn one_query_reads_what_each_entry_paid_and_got_back() {
        let (store, database, _directory) = store().await;
        let now = OffsetDateTime::now_utc();

        // Won, and the payout settled; before it, a payout that failed.
        let won_in = competition(&store, 5).await;
        let (won, won_ticket) = entry(&database, won_in, PLAYER).await;
        payout(&database, &won, 9_000, "failed").await;
        payout(&database, &won, 12_000, "settled").await;
        run(
            &database,
            "UPDATE tickets SET settled_at = paid_at WHERE id = ?",
            vec![won_ticket],
        )
        .await;
        // Won, with the payout still on its way.
        let pending_in = competition(&store, 4).await;
        let (pending, _) = entry(&database, pending_in, PLAYER).await;
        payout(&database, &pending, 7_000, "pending").await;
        // Its escrow refunded: the refund's Lightning fee is kept back.
        let refunded_in = competition(&store, 3).await;
        let (refunded, refunded_ticket) = entry(&database, refunded_in, PLAYER).await;
        escrow(&database, &refunded_ticket, now - Duration::days(1)).await;
        run(
            &database,
            "INSERT INTO ticket_ark_refunds (ticket_id, refund_id, invoice, payment_hash,
                 fee_sats, state, ark_txid, created_at, updated_at)
             VALUES (?, 'refund-1', 'lnbc1refund', 'refund-hash', 20, 'settled', 'ark-refund-tx',
                 1788436000, 1788436800)",
            vec![refunded_ticket],
        )
        .await;
        // Its escrow not refunded yet, and locked for another day.
        let locked_in = competition(&store, 2).await;
        let (locked, locked_ticket) = entry(&database, locked_in, PLAYER).await;
        let opens = OffsetDateTime::from_unix_timestamp((now + Duration::days(1)).unix_timestamp())
            .unwrap();
        escrow(&database, &locked_ticket, opens).await;
        // Its hold invoice cancelled, which releases the payment.
        let released_in = competition(&store, 1).await;
        let (released, released_ticket) = entry(&database, released_in, PLAYER).await;
        run(
            &database,
            "UPDATE tickets SET invoice_cancelled_at = '2026-09-02 09:30:00' WHERE id = ?",
            vec![released_ticket],
        )
        .await;
        // Its escrow's refund written off by an operator.
        let written_off_in = competition(&store, 6).await;
        let (written_off, written_off_ticket) = entry(&database, written_off_in, PLAYER).await;
        escrow(&database, &written_off_ticket, now - Duration::days(1)).await;
        run(
            &database,
            "INSERT INTO ticket_ark_refund_write_offs (ticket_id, ticket_hash, reason,
                 written_off_at)
             VALUES (?1, 'hash-' || ?1, 'no registration', 1788436800)",
            vec![written_off_ticket],
        )
        .await;
        // Another player's entry is not the player's.
        entry(&database, won_in, "someone-else").await;

        let ledger = store.player_ledger(PLAYER).await.unwrap();
        let ids: Vec<&str> = ledger.iter().map(|row| row.entry_id.as_str()).collect();
        assert_eq!(
            ids,
            [&released, &locked, &refunded, &pending, &won, &written_off].map(String::as_str),
            "newest competition first, and only the player's"
        );
        let by_id = |id: &str| ledger.iter().find(|row| row.entry_id == id).unwrap();

        // Every entry cost the same, all in: 5,000 + 5% + the ticket's network fee.
        for row in &ledger {
            assert_eq!(
                row.payment,
                Some(EntryPayment {
                    entry_fee_sats: 5_000,
                    service_fee_sats: 250,
                    network_fee_sats: 50,
                    total_sats: 5_300,
                    paid_at: Some(at(1_788_256_800)),
                })
            );
            assert!(row.payment_hash.starts_with("hash-"));
        }

        let won = by_id(&won);
        assert!(won.lightning_settled);
        let payout = won.payout.as_ref().unwrap();
        assert_eq!(
            payout.sats, 12_000,
            "the settled payout, not the failed one"
        );
        assert_eq!(payout.state, PayoutState::Settled(Some(at(1_788_436_800))));
        assert_eq!(payout.initiated_at, Some(at(1_788_429_600)));
        assert_eq!(
            by_id(&pending).payout.as_ref().unwrap().state,
            PayoutState::Pending
        );

        let refund = by_id(&refunded).escrow.as_ref().unwrap();
        assert_eq!(refund.sats, 5_300);
        assert_eq!(
            refund.opens_at, None,
            "refunded, so its locktime isn't read"
        );
        let refund = refund.refund.as_ref().unwrap();
        assert_eq!(
            (refund.id.as_str(), refund.fee_sats, refund.state),
            ("refund-1", 20, ArkRefundState::Settled)
        );
        assert_eq!(refund.updated_at, Some(at(1_788_436_800)));
        assert_eq!(refund.ark_txid.as_deref(), Some("ark-refund-tx"));

        let locked = by_id(&locked).escrow.as_ref().unwrap();
        assert_eq!(locked.opens_at, Some(opens));
        assert_eq!(locked.vtxo, Some(format!("vtxo-{locked_ticket}:1")));
        assert!(!locked.spent_into_pool && !locked.written_off && locked.refund.is_none());

        let released = by_id(&released);
        assert_eq!(released.lightning_released_at, Some(at(1_788_341_400)));
        assert!(!released.lightning_settled && released.escrow.is_none());

        let written_off = by_id(&written_off).escrow.as_ref().unwrap();
        assert!(written_off.written_off && written_off.opens_at.is_none());

        // What each shows once the competitions are read: these two won, and the others were
        // called off.
        let mut totals = LedgerTotals::default();
        for row in &ledger {
            let phase = if row.payout.is_some() {
                Phase::Scored
            } else {
                Phase::Cancelled
            };
            totals.add(row, &row.returned(Some(phase), now));
        }
        assert_eq!(
            totals,
            LedgerTotals {
                entries: 6,
                paid_sats: 31_800,
                won_sats: 12_000,
                refunded_sats: 5_280 + 5_300,
                pending_payouts: 1,
                pending_payout_sats: 7_000,
                pending_refunds: 1,
                pending_refund_sats: 5_300,
                locked_until: Some(opens),
            }
        );
        assert_eq!(totals.net_sats(), 22_580 - 31_800);
        assert!(store.player_ledger("nobody").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_entry_carries_its_contract_funding_once_broadcast() {
        let (store, database, _directory) = store().await;
        let event = competition(&store, 1).await;
        entry(&database, event, PLAYER).await;
        let txid: bitcoin::Txid = "f".repeat(64).parse().unwrap();
        let funding = bitcoin::OutPoint::new(txid, 1);
        run(
            &database,
            "UPDATE competitions SET funding_outpoint = ? WHERE id = ?",
            vec![serde_json::to_string(&funding).unwrap(), event.to_string()],
        )
        .await;
        // Not shown before the funding is broadcast.
        assert_eq!(store.player_ledger(PLAYER).await.unwrap()[0].funding, None);

        run(
            &database,
            "UPDATE competitions SET funding_broadcasted_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
             WHERE id = ?",
            vec![event.to_string()],
        )
        .await;
        let funding_read = store.player_ledger(PLAYER).await.unwrap()[0]
            .funding
            .clone()
            .unwrap();
        assert_eq!(
            funding_read,
            ContractFunding {
                txid: txid.to_string(),
                vout: 1,
            }
        );
        assert_eq!(funding_read.outpoint(), funding.to_string());
    }

    fn paid() -> LedgerEntry {
        LedgerEntry {
            entry_id: "e".into(),
            competition_id: "c".into(),
            start_time: String::new(),
            payment_hash: "hash".into(),
            payment: Some(EntryPayment {
                entry_fee_sats: 5_000,
                service_fee_sats: 250,
                network_fee_sats: 50,
                total_sats: 5_300,
                paid_at: None,
            }),
            lightning_settled: false,
            lightning_released_at: None,
            escrow: None,
            payout: None,
            funding: None,
        }
    }

    #[test]
    fn what_came_back_follows_the_competition_until_money_moves() {
        let now = at(1_800_000_000);
        let entry = paid();
        assert_eq!(entry.returned(Some(Phase::Live), now), Returned::InPlay);
        assert_eq!(entry.returned(None, now), Returned::InPlay);
        assert_eq!(
            entry.returned(Some(Phase::AwaitingResult), now),
            Returned::AwaitingResult
        );
        assert_eq!(entry.returned(Some(Phase::Scored), now), Returned::NoPayout);

        // A held payment of a competition that didn't run is released, all of it.
        let Returned::Refund(refund) = entry.returned(Some(Phase::Unfilled), now) else {
            panic!("a held payment is refunded");
        };
        assert_eq!(
            (refund.kind, refund.sats, refund.state),
            (RefundKind::Lightning, 5_300, RefundState::Refunding)
        );
        // Once taken, nothing is owed back through the invoice.
        let settled = LedgerEntry {
            lightning_settled: true,
            ..paid()
        };
        assert_eq!(
            settled.returned(Some(Phase::Cancelled), now),
            Returned::NoRefund
        );

        // An escrow opens for its refund at its locktime.
        let escrowed = LedgerEntry {
            lightning_settled: true,
            escrow: Some(LedgerEscrow {
                sats: 5_300,
                opens_at: Some(now + Duration::hours(3)),
                spent_into_pool: false,
                written_off: false,
                refund: None,
                vtxo: None,
            }),
            ..paid()
        };
        let state = |entry: &LedgerEntry, now| match entry.returned(Some(Phase::Cancelled), now) {
            Returned::Refund(refund) => refund.state,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            state(&escrowed, now),
            RefundState::Locked(now + Duration::hours(3))
        );
        assert_eq!(
            state(&escrowed, now + Duration::hours(4)),
            RefundState::Refunding
        );
        // An escrow a batch spent into its pool is the contract's to pay out.
        let spent = LedgerEntry {
            escrow: Some(LedgerEscrow {
                spent_into_pool: true,
                ..escrowed.escrow.clone().unwrap()
            }),
            ..escrowed.clone()
        };
        assert_eq!(spent.returned(Some(Phase::Scored), now), Returned::NoPayout);
        // A refund written off is no longer on its way; one paid before stays refunded.
        let written_off = LedgerEntry {
            escrow: Some(LedgerEscrow {
                written_off: true,
                ..escrowed.escrow.clone().unwrap()
            }),
            ..escrowed.clone()
        };
        assert_eq!(
            written_off.returned(Some(Phase::Cancelled), now),
            Returned::RefundWrittenOff
        );
        // A refund under way counts once the player's invoice is paid.
        let mut refunding = escrowed.clone();
        refunding.escrow.as_mut().unwrap().refund = Some(EscrowRefund {
            id: "r".into(),
            payment_hash: "h".into(),
            fee_sats: 20,
            state: ArkRefundState::Submitted,
            updated_at: Some(now),
            ark_txid: None,
        });
        assert_eq!(state(&refunding, now), RefundState::Refunding);
        refunding
            .escrow
            .as_mut()
            .unwrap()
            .refund
            .as_mut()
            .unwrap()
            .state = ArkRefundState::Paid;
        assert_eq!(state(&refunding, now), RefundState::Refunded(Some(now)));
    }
}
