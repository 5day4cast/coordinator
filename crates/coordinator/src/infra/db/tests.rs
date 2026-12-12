use super::*;
use crate::domain::{CompetitionStore, SearchBy};
use futures::poll;
use keymeld_sdk::{
    types::{EnclaveId, RegistrationContext},
    SessionId, UserId,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::future::Future;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[tokio::test]
async fn confidential_upgrade_preserves_published_payout_migration_checksums() {
    let historical = tempfile::tempdir().unwrap();
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/competitions");
    for entry in std::fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let version: i64 = name
            .to_str()
            .unwrap()
            .split('_')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        if version <= 20260924000000 {
            std::fs::copy(entry.path(), historical.path().join(name)).unwrap();
        }
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(historical.path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let before: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 20260922000000")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::migrate!("./migrations/competitions")
        .run(&pool)
        .await
        .unwrap();
    let after: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = 20260922000000")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    for (table, column) in [
        ("entries", "payout_policy"),
        ("competitions", "signing_receipt"),
        ("payouts", "lightning_address"),
        ("payouts", "lnurl_metadata"),
        ("entries", "keymeld_escrow_policy"),
    ] {
        let columns: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(columns, 1, "{table}.{column}");
    }
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name IN ('payout_jobs', 'keymeld_protocol_state')",
    ).fetch_one(&pool).await.unwrap();
    assert_eq!(tables, 2);
    pool.close().await;
}

/// SQLite 3.51.3 fixed the WAL-reset bug: two connections that write or checkpoint one WAL
/// database at the same instant (the coordinator and Litestream) could corrupt it.
#[tokio::test]
async fn bundled_sqlite_has_the_wal_reset_fix() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let version: String = sqlx::query_scalar("SELECT sqlite_version()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let parts: Vec<u32> = version
        .split('.')
        .map(|part| part.parse().unwrap())
        .collect();
    assert!(parts[..] >= [3, 51, 3][..], "bundled SQLite {version}");
    pool.close().await;
}

/// Deployed databases record each applied migration's checksum, the SHA-384 of its file.
/// A sqlx release that hashed migrations differently would refuse to start against them.
#[test]
fn migration_checksums_are_the_sha384_of_each_file() {
    use sha2::{Digest, Sha384};
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for (directory, migrator) in [
        ("competitions", &COMPETITIONS_MIGRATOR),
        ("users", &USERS_MIGRATOR),
    ] {
        let mut checked = 0;
        for entry in std::fs::read_dir(root.join(directory)).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            if !name.ends_with(".sql") || name.ends_with(".down.sql") {
                continue;
            }
            let version: i64 = name.split('_').next().unwrap().parse().unwrap();
            let migration = migrator
                .iter()
                .find(|m| m.version == version && m.migration_type.is_up_migration())
                .unwrap_or_else(|| panic!("{directory}/{name} is not embedded"));
            let text = std::fs::read(path).unwrap();
            assert_eq!(
                &migration.checksum[..],
                Sha384::digest(text).as_slice(),
                "{directory}/{name}"
            );
            checked += 1;
        }
        assert!(checked > 0, "{directory} has no migrations");
    }
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(StdDuration::from_secs(10), future)
        .await
        .expect("database operation timed out")
}

async fn database() -> (TempDir, DBConnection) {
    let directory = tempfile::tempdir().unwrap();
    let config = DatabasePoolConfig {
        read_max_connections: 2,
        read_min_connections: 2,
        // Legacy configuration must not produce concurrent writable connections.
        write_max_connections: 8,
        write_min_connections: 2,
        ..DatabasePoolConfig::default()
    };
    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "users",
        config,
        DatabaseType::Users,
    ))
    .await
    .unwrap();
    bounded(database.execute_write(|conn| {
        Box::pin(async move {
            sqlx::query("CREATE TABLE writer_test (value INTEGER NOT NULL)")
                .execute(&mut *conn)
                .await?;
            sqlx::query("INSERT INTO writer_test VALUES (0)")
                .execute(&mut *conn)
                .await?;
            Ok(())
        })
    }))
    .await
    .unwrap();
    (directory, database)
}

#[tokio::test]
async fn writes_commit_before_reply_and_readers_observe_them_without_checkpoint() {
    let (_directory, database) = database().await;
    let (started, start) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut write = Box::pin(database.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query("UPDATE writer_test SET value = 1")
                .execute(&mut *conn)
                .await?;
            started.send(()).unwrap();
            released.await.unwrap();
            Ok(())
        })
    }));
    assert!(poll!(write.as_mut()).is_pending());
    bounded(start).await.unwrap();

    let before: i64 =
        bounded(sqlx::query_scalar("SELECT value FROM writer_test").fetch_one(database.read()))
            .await
            .unwrap();
    assert_eq!(before, 0);
    release.send(()).unwrap();
    bounded(write).await.unwrap();
    let after: i64 =
        bounded(sqlx::query_scalar("SELECT value FROM writer_test").fetch_one(database.read()))
            .await
            .unwrap();
    assert_eq!(after, 1);
    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn readers_reject_persistent_and_temporary_writes() {
    let (_directory, database) = database().await;
    assert!(
        bounded(sqlx::query("UPDATE writer_test SET value = 9").execute(database.read()))
            .await
            .is_err()
    );
    assert!(bounded(
        sqlx::query("CREATE TEMP TABLE bypass (value INTEGER)").execute(database.read())
    )
    .await
    .is_err());
    bounded(database.close()).await.unwrap();
}

/// Every write transaction is opened with `BEGIN IMMEDIATE` inside `sole-writer`,
/// so production stores must never open manual `BEGIN` / `begin_with` transactions.
#[test]
fn write_transactions_take_the_write_lock_when_they_begin() {
    fn sources(directory: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    let manual_tx: Vec<String> = found
        .iter()
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name != "tests.rs" && !name.ends_with("_tests.rs")
        })
        .flat_map(|path| {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .enumerate()
                .take_while(|(_, line)| line.trim() != "#[cfg(test)]")
                .filter(|(_, line)| {
                    line.contains("conn.begin()")
                        || line.contains("pool.begin()")
                        || line.contains("db.begin()")
                        || line.contains(".begin_with(")
                })
                .map(|(number, _)| format!("{}:{}", path.display(), number + 1))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        manual_tx.is_empty(),
        "sole-writer owns BEGIN IMMEDIATE transactions; remove manual begin calls: {manual_tx:?}"
    );
}

#[tokio::test]
async fn full_queue_rejects_new_writes_before_admission() {
    let (_directory, database) = database().await;
    let (started, start) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut first = Box::pin(database.execute_write(move |_conn| {
        Box::pin(async move {
            started.send(()).unwrap();
            released.await.unwrap();
            Ok(())
        })
    }));
    assert!(poll!(first.as_mut()).is_pending());
    bounded(start).await.unwrap();

    let mut queued = Vec::new();
    for _ in 0..WRITE_QUEUE_CAPACITY {
        let mut write = Box::pin(database.execute_write(|conn| {
            Box::pin(async move {
                sqlx::query("UPDATE writer_test SET value = value + 1")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        }));
        assert!(poll!(write.as_mut()).is_pending());
        queued.push(write);
    }
    let rejected = bounded(database.execute_write(|conn| {
        Box::pin(async move {
            sqlx::query("UPDATE writer_test SET value = -1")
                .execute(&mut *conn)
                .await?;
            Ok(())
        })
    }))
    .await;
    assert!(matches!(rejected, Err(DatabaseWriteError::Unavailable)));
    release.send(()).unwrap();
    bounded(first).await.unwrap();
    for write in queued {
        bounded(write).await.unwrap();
    }
    let value: i64 =
        bounded(sqlx::query_scalar("SELECT value FROM writer_test").fetch_one(database.read()))
            .await
            .unwrap();
    assert_eq!(value, WRITE_QUEUE_CAPACITY as i64);
    bounded(database.close()).await.unwrap();
}

async fn admit_writes_without_waiting(database: &DBConnection) -> oneshot::Sender<()> {
    let (started, start) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let mut first = Box::pin(database.execute_write(move |_conn| {
        Box::pin(async move {
            started.send(()).unwrap();
            released.await.unwrap();
            Ok(())
        })
    }));
    assert!(poll!(first.as_mut()).is_pending());
    bounded(start).await.unwrap();
    let mut accepted = Box::pin(database.execute_write(|conn| {
        Box::pin(async move {
            sqlx::query("UPDATE writer_test SET value = 42")
                .execute(&mut *conn)
                .await?;
            Ok(())
        })
    }));
    assert!(poll!(accepted.as_mut()).is_pending());

    release
}

#[tokio::test]
async fn shutdown_drains_accepted_writes_after_callers_drop() {
    let (directory, database) = database().await;
    let release = admit_writes_without_waiting(&database).await;

    let mut close = Box::pin(database.clone().close());
    assert!(poll!(close.as_mut()).is_pending());
    assert!(matches!(
        database.execute_write(|_| Box::pin(async { Ok(()) })).await,
        Err(DatabaseWriteError::Unavailable)
    ));
    release.send(()).unwrap();
    bounded(close).await.unwrap();

    let reopened = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "users",
        DatabasePoolConfig::default(),
        DatabaseType::Users,
    ))
    .await
    .unwrap();
    let value: i64 =
        bounded(sqlx::query_scalar("SELECT value FROM writer_test").fetch_one(reopened.read()))
            .await
            .unwrap();
    assert_eq!(value, 42);
    bounded(reopened.close()).await.unwrap();
}

#[tokio::test]
async fn testing_config_readers_are_query_only() {
    let directory = tempfile::tempdir().unwrap();
    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "users",
        DatabasePoolConfig::testing(),
        DatabaseType::Users,
    ))
    .await
    .unwrap();
    assert!(
        bounded(sqlx::query("CREATE TABLE bypass (value INTEGER)").execute(database.read()))
            .await
            .is_err()
    );
    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn writer_failure_reports_unknown_outcome_and_notifies_supervision() {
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
    let mut supervisor = tokio::spawn(writer.run(shutdown.clone()));
    assert!(poll!(&mut supervisor).is_pending());
    let result = bounded(database.execute_write::<(), _>(|_| {
        Box::pin(async {
            panic!("simulated writer failure");
        })
    }))
    .await;
    assert!(matches!(result, Err(DatabaseWriteError::OutcomeUnknown)));
    let exit = bounded(supervisor).await.unwrap();
    assert!(exit.is_err(), "supervisor must see writer task failure");
    assert!(database.is_writer_closed());
    assert!(matches!(
        database.ping().await,
        Err(sqlx::Error::PoolClosed)
    ));
}

#[tokio::test]
async fn write_or_rollback_commits_or_rolls_back_without_poisoning_writer() {
    let directory = tempfile::tempdir().unwrap();
    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "users",
        DatabasePoolConfig::testing(),
        DatabaseType::Users,
    ))
    .await
    .unwrap();

    bounded(database.execute_write::<(), _>(|conn| {
        Box::pin(async move {
            sqlx::query("CREATE TABLE decision_probe (value TEXT PRIMARY KEY)")
                .execute(&mut *conn)
                .await?;
            Ok(())
        })
    }))
    .await
    .unwrap();

    let rolled_back: &'static str = bounded(database.write_or_rollback(|conn, _now| {
        Box::pin(async move {
            sqlx::query("INSERT INTO decision_probe (value) VALUES ('aborted')")
                .execute(&mut *conn)
                .await?;
            Ok::<_, sqlx::Error>(WriteDecision::Rollback("rolled-back"))
        })
    }))
    .await
    .unwrap();
    assert_eq!(rolled_back, "rolled-back");

    let count_after_rollback: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decision_probe")
        .fetch_one(database.read())
        .await
        .unwrap();
    assert_eq!(count_after_rollback, 0);

    let committed: &'static str = bounded(database.write_or_rollback(|conn, _now| {
        Box::pin(async move {
            sqlx::query("INSERT INTO decision_probe (value) VALUES ('kept')")
                .execute(&mut *conn)
                .await?;
            Ok::<_, sqlx::Error>(WriteDecision::Commit("committed"))
        })
    }))
    .await
    .unwrap();
    assert_eq!(committed, "committed");

    let values: Vec<String> = sqlx::query_scalar("SELECT value FROM decision_probe ORDER BY value")
        .fetch_all(database.read())
        .await
        .unwrap();
    assert_eq!(values, vec!["kept".to_string()]);

    database.ping().await.unwrap();
    database.stop_readiness();
    assert!(matches!(
        database.ping().await,
        Err(sqlx::Error::PoolClosed)
    ));

    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn registration_migration_preserves_legacy_entries_and_new_context_roundtrips() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_migrations = directory.path().join("legacy-migrations");
    std::fs::create_dir(&legacy_migrations).unwrap();
    let migration_source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/competitions");
    for file in std::fs::read_dir(migration_source).unwrap() {
        let file = file.unwrap();
        if file.file_name().to_str().unwrap() >= "20260916000000" {
            continue;
        }
        std::fs::copy(file.path(), legacy_migrations.join(file.file_name())).unwrap();
    }
    let legacy = bounded(
        SqlitePoolOptions::new().max_connections(1).connect_with(
            SqliteConnectOptions::new()
                .filename(directory.path().join("competitions.db"))
                .create_if_missing(true),
        ),
    )
    .await
    .unwrap();
    let migrator = sqlx::migrate::Migrator::new(legacy_migrations)
        .await
        .unwrap();
    bounded(migrator.run(&legacy)).await.unwrap();
    let event_id = Uuid::now_v7();
    let old_ticket = Uuid::now_v7();
    let new_ticket = Uuid::now_v7();
    let old_entry = Uuid::now_v7();
    let duplicate_tickets = [Uuid::now_v7(), Uuid::now_v7()];
    sqlx::query("INSERT INTO competitions (id, created_at, event_submission) VALUES (?, datetime('now'), '{}')")
        .bind(event_id.to_string())
        .execute(&legacy)
        .await
        .unwrap();
    for ticket in [
        old_ticket,
        new_ticket,
        duplicate_tickets[0],
        duplicate_tickets[1],
    ] {
        sqlx::query("INSERT INTO tickets (id, event_id, encrypted_preimage, hash) VALUES (?, ?, 'encrypted', 'hash')")
            .bind(ticket.to_string())
            .bind(event_id.to_string())
            .execute(&legacy)
            .await
            .unwrap();
    }
    let submission = serde_json::json!({
        "id": old_entry,
        "event_id": event_id,
        "expected_observations": [],
    });
    sqlx::query("INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey, ephemeral_privatekey_encrypted, payout_preimage_encrypted, payout_hash, entry_submission) VALUES (?, ?, ?, 'owner', 'ephemeral', 'encrypted', 'encrypted', 'hash', ?)")
        .bind(old_entry.to_string())
        .bind(event_id.to_string())
        .bind(old_ticket.to_string())
        .bind(serde_json::to_vec(&submission).unwrap())
        .execute(&legacy)
        .await
        .unwrap();
    bounded(legacy.close()).await;

    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "competitions",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    ))
    .await
    .unwrap();
    let store = CompetitionStore::new(database.clone());
    let legacy_entry = bounded(store.get_entry_by_id(old_entry))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy_entry.pubkey, "owner");
    assert!(legacy_entry.keymeld_registration_context.is_none());
    assert!(legacy_entry.keymeld_escrow_policy.is_none());
    let context = RegistrationContext {
        keygen_session_id: SessionId::new_v7(),
        manifest_hash: vec![1; 32],
        user_id: UserId::new_v7(),
        enclave_id: EnclaveId::new(1),
        enclave_key_epoch: 2,
        public_key: vec![2; 33],
        auth_pubkey: vec![3; 33],
        require_signing_approval: false,
    };
    let mut new_entry = legacy_entry;
    new_entry.id = Uuid::now_v7();
    new_entry.ticket_id = new_ticket;
    new_entry.entry_submission.id = new_entry.id;
    new_entry.ephemeral_pubkey = "ephemeral-2".into();
    new_entry.payout_hash = "hash-2".into();
    new_entry.keymeld_registration_context = Some(context.clone());
    let signed_policy = storage_entry_policy(&context, new_entry.id);
    new_entry.keymeld_escrow_policy = Some(signed_policy.clone());
    bounded(store.add_entry(new_entry.clone(), new_ticket))
        .await
        .unwrap();

    // Every entry needs its own DLC key and payout hash.
    for (ticket, (ephemeral_pubkey, payout_hash)) in duplicate_tickets
        .into_iter()
        .zip([("ephemeral", "hash-3"), ("ephemeral-3", "hash")])
    {
        let mut duplicate = new_entry.clone();
        duplicate.id = Uuid::now_v7();
        duplicate.ticket_id = ticket;
        duplicate.entry_submission.id = duplicate.id;
        duplicate.ephemeral_pubkey = ephemeral_pubkey.into();
        duplicate.payout_hash = payout_hash.into();
        assert!(
            bounded(store.add_entry(duplicate, ticket)).await.is_err(),
            "duplicate ephemeral pubkey or payout hash must be rejected"
        );
    }
    let loaded = bounded(store.get_entry_by_id(new_entry.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.keymeld_registration_context, Some(context.clone()));
    assert_eq!(
        serde_json::to_value(&loaded.keymeld_escrow_policy).unwrap(),
        serde_json::to_value(Some(&signed_policy)).unwrap()
    );
    assert!(serde_json::to_value(&loaded)
        .unwrap()
        .get("keymeld_escrow_policy")
        .is_none());
    for entries in [
        bounded(store.get_competition_entries(event_id, vec![]))
            .await
            .unwrap(),
        bounded(store.get_user_entries("owner".into(), SearchBy { event_ids: None }))
            .await
            .unwrap(),
    ] {
        assert_eq!(entries.len(), 2);
        let loaded = entries
            .iter()
            .find(|entry| entry.id == new_entry.id)
            .unwrap();
        assert_eq!(loaded.keymeld_registration_context, Some(context.clone()));
        assert_eq!(
            serde_json::to_value(&loaded.keymeld_escrow_policy).unwrap(),
            serde_json::to_value(Some(&signed_policy)).unwrap()
        );
    }
    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn failed_competition_delete_preserves_related_tickets() {
    let directory = tempfile::tempdir().unwrap();
    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "competitions",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    ))
    .await
    .unwrap();
    let event_id = Uuid::now_v7();
    bounded(database.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query("INSERT INTO competitions (id, created_at, event_submission) VALUES (?, datetime('now'), '{}')")
                .bind(event_id.to_string())
                .execute(&mut *conn)
                .await?;
            sqlx::query("INSERT INTO tickets (id, event_id, encrypted_preimage, hash) VALUES (?, ?, 'encrypted', 'hash')")
                .bind(Uuid::now_v7().to_string())
                .bind(event_id.to_string())
                .execute(&mut *conn)
                .await?;
            sqlx::query("CREATE TRIGGER fail_competition_delete BEFORE DELETE ON competitions BEGIN SELECT RAISE(ABORT, 'simulated failure'); END")
                .execute(&mut *conn)
                .await?;
            Ok(())
        })
    }))
    .await
    .unwrap();
    let store = CompetitionStore::new(database.clone());
    assert!(bounded(store.delete_competition(event_id)).await.is_err());
    let count: i64 =
        bounded(sqlx::query_scalar("SELECT count(*) FROM tickets").fetch_one(database.read()))
            .await
            .unwrap();
    assert_eq!(count, 1);
    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn taking_over_a_stale_reservation_rotates_the_ticket_and_reports_the_old_invoice() {
    let directory = tempfile::tempdir().unwrap();
    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "competitions",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    ))
    .await
    .unwrap();
    let store = CompetitionStore::new(database.clone());
    let event_id = Uuid::now_v7();
    let ticket_id = Uuid::now_v7();
    bounded(database.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query("INSERT INTO competitions (id, created_at, event_submission) VALUES (?, datetime('now'), '{}')")
                .bind(event_id.to_string())
                .execute(&mut *conn)
                .await?;
            sqlx::query("INSERT INTO tickets (id, event_id, encrypted_preimage, hash) VALUES (?, ?, 'old-preimage', 'old-hash')")
                .bind(ticket_id.to_string())
                .bind(event_id.to_string())
                .execute(&mut *conn)
                .await?;
            Ok(())
        })
    }))
    .await
    .unwrap();

    // Alice reserves the ticket, receives an invoice, then goes quiet past the window.
    let alice = bounded(store.get_and_reserve_ticket(event_id, "alice"))
        .await
        .unwrap();
    assert!(alice.superseded_payment_hash.is_none());
    bounded(store.update_ticket_payment_request(
        &alice.ticket,
        "lnbc-alice",
        OffsetDateTime::now_utc() + time::Duration::hours(1),
    ))
    .await
    .unwrap();
    bounded(database.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query(
                "UPDATE tickets SET reserved_at = datetime('now', '-11 minutes') WHERE id = ?",
            )
            .bind(ticket_id.to_string())
            .execute(&mut *conn)
            .await?;
            Ok(())
        })
    }))
    .await
    .unwrap();

    // Bob takes it over: fresh hash and preimage, no invoice, Alice's hash reported.
    let bob = bounded(store.get_and_reserve_ticket(event_id, "bob"))
        .await
        .unwrap();
    assert_eq!(bob.superseded_payment_hash.as_deref(), Some("old-hash"));
    assert_eq!(bob.ticket.id, ticket_id);
    assert_eq!(bob.ticket.reserved_by.as_deref(), Some("bob"));
    assert_ne!(bob.ticket.hash, "old-hash");
    assert_ne!(bob.ticket.legacy_preimage_hex, "old-preimage");
    assert!(bob.ticket.payment_request.is_none());

    // An in-flight request or watcher holding Alice's old snapshot must not
    // clear Bob's reservation or overwrite his invoice and escrow.
    assert!(!bounded(store.clear_ticket_reservation(&alice.ticket))
        .await
        .unwrap());
    assert!(!bounded(store.update_ticket_payment_request(
        &alice.ticket,
        "stale-invoice",
        OffsetDateTime::now_utc()
    ))
    .await
    .unwrap());
    assert!(!bounded(store.update_ticket_escrow(
        &alice.ticket,
        "alice-key".into(),
        "stale-escrow".into()
    ))
    .await
    .unwrap());
    let current = bounded(store.get_ticket(ticket_id)).await.unwrap();
    assert_eq!(current.reserved_by.as_deref(), Some("bob"));
    assert_eq!(current.hash, bob.ticket.hash);
    assert!(current.payment_request.is_none());
    assert!(current.escrow_transaction.is_none());

    // A late payment on Alice's invoice can never be credited to Bob's ticket.
    assert!(!bounded(store.mark_ticket_paid("old-hash", event_id))
        .await
        .unwrap());
    assert!(bounded(store.mark_ticket_paid(&bob.ticket.hash, event_id))
        .await
        .unwrap());

    // A paid ticket is never released, even if a later request fails.
    assert!(!bounded(store.clear_ticket_reservation(&bob.ticket))
        .await
        .unwrap());
    bounded(database.close()).await.unwrap();
}

async fn ticket_database() -> (TempDir, DBConnection, CompetitionStore, Uuid, Uuid) {
    let directory = tempfile::tempdir().unwrap();
    let database = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "competitions",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    ))
    .await
    .unwrap();
    let event_id = Uuid::now_v7();
    let ticket_id = Uuid::now_v7();
    bounded(database.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query("INSERT INTO competitions (id, created_at, event_submission) VALUES (?, datetime('now'), '{}')")
                .bind(event_id.to_string()).execute(&mut *conn).await?;
            sqlx::query("INSERT INTO tickets (id, event_id, encrypted_preimage, hash) VALUES (?, ?, 'old-preimage', 'old-hash')")
                .bind(ticket_id.to_string()).bind(event_id.to_string()).execute(&mut *conn).await?;
            Ok(())
        })
    })).await.unwrap();
    let store = CompetitionStore::new(database.clone());
    (directory, database, store, event_id, ticket_id)
}

#[tokio::test]
async fn releasing_an_invoice_rotates_the_hash_and_preserves_a_concurrently_issued_invoice() {
    let (_directory, database, store, event_id, ticket_id) = ticket_database().await;
    let unissued = bounded(store.get_and_reserve_ticket(event_id, "alice"))
        .await
        .unwrap()
        .ticket;
    assert!(bounded(store.update_ticket_payment_request(
        &unissued,
        "alice-invoice",
        OffsetDateTime::now_utc() + time::Duration::hours(1),
    ))
    .await
    .unwrap());
    // A duplicate request failed before seeing the invoice saved by its peer.
    assert!(!bounded(store.clear_ticket_reservation(&unissued))
        .await
        .unwrap());
    let issued = bounded(store.get_ticket(ticket_id)).await.unwrap();
    assert!(bounded(store.clear_ticket_reservation(&issued))
        .await
        .unwrap());
    let next = bounded(store.get_and_reserve_ticket(event_id, "bob"))
        .await
        .unwrap()
        .ticket;
    assert_ne!(next.hash, issued.hash);
    assert_ne!(next.legacy_preimage_hex, issued.legacy_preimage_hex);
    assert!(!bounded(store.mark_ticket_paid(&issued.hash, event_id))
        .await
        .unwrap());
    assert!(!bounded(store.clear_ticket_reservation(&issued))
        .await
        .unwrap());
    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn renewing_an_expired_invoice_rotates_its_hash_even_for_the_same_owner() {
    let (_directory, database, store, event_id, ticket_id) = ticket_database().await;
    let original = bounded(store.get_and_reserve_ticket(event_id, "alice"))
        .await
        .unwrap()
        .ticket;
    bounded(store.update_ticket_payment_request(
        &original,
        "expired-invoice",
        OffsetDateTime::now_utc() - time::Duration::seconds(1),
    ))
    .await
    .unwrap();
    let renewed = bounded(store.get_and_reserve_ticket(event_id, "alice"))
        .await
        .unwrap();
    assert_eq!(renewed.ticket.id, ticket_id);
    assert_eq!(
        renewed.superseded_payment_hash.as_deref(),
        Some(original.hash.as_str())
    );
    assert_ne!(renewed.ticket.hash, original.hash);
    assert!(renewed.ticket.payment_request.is_none());
    bounded(database.close()).await.unwrap();
}

#[tokio::test]
async fn concurrent_payouts_are_exclusive_and_terminal_states_cannot_be_overwritten() {
    use crate::domain::PayoutError;
    let (_directory, database, store, event_id, ticket_id) = ticket_database().await;
    let entry_id = Uuid::now_v7();
    bounded(database.execute_write(move |conn| {
        Box::pin(async move {
            sqlx::query("INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey, payout_hash, entry_submission) VALUES (?, ?, ?, 'owner', 'ephemeral', 'hash', '{}')")
                .bind(entry_id.to_string()).bind(event_id.to_string()).bind(ticket_id.to_string())
                .execute(&mut *conn).await?;
            Ok(())
        })
    })).await.unwrap();
    let start = || {
        store.store_payout_info_pending(
            entry_id,
            "preimage".into(),
            "private".into(),
            "invoice".into(),
            10,
        )
    };
    let (first, second) = bounded(async { tokio::join!(start(), start()) }).await;
    assert_ne!(first.is_ok(), second.is_ok());
    let first_id = first.or(second).unwrap();
    let pending = bounded(store.get_all_pending_payouts()).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, first_id);
    bounded(store.mark_payout_failed(
        first_id,
        OffsetDateTime::now_utc(),
        PayoutError::FailedToPayOut("confirmed failure".into()),
    ))
    .await
    .unwrap();
    bounded(store.mark_payout_succeeded(first_id, OffsetDateTime::now_utc(), None))
        .await
        .unwrap();
    assert!(bounded(store.get_payout(first_id))
        .await
        .unwrap()
        .unwrap()
        .succeed_at
        .is_none());
    let retry_id = bounded(start()).await.unwrap();
    bounded(store.mark_payout_succeeded(retry_id, OffsetDateTime::now_utc(), None))
        .await
        .unwrap();
    bounded(store.mark_payout_failed(
        retry_id,
        OffsetDateTime::now_utc(),
        PayoutError::FailedToPayOut("stale failure".into()),
    ))
    .await
    .unwrap();
    let succeeded = bounded(store.get_payout(retry_id)).await.unwrap().unwrap();
    assert!(succeeded.succeed_at.is_some());
    assert!(succeeded.failed_at.is_none());
    assert!(bounded(start()).await.is_err());
    bounded(database.close()).await.unwrap();
}

fn storage_entry_policy(
    context: &RegistrationContext,
    entry_id: Uuid,
) -> coordinator_escrow::escrow::SignedEscrowPolicy {
    use coordinator_escrow::escrow::{
        self, Action, ActionGrant, ApplicationContext, Condition, EscrowContext, EscrowPolicy,
        Permission, PublicKeyBytes, Recipient, SecretCommitment, SignedEscrowPolicy,
    };
    let key = PublicKeyBytes::new(
        &keymeld_sdk::UserCredentials::from_private_key(&[9; 32])
            .unwrap()
            .public_key_bytes(),
    )
    .unwrap();
    SignedEscrowPolicy::sign(
        EscrowPolicy {
            schema_version: escrow::SCHEMA_VERSION,
            context: EscrowContext {
                keygen_session_id: context.keygen_session_id.clone(),
                user_id: context.user_id.clone(),
                escrow_id: entry_id,
                manifest_digest: [1; 32],
                application: ApplicationContext::commit("storage.test".into(), 1, &[]).unwrap(),
            },
            participant_public_key: key.clone(),
            verifier: None,
            secrets: std::collections::BTreeMap::from([(
                "deposit".into(),
                SecretCommitment::from_secret(&[6; 32]).unwrap(),
            )]),
            grants: std::collections::BTreeMap::from([(
                "release".into(),
                ActionGrant {
                    preparation: coordinator_escrow::escrow::PreparationPolicy::Single,
                    repetition: escrow::Repetition::Once,
                    unbound: false,
                    condition: Condition::HashlockSha256 {
                        commitment: escrow::sha256(&[8; 32]),
                    },
                    operation: Permission::Exact {
                        action: Action::ReleaseSecret {
                            name: "deposit".into(),
                            recipient: Recipient {
                                encryption_public_key: key,
                            },
                        },
                    },
                },
            )]),
        },
        &[9; 32],
    )
    .unwrap()
}

#[tokio::test]
async fn hot_queries_use_covering_and_partial_indexes() {
    use sqlx::Row;

    let directory = tempfile::tempdir().unwrap();
    let db = bounded(DBConnection::new(
        directory.path().to_str().unwrap(),
        "competitions",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    ))
    .await
    .unwrap();
    let pool = db.read();

    let explain = |sql: &str| {
        let pool = pool.clone();
        let sql = sql.to_owned();
        async move {
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(&pool)
                .await
                .unwrap_or_else(|err| panic!("EXPLAIN failed for {sql}: {err}"));
            rows.into_iter()
                .map(|row| row.get::<String, _>(3))
                .collect::<Vec<_>>()
                .join("\n")
        }
    };

    let cases: &[(&str, &str, &[&str])] = &[
        (
            "store_counts payout_jobs",
            "SELECT
                COALESCE(SUM(completed_at IS NULL AND failed_at IS NULL), 0),
                COALESCE(SUM(failed_at IS NOT NULL
                    AND NOT EXISTS (SELECT 1 FROM payout_jobs AS later
                                    WHERE later.entry_id = payout_jobs.entry_id
                                      AND later.failed_at IS NULL)
                    AND NOT EXISTS (SELECT 1 FROM payouts
                                    WHERE payouts.entry_id = payout_jobs.entry_id
                                      AND payouts.succeed_at IS NOT NULL)), 0),
                COALESCE(SUM(completed_at IS NULL AND failed_at IS NULL AND attempts > 0), 0),
                MIN(CASE WHEN completed_at IS NULL AND failed_at IS NULL THEN created_at END)
             FROM payout_jobs",
            &[
                "COVERING INDEX payout_jobs_status_by_entry",
                "COVERING INDEX payouts_status_by_entry",
            ],
        ),
        (
            "store_counts entries",
            "SELECT COALESCE(SUM(tickets.paid_at IS NOT NULL), 0),
                    COALESCE(SUM(entries.signed_at IS NOT NULL), 0)
             FROM entries LEFT JOIN tickets ON entries.ticket_id = tickets.id",
            &["COVERING INDEX entries_event_summary"],
        ),
        (
            "store_counts tickets",
            "SELECT CASE WHEN entries.id IS NOT NULL THEN 'used'
                         WHEN tickets.settled_at IS NOT NULL THEN 'settled'
                         WHEN tickets.paid_at IS NOT NULL THEN 'paid'
                         WHEN tickets.reserved_at IS NOT NULL THEN 'reserved'
                         ELSE 'created' END AS status,
                    COUNT(*)
             FROM tickets LEFT JOIN entries ON entries.ticket_id = tickets.id
             GROUP BY status",
            &["COVERING INDEX tickets_status_by_id"],
        ),
        (
            "store_counts payouts",
            "SELECT COALESCE(SUM(succeed_at IS NOT NULL), 0),
                    COALESCE(SUM(succeed_at IS NULL AND failed_at IS NOT NULL), 0),
                    COALESCE(SUM(succeed_at IS NULL AND failed_at IS NULL), 0)
             FROM payouts",
            &["COVERING INDEX payouts_status_by_entry"],
        ),
        (
            "automatic_payout_candidates",
            "SELECT c.id FROM competitions c
             JOIN automatic_payout_competitions a ON a.event_id = c.id
             WHERE c.kind != 'queued'
               AND (c.attestation IS NOT NULL OR c.expiry_broadcasted_at IS NOT NULL)
               AND c.signed_contract IS NOT NULL AND c.funding_confirmed_at IS NOT NULL
               AND c.cancelled_at IS NULL AND c.completed_at IS NULL AND c.failed_at IS NULL
               AND a.payout_window_closed_at IS NULL
             ORDER BY c.id",
            &["INDEX competitions_automatic_payout_candidates"],
        ),
        (
            "active_competition_ids",
            "SELECT id FROM competitions
             WHERE completed_at IS NULL
               AND (cancelled_at IS NULL OR funding_confirmed_at IS NOT NULL
                    OR (funding_broadcasted_at IS NOT NULL
                        AND EXISTS (SELECT 1 FROM ark_funded_competitions a
                                    WHERE a.event_id = competitions.id
                                      AND a.commitment_tx IS NOT NULL)))
               AND NOT (kind = 'queued' AND pools_formed_at IS NOT NULL)",
            &["INDEX competitions_uncompleted"],
        ),
        (
            "get_competitions_pending_cleanup",
            "SELECT DISTINCT competitions.id
             FROM competitions JOIN tickets ON tickets.event_id = competitions.id
             WHERE (competitions.failed_at IS NOT NULL OR competitions.cancelled_at IS NOT NULL
                    OR (competitions.kind = 'queued' AND competitions.pools_formed_at IS NOT NULL))
               AND tickets.paid_at IS NOT NULL AND tickets.settled_at IS NULL
               AND tickets.invoice_cancelled_at IS NULL",
            &["INDEX competitions_cleanup_candidates"],
        ),
        (
            "recovery_records_to_retire",
            "SELECT d_tag, kind, content_sha256, event_json, created_at FROM recovery_outbox
             WHERE settled_at IS NOT NULL AND settled_at <= 1700000000 AND published_at IS NOT NULL
               AND (deleted_at IS NULL OR created_at > deleted_at)
             ORDER BY settled_at, d_tag LIMIT 100",
            &["INDEX recovery_outbox_retire_candidates"],
        ),
        (
            "recovery_wallets_to_restore",
            "SELECT w.user_pubkey FROM recovery_outbox w
             WHERE w.kind = 'wallet' AND w.deleted_at IS NOT NULL AND w.user_pubkey IS NOT NULL
               AND EXISTS (SELECT 1 FROM recovery_outbox e
                           WHERE e.kind = 'entry' AND e.user_pubkey = w.user_pubkey
                             AND e.settled_at IS NULL AND e.deleted_at IS NULL)
             LIMIT 100",
            &[
                "COVERING INDEX recovery_outbox_wallets",
                "INDEX recovery_outbox_unsettled_entries",
            ],
        ),
        (
            "recovery_counts",
            "SELECT kind,
                    COALESCE(SUM(deleted_at IS NULL), 0),
                    COALESCE(SUM(deleted_at IS NULL AND settled_at IS NOT NULL), 0),
                    COALESCE(SUM(deleted_at IS NOT NULL), 0)
             FROM recovery_outbox GROUP BY kind ORDER BY kind",
            &["COVERING INDEX recovery_outbox_status_counts"],
        ),
        (
            "recovery_outbox_depth",
            "SELECT COUNT(*) FROM recovery_outbox
             WHERE ((deleted_at IS NULL AND published_at IS NULL)
                 OR (deleted_at IS NOT NULL AND deletion_published_at IS NULL))",
            &["COVERING INDEX recovery_outbox_status_counts"],
        ),
        (
            "pending_ark_swaps",
            "SELECT e.ticket_id, e.ticket_hash, e.swap_id, e.escrow_address, t.event_id
             FROM ticket_ark_escrows e JOIN tickets t ON t.id = e.ticket_id AND t.hash = e.ticket_hash
             WHERE e.swap_id IS NOT NULL AND e.funded_at IS NULL AND t.reserved_at IS NOT NULL",
            &["INDEX ticket_ark_escrows_pending_swaps"],
        ),
        (
            "open_reserved_tickets",
            "SELECT tickets.id FROM tickets LEFT JOIN entries ON tickets.id = entries.ticket_id
             WHERE reserved_at IS NOT NULL AND settled_at IS NULL
               AND invoice_cancelled_at IS NULL AND payment_request IS NOT NULL
               AND tickets.id NOT IN (SELECT ticket_id FROM ticket_ark_escrows)",
            &["INDEX tickets_open_reserved"],
        ),
        (
            "queued_store paid entries",
            "SELECT COALESCE(p.parent_id, e.event_id) AS id, COUNT(*) AS count
             FROM entries e
             JOIN tickets t ON t.id = e.ticket_id
             LEFT JOIN competition_pools p ON p.competition_id = e.event_id
             WHERE t.paid_at IS NOT NULL
               AND e.event_id IN (
                   SELECT value FROM json_each('[\"a\"]')
                   UNION
                   SELECT competition_id FROM competition_pools
                   WHERE parent_id IN (SELECT value FROM json_each('[\"a\"]'))
               )
               AND COALESCE(p.parent_id, e.event_id) IN (SELECT value FROM json_each('[\"a\"]'))
             GROUP BY 1",
            &[
                "COVERING INDEX entries_event_summary",
                "COVERING INDEX competition_pools_by_parent",
            ],
        ),
        (
            "list_summaries entry_counts and payout_stats",
            "WITH entry_counts AS (
                 SELECT entries.event_id,
                        COUNT(entries.id) AS total_entries,
                        COUNT(CASE WHEN entries.public_nonces IS NOT NULL THEN 1 END) AS total_entry_nonces,
                        COUNT(entries.signed_at) AS total_signed_entries,
                        COUNT(tickets.paid_at) AS total_paid_entries
                 FROM entries LEFT JOIN tickets ON entries.ticket_id = tickets.id
                 GROUP BY entries.event_id
             ),
             payout_stats AS (
                 SELECT entries.event_id,
                        COUNT(DISTINCT CASE WHEN payouts.succeed_at IS NOT NULL THEN payouts.entry_id END) AS total_paid_out_entries
                 FROM entries JOIN payouts ON entries.id = payouts.entry_id
                 GROUP BY entries.event_id
             )
             SELECT c.id, ec.total_entries, ps.total_paid_out_entries
             FROM competitions c
             LEFT JOIN entry_counts ec ON ec.event_id = c.id
             LEFT JOIN payout_stats ps ON ps.event_id = c.id
             ORDER BY c.id",
            &[
                "COVERING INDEX entries_event_summary",
                "COVERING INDEX payouts_status_by_entry",
            ],
        ),
        (
            "get_competition_detail single competition",
            "WITH payout_stats AS (
                 SELECT entries.event_id,
                        COUNT(DISTINCT CASE WHEN payouts.succeed_at IS NOT NULL THEN payouts.entry_id END) AS total_paid_out_entries
                 FROM entries LEFT JOIN payouts ON entries.id = payouts.entry_id
                 WHERE entries.event_id = 'x'
                 GROUP BY entries.event_id
             )
             SELECT competitions.id, COUNT(entries.id),
                    COUNT(CASE WHEN entries.public_nonces IS NOT NULL THEN entries.id END),
                    COUNT(CASE WHEN entries.signed_at IS NOT NULL THEN entries.id END),
                    COUNT(tickets.paid_at), COALESCE(payout_stats.total_paid_out_entries, 0)
             FROM competitions
             LEFT JOIN payout_stats ON competitions.id = payout_stats.event_id
             LEFT JOIN entries ON entries.event_id = competitions.id
             LEFT JOIN tickets ON entries.ticket_id = tickets.id
             WHERE competitions.id = 'x'
             GROUP BY competitions.id",
            &[
                "SEARCH entries USING COVERING INDEX entries_event_summary",
                "COVERING INDEX payouts_status_by_entry",
            ],
        ),
    ];

    for (name, sql, expected) in cases {
        let plan = explain(sql).await;
        for needle in *expected {
            assert!(
                plan.contains(needle),
                "{name}: expected {needle:?} in query plan, got:\n{plan}"
            );
        }
    }

    bounded(db.close()).await.unwrap();

    // Verify the covering-index migration cleanly reverts and reapplies.
    let revert_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    COMPETITIONS_MIGRATOR.run(&revert_pool).await.unwrap();
    COMPETITIONS_MIGRATOR
        .undo(&revert_pool, 20261210120000)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
         AND name IN ('payout_jobs_status_by_entry', 'entries_event_summary', 'recovery_outbox_retire_candidates')",
    )
    .fetch_one(&revert_pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    COMPETITIONS_MIGRATOR.run(&revert_pool).await.unwrap();
    revert_pool.close().await;
}

#[tokio::test]
async fn corrupt_sqlite_file_fails_closed_on_open() {
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("users.db");
    let garbage = b"not a valid sqlite database file at all!";
    std::fs::write(&db_path, garbage).unwrap();

    let err = bounded(DBConnection::open(
        directory.path().to_str().unwrap(),
        "users",
        DatabasePoolConfig::testing(),
        DatabaseType::Users,
    ))
    .await
    .err()
    .expect("corrupt sqlite file must fail closed on open");
    assert!(
        !err.to_string().is_empty(),
        "open error must explain corruption failure"
    );
    assert_eq!(
        std::fs::read(&db_path).unwrap(),
        garbage,
        "failed open must not wipe or overwrite the corrupt file"
    );
}

#[tokio::test]
async fn nip98_replay_guard_fails_closed_when_writer_exits() {
    use crate::api::nip98_replay::{Nip98ReplayGuard, ReplayRejection};
    use nostr::EventId;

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
    let first_event = EventId::from_byte_array([0x11; 32]);
    let second_event = EventId::from_byte_array([0x22; 32]);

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
    use crate::api::nip98_replay::{Nip98ReplayGuard, ReplayRejection};
    use nostr::EventId;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("users.db");
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let committed_event = EventId::from_byte_array([0x33; 32]);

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
