//! Lean competition store queries, observer detail reads, pagination, and writer locking on a
//! real migrated database. Cross-layer HTML page and `OperatorCompetition` projection checks live
//! in `api::routes::list_projection_tests`.
use super::*;
use coordinator_infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
use dlctix::{
    bitcoin::{Amount, FeeRate},
    hashlock,
    secp::{MaybeScalar, Scalar},
    ContractParameters, EventLockingConditions, MarketMaker, Outcome, PayoutWeights, Player,
};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

fn competition(start: OffsetDateTime, unlisted: bool) -> Competition {
    Competition::new(&CreateEvent {
        id: Uuid::now_v7(),
        signing_date: start + Duration::days(2),
        start_observation_date: start,
        end_observation_date: start + Duration::hours(1),
        locations: vec!["KORD".into()],
        number_of_values_per_entry: 1,
        number_of_places_win: 1,
        total_allowed_entries: 3,
        entry_fee: 1_000,
        coordinator_fee: CoordinatorFee::whole_percent(10),
        total_competition_pool: 3_000,
        relative_locktime_block_delta: None,
        unlisted,
        scoring_rules: None,
        scoring_fields: None,
        max_entries_per_player: 1,
        contract_options: None,
        streak: None,
    })
}

/// A three-player contract whose only outcome pays every entry the same share, and the
/// attestation of that outcome.
fn pot_return_contract() -> (ContractParameters, EventLockingConditions, MaybeScalar) {
    let point = |byte: u8| Scalar::from_slice(&[byte; 32]).unwrap().base_point_mul();
    let attestation = Scalar::from_slice(&[20; 32]).unwrap();
    let event = EventLockingConditions {
        locking_points: vec![attestation.base_point_mul().into()],
        expiry: None,
    };
    let params = ContractParameters {
        market_maker: MarketMaker { pubkey: point(5) },
        players: (1u8..=3)
            .map(|key| Player {
                pubkey: point(key),
                ticket_hash: hashlock::sha256(&[key + 10; 32]),
                payout_hash: hashlock::sha256(&[key + 1; 32]),
            })
            .collect(),
        event: event.clone(),
        outcome_payouts: [(
            Outcome::Attestation(0),
            PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
        )]
        .into(),
        fee_rate: FeeRate::from_sat_per_vb_u32(1),
        funding_value: Amount::from_sat(3_000),
        relative_locktime_block_delta: 72,
        anchor: None,
        outcome_bound_splits: false,
    };
    (params, event, attestation.into())
}

/// `entries` entries, the first `paid` of them paid for.
async fn enter(database: &DBConnection, event_id: Uuid, entries: usize, paid: usize) {
    database
        .execute_write(move |conn| Box::pin(async move {
            let event = event_id.to_string();
            for index in 0..entries {
                let ticket = Uuid::now_v7().to_string();
                let entry = Uuid::now_v7().to_string();
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_at, paid_at)
                     VALUES (?, ?, 'encrypted', ?, datetime('now'), CASE WHEN ? THEN datetime('now') END)",
                )
                .bind(&ticket)
                .bind(&event)
                .bind(format!("hash-{ticket}"))
                .bind(index < paid)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey,
                         payout_hash, entry_submission)
                     VALUES (?, ?, ?, 'owner', ?, ?, '{}')",
                )
                .bind(&entry)
                .bind(&event)
                .bind(&ticket)
                .bind(format!("pubkey-{entry}"))
                .bind(format!("hash-{entry}"))
                .execute(&mut *conn)
                .await?;
            }
            Ok(())
        }))
        .await
        .unwrap();
}

#[tokio::test]
async fn an_observer_read_preserves_settlement_evidence_without_decoding_the_signed_graph() {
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
    let now = OffsetDateTime::now_utc();
    let (params, event, attestation) = pot_return_contract();
    let mut c = competition(now - Duration::DAY, false);
    c.contract_parameters = Some(params);
    c.event_announcement = Some(event);
    c.signed_at = Some(now);
    c.funding_confirmed_at = Some(now);
    c.awaiting_attestation_at = Some(now);
    c.attestation = Some(attestation);
    let tx = bitcoin::Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn::default()],
        output: vec![bitcoin::TxOut {
            value: Amount::from_sat(3_000),
            script_pubkey: bitcoin::ScriptBuf::new(),
        }],
    };
    c.funding_outpoint = Some(bitcoin::OutPoint {
        txid: tx.compute_txid(),
        vout: 0,
    });
    c.funding_transaction = Some(tx.clone());
    c.outcome_transaction = Some(tx);
    c.errors.push(CompetitionError::InvalidStateTransition(
        "retained evidence".into(),
    ));
    store
        .add_competition_with_tickets(c.clone(), vec![])
        .await
        .unwrap();
    store.update_competitions(vec![c.clone()]).await.unwrap();
    enter(&database, c.id, 3, 3).await;
    let expected = serde_json::to_value(store.get_competition(c.id).await.unwrap()).unwrap();

    let id = c.id;
    database
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query("UPDATE competitions SET signed_contract = ? WHERE id = ?")
                    .bind(b"a graph that must not be decoded".to_vec())
                    .bind(id.to_string())
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .await
        .unwrap();

    let observed = store.get_competition_detail(c.id, false).await.unwrap();
    assert_eq!(serde_json::to_value(observed).unwrap(), expected);
    assert!(
        store.get_competition(c.id).await.is_err(),
        "full reads still decode the graph"
    );
    assert!(matches!(
        store.get_competition_detail(Uuid::now_v7(), false).await,
        Err(sqlx::Error::RowNotFound)
    ));
    database.close().await.unwrap();
}

#[tokio::test]
async fn a_lean_page_reads_neither_the_signed_graph_nor_the_announcement() {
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
    let now = OffsetDateTime::now_utc();
    let (params, event, attestation) = pot_return_contract();
    let mut signed = competition(now - Duration::DAY, false);
    signed.contract_parameters = Some(params);
    signed.event_announcement = Some(event);
    signed.signed_at = Some(now);
    signed.attestation = Some(attestation);
    let open = competition(now + Duration::DAY, false);
    for (row, entries) in [(&signed, 3), (&open, 1)] {
        store
            .add_competition_with_tickets(row.clone(), vec![])
            .await
            .unwrap();
        store.update_competitions(vec![row.clone()]).await.unwrap();
        enter(&database, row.id, entries, entries).await;
    }
    let ids = [signed.id, open.id];
    let by_id = |mut competitions: Vec<Competition>| {
        competitions.sort_by_key(|competition| competition.id);
        competitions
    };
    let expected: Vec<_> = by_id(
        store
            .get_competitions_selected(false, Some(&ids), false)
            .await
            .unwrap(),
    )
    .into_iter()
    .map(|mut competition| {
        competition.signed_contract = None;
        competition.event_announcement = None;
        serde_json::to_value(competition).unwrap()
    })
    .collect();

    // Neither column decodes any more, so a read that touched either fails.
    let id = signed.id;
    database
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                "UPDATE competitions SET signed_contract = ?, event_announcement = ? WHERE id = ?",
            )
            .bind(b"a graph that must not be decoded".to_vec())
            .bind(b"an announcement that must not be decoded".to_vec())
            .bind(id.to_string())
            .execute(&mut *conn)
            .await?;
                Ok(())
            })
        })
        .await
        .unwrap();

    let lean = by_id(
        store
            .get_competitions_selected(false, Some(&ids), true)
            .await
            .unwrap(),
    );
    let counted = lean.iter().find(|row| row.id == signed.id).unwrap();
    assert_eq!((counted.total_entries, counted.total_paid_entries), (3, 3));
    assert_eq!(
        lean.into_iter()
            .map(|competition| serde_json::to_value(competition).unwrap())
            .collect::<Vec<_>>(),
        expected
    );
    assert!(
        store
            .get_competitions_selected(false, Some(&ids), false)
            .await
            .is_err(),
        "full pages still decode both"
    );
    database.close().await.unwrap();
}

#[tokio::test]
async fn operator_payment_coverage_reads_only_successful_outcome_recipients() {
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
    let now = OffsetDateTime::now_utc();
    let (mut params, mut event, attestation) = pot_return_contract();
    event.expiry = Some((now + Duration::DAY).unix_timestamp() as u32);
    params.event = event.clone();
    params.outcome_payouts.insert(
        Outcome::Expiry,
        PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
    );
    let mut c = competition(now - Duration::DAY, false);
    c.event_announcement = Some(event);
    c.contract_parameters = Some(params.clone());
    c.attestation = Some(attestation);
    c.completed_at = Some(now);
    store
        .add_competition_with_tickets(c.clone(), vec![])
        .await
        .unwrap();
    store.update_competitions(vec![c.clone()]).await.unwrap();
    enter(&database, c.id, 3, 3).await;
    let entries: Vec<String> =
        sqlx::query_scalar("SELECT id FROM entries WHERE event_id=? ORDER BY id")
            .bind(c.id.to_string())
            .fetch_all(database.read())
            .await
            .unwrap();
    let assign = entries.clone();
    database
        .execute_write(move |conn| {
            Box::pin(async move {
                for (entry, player) in assign.iter().zip(params.players) {
                    sqlx::query("UPDATE entries SET ephemeral_pubkey=? WHERE id=?")
                        .bind(player.pubkey.to_string())
                        .bind(entry)
                        .execute(&mut *conn)
                        .await?;
                }
                Ok(())
            })
        })
        .await
        .unwrap();
    let read = |c: Competition| {
        let store = store.clone();
        async move { store.operator_payout_progress(&[c]).await.unwrap() }
    };
    let before = read(c.clone()).await;
    assert_eq!(
        before.get(&c.id),
        Some(&OperatorPayoutProgress {
            paid: 0,
            expected: 3
        })
    );

    let payments = entries.clone();
    database.execute_write(move |conn| Box::pin(async move {
        // Pending and failed attempts cannot imply all paid. The schema permits only one
        // live attempt per entry; duplicate and wrong-amount evidence is tested separately.
        for (entry, success, failed, amount) in [(&payments[0], true, false, 1000), (&payments[1], false, false, 1000), (&payments[2], false, true, 1000)] {
            sqlx::query("INSERT INTO payouts(id,entry_id,payout_payment_request,payout_amount_sats,initiated_at,succeed_at,failed_at) VALUES (?,?,'invoice',?,datetime('now'),CASE WHEN ? THEN datetime('now') END,CASE WHEN ? THEN datetime('now') END)")
                .bind(Uuid::now_v7().to_string()).bind(entry).bind(amount).bind(success).bind(failed).execute(&mut *conn).await?;
        }
        Ok(())
    })).await.unwrap();
    let partial = read(c.clone()).await;
    assert_eq!(
        partial.get(&c.id),
        Some(&OperatorPayoutProgress {
            paid: 1,
            expected: 3
        })
    );
    assert!(!partial[&c.id].all_paid());

    database.execute_write(move |conn| Box::pin(async move {
        sqlx::query("UPDATE payouts SET failed_at=datetime('now') WHERE entry_id=? AND succeed_at IS NULL").bind(&entries[1]).execute(&mut *conn).await?;
        for entry in &entries[1..] {
            sqlx::query("INSERT INTO payouts(id,entry_id,payout_payment_request,payout_amount_sats,initiated_at,succeed_at) VALUES (?,?,'invoice',1000,datetime('now'),datetime('now'))").bind(Uuid::now_v7().to_string()).bind(entry).execute(&mut *conn).await?;
        }
        Ok(())
    })).await.unwrap();
    assert!(read(c.clone()).await[&c.id].all_paid());

    c.attestation = None;
    c.expiry_broadcasted_at = Some(now);
    store.update_competitions(vec![c.clone()]).await.unwrap();
    assert_eq!(
        read(c.clone()).await[&c.id],
        OperatorPayoutProgress {
            paid: 3,
            expected: 3
        }
    );
    // A retained expiry marker alongside a later attestation cannot choose the expiry weights.
    c.attestation = Some(attestation);
    store.update_competitions(vec![c.clone()]).await.unwrap();
    assert!(!read(c.clone()).await.contains_key(&c.id));
    c.expiry_broadcasted_at = None;
    store.update_competitions(vec![c.clone()]).await.unwrap();
    let id = c.id.to_string();
    database
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "UPDATE competitions SET contract_parameters='invalid json' WHERE id=?",
                )
                .bind(id)
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    assert!(!read(c.clone()).await.contains_key(&c.id));
    database.close().await.unwrap();
}

#[tokio::test]
async fn api_pages_bound_history_preserve_fields_and_keep_entry_owners_separate() {
    let directory = tempfile::tempdir().unwrap();
    let database = DBConnection::new(
        directory.path().to_str().unwrap(),
        "pages",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    )
    .await
    .unwrap();
    let store = CompetitionStore::new(database.clone());
    let now = OffsetDateTime::now_utc();
    let mut ids = Vec::new();
    for _ in 0..4 {
        let row = competition(now + Duration::HOUR, false);
        ids.push(row.id);
        store
            .add_competition_with_tickets(row, vec![])
            .await
            .unwrap();
    }
    ids.sort_by_key(|id| std::cmp::Reverse(*id));
    let page = ListPage {
        limit: 2,
        history: true,
        ..Default::default()
    };
    assert_eq!(store.competition_page_ids(&page).await.unwrap(), ids[..3]);
    let next = ListPage {
        before: Some(ids[1]),
        ..page.clone()
    };
    assert_eq!(store.competition_page_ids(&next).await.unwrap(), ids[2..]);
    let selected = store
        .get_competitions_selected(false, Some(&ids[..2]), false)
        .await
        .unwrap();
    assert_eq!(selected.len(), 2);
    for row in selected {
        let full = store
            .get_competitions(false)
            .await
            .unwrap()
            .into_iter()
            .find(|full| full.id == row.id)
            .unwrap();
        assert_eq!(
            serde_json::to_value(row).unwrap(),
            serde_json::to_value(full).unwrap()
        );
    }
    enter(&database, ids[0], 3, 1).await;
    assert_eq!(
        store
            .entry_page_ids("owner", &[ids[0]], &page)
            .await
            .unwrap()
            .len(),
        3
    );
    assert!(store
        .entry_page_ids("someone else", &[ids[0]], &page)
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .entry_page_ids("owner", &[ids[1]], &page)
        .await
        .unwrap()
        .is_empty());
    let old = ids[0].to_string();
    database.execute_write(move |conn| Box::pin(async move {
        sqlx::query("UPDATE competitions SET cancelled_at = '2000-01-01T00:00:00Z' WHERE id = ?").bind(&old).execute(&mut *conn).await?;
        sqlx::query("UPDATE list_updates SET updated_at = '2000-01-01T00:00:00Z' WHERE kind='competition' AND id = ?").bind(&old).execute(&mut *conn).await?;
        Ok(())
    })).await.unwrap();
    let current = ListPage {
        limit: 100,
        ..Default::default()
    };
    assert!(!store
        .competition_page_ids(&current)
        .await
        .unwrap()
        .contains(&ids[0]));
    let explicit = ListPage {
        ids: vec![ids[0]],
        ..current.clone()
    };
    assert_eq!(
        store.competition_page_ids(&explicit).await.unwrap(),
        vec![ids[0]]
    );
    let cancelled = ListPage {
        status: Some("cancelled".into()),
        ..current.clone()
    };
    assert_eq!(
        store.competition_page_ids(&cancelled).await.unwrap(),
        vec![ids[0]]
    );
    let changed = ListPage {
        since: Some(now - Duration::MINUTE),
        ..current
    };
    assert_eq!(store.competition_page_ids(&changed).await.unwrap().len(), 3);
    database.close().await.unwrap();
}

#[tokio::test]
async fn payout_transition_waits_for_an_independent_sqlite_writer() {
    let directory = tempfile::tempdir().unwrap();
    let database = DBConnection::new(
        directory.path().to_str().unwrap(),
        "busy",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    )
    .await
    .unwrap();
    let store = CompetitionStore::new(database.clone());
    let row = competition(OffsetDateTime::now_utc() + Duration::HOUR, false);
    let id = row.id;
    store
        .add_competition_with_tickets(row, vec![])
        .await
        .unwrap();
    let other = sqlx::SqlitePool::connect(&format!("sqlite:{}", database.database_path))
        .await
        .unwrap();
    let mut held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("UPDATE competitions SET entries_submitted_at = datetime('now') WHERE id = ?")
        .bind(id.to_string())
        .execute(&mut *held)
        .await
        .unwrap();
    let transition = tokio::spawn(async move { store.close_payout_window(id).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!transition.is_finished(), "a busy writer is waited for");
    held.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), transition)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    other.close().await;
    database.close().await.unwrap();
}
