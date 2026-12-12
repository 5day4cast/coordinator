//! Phase 1B hardware-failure and fault-injection tests for `coordinator-payout-witness`.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;

use coordinator_escrow::payout_witness::{Claim, Reservation, WitnessError};
use coordinator_payout_witness::{initialize, initialize_empty, Ledger};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use tempfile::TempDir;
use uuid::Uuid;

fn sample_reservation(seed: u8, executing: bool) -> Reservation {
    Reservation {
        claim: Claim {
            session_id: Uuid::now_v7(),
            user_id: Uuid::now_v7(),
            claim_id: Uuid::now_v7(),
        },
        payment_hash: [seed; 32],
        executing,
    }
}

#[tokio::test]
async fn torn_inventory_fails_bootstrap_without_leaving_partial_database() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("witness.sqlite");
    let inventory_path = dir.path().join("inventory.jsonl");
    let ledger_id = Uuid::now_v7();
    let valid_header = serde_json::json!({
        "ledger_id": ledger_id,
        "complete_history_checkpoint": "genesis-checkpoint"
    });

    // Write valid header + truncated/corrupt JSONL reservation line.
    fs::write(
        &inventory_path,
        format!("{valid_header}\n{{\"claim\":{{\"session_id\":\"truncated\n"),
    )
    .unwrap();

    assert!(
        initialize(&db_path, &inventory_path).await.is_err(),
        "torn inventory must fail bootstrap"
    );
    assert!(
        !db_path.exists(),
        "failed bootstrap must not leave a half-initialized database file"
    );
    let leftover_tmp: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftover_tmp.is_empty(),
        "staging temp files must be cleaned up"
    );

    // Retrying with repaired inventory succeeds cleanly without manual cleanup.
    let res = sample_reservation(1, true);
    fs::write(
        &inventory_path,
        format!("{valid_header}\n{}\n", serde_json::to_string(&res).unwrap()),
    )
    .unwrap();
    let occ = initialize(&db_path, &inventory_path).await.unwrap();
    assert_eq!(occ.payment_hashes, 1);
    assert_eq!(occ.released_entries, 1);

    let ledger = Ledger::open(&db_path).await.unwrap();
    assert_eq!(ledger.id, ledger_id);
    ledger.close().await;
}

#[tokio::test]
async fn corrupt_database_file_fails_closed_on_open() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("witness.sqlite");
    fs::write(&db_path, b"corrupted witness storage bytes").unwrap();

    assert!(
        Ledger::open(&db_path).await.is_err(),
        "corrupt witness DB must fail closed"
    );
}

#[tokio::test]
async fn crash_restart_preserves_uniqueness_and_conflict_fencing() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("witness.sqlite");
    let ledger_id = initialize_empty(&db_path, true).await.unwrap();

    let first = sample_reservation(7, true);
    let ledger = Ledger::open(&db_path).await.unwrap();
    let occ = ledger.reserve(ledger_id, &first).await.unwrap();
    assert_eq!(occ.payment_hashes, 1);
    assert_eq!(occ.released_entries, 1);
    // Simulate abrupt drop without calling `close()`.
    drop(ledger);

    // Reopen and verify exact replay is idempotent while conflicting claims fail.
    let reopened = Ledger::open(&db_path).await.unwrap();
    let replayed = reopened.reserve(ledger_id, &first).await.unwrap();
    assert_eq!(replayed.payment_hashes, 1);
    assert_eq!(replayed.released_entries, 1);

    let mut conflicting_claim = first.clone();
    conflicting_claim.claim.claim_id = Uuid::now_v7();
    assert_eq!(
        reopened.reserve(ledger_id, &conflicting_claim).await,
        Err(WitnessError::Conflict)
    );

    let mut conflicting_hash = first.clone();
    conflicting_hash.payment_hash = [8; 32];
    conflicting_hash.claim.claim_id = Uuid::now_v7();
    assert_eq!(
        reopened.reserve(ledger_id, &conflicting_hash).await,
        Err(WitnessError::Conflict)
    );

    reopened.close().await;
}

#[tokio::test]
async fn readonly_witness_database_returns_unavailable_on_write_while_preserving_reads() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("witness.sqlite");
    let ledger_id = initialize_empty(&db_path, true).await.unwrap();
    let first = sample_reservation(3, false);

    let ledger = Ledger::open(&db_path).await.unwrap();
    ledger.reserve(ledger_id, &first).await.unwrap();
    ledger.close().await;

    // Make DB file and directory read-only to simulate a read-only remounted disk.
    fs::set_permissions(&db_path, Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o555)).unwrap();

    let open_res = Ledger::open(&db_path).await;
    if let Ok(ro_ledger) = open_res {
        assert_eq!(ro_ledger.occupancy().await.unwrap().payment_hashes, 1);
        let second = sample_reservation(4, false);
        assert_eq!(
            ro_ledger.reserve(ledger_id, &second).await,
            Err(WitnessError::Unavailable)
        );
        ro_ledger.close().await;
    }

    // Restore permissions and confirm prior reservation remained intact.
    fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&db_path, Permissions::from_mode(0o600)).unwrap();

    let verified = Ledger::open(&db_path).await.unwrap();
    assert_eq!(verified.occupancy().await.unwrap().payment_hashes, 1);
    verified.close().await;
}

#[tokio::test]
async fn sqlite_full_error_preserves_prior_reservations() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("witness.sqlite");
    let ledger_id = initialize_empty(&db_path, true).await.unwrap();
    let first = sample_reservation(20, true);

    let ledger = Ledger::open(&db_path).await.unwrap();
    ledger.reserve(ledger_id, &first).await.unwrap();
    ledger.close().await;

    // Directly trigger SQLITE_FULL via PRAGMA max_page_count = 1 and confirm code 13 surfaces
    // without corrupting existing witness rows.
    let mut conn = SqliteConnectOptions::new()
        .filename(&db_path)
        .connect()
        .await
        .unwrap();
    sqlx::query("PRAGMA max_page_count = 1;")
        .execute(&mut conn)
        .await
        .unwrap();
    let big_id = "z".repeat(32 * 1024);
    let err = sqlx::query(
        "INSERT INTO payment_hashes (payment_hash, session_id, user_id, claim_id) VALUES (?, ?, ?, ?)",
    )
    .bind([21u8; 32].as_slice())
    .bind(&big_id)
    .bind(&big_id)
    .bind(&big_id)
    .execute(&mut conn)
    .await
    .expect_err("write exceeding max_page_count must fail with SQLITE_FULL");
    assert_eq!(
        err.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("13")
    );
    drop(conn);

    let verified = Ledger::open(&db_path).await.unwrap();
    let occ = verified.occupancy().await.unwrap();
    assert_eq!(occ.payment_hashes, 1);
    assert_eq!(occ.released_entries, 1);
    verified.close().await;
}
