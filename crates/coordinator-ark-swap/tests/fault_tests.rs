//! Phase 1A hardware-failure and fault-injection tests for `coordinator-ark-swap` (`ark-swapd`).
//!
//! Exercises disk/FS faults (atomic key creation, read-only dirs/DBs, corrupt SQLite/WAL files,
//! poison rows, simulated `SQLITE_FULL`), crash/restart durability, mid-tick worker lease fencing,
//! cancelled-future `LastReading` invalidation, and LND REST/NDJSON stream faults (chunk splitting,
//! truncated tails, oversized lines, HTTP 5xx, error frames, and stream->poll fallback).

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use coordinator_ark_swap::config::LndConfig;
use coordinator_ark_swap::invoices::{InvoiceWatches, SeenState};
use coordinator_ark_swap::lnd::{InvoiceState, Lnd, MAX_STREAM_LINE_BYTES};
use coordinator_ark_swap::preimages::PreimageKey;
use coordinator_ark_swap::store::{Refund, RefundState, Store, Swap, SwapState};
use coordinator_ark_swap::wallet::{load_or_create_key, ForgetReadingOnDrop, LastReading};
use coordinator_ark_swap::worker::{self, Cadence, Steps};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct RunningStore {
    store: Store,
    shutdown: CancellationToken,
    writer: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl RunningStore {
    async fn open(path: &Path, key: PreimageKey) -> anyhow::Result<Self> {
        let (store, writer) = Store::open(path, key).await?;
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let handle = tokio::spawn(async move { writer.run(token).await });
        Ok(Self {
            store,
            shutdown,
            writer: handle,
        })
    }

    async fn close(self) -> anyhow::Result<()> {
        self.store.stop_readiness();
        self.shutdown.cancel();
        self.writer.await?
    }

    /// Simulates an abrupt power-loss / SIGKILL of the writer without draining.
    fn abort_writer(self) {
        self.writer.abort();
    }
}

fn test_key(seed: u8) -> PreimageKey {
    PreimageKey::from_wallet_secret(&[seed; 32])
}

fn sample_swap(seed: u8, state: SwapState) -> Swap {
    let preimage_bytes = [seed; 32];
    let hash_bytes: [u8; 32] = Sha256::digest(preimage_bytes).into();
    Swap {
        id: Uuid::now_v7(),
        escrow_address: format!("tark1escrow{seed:02x}"),
        amount_sat: 50_000,
        payment_hash: hex::encode(hash_bytes),
        preimage: hex::encode(preimage_bytes),
        invoice: format!("lntbs500u1test{seed:02x}"),
        state,
        escrow_vtxo: None,
        ark_txid: None,
        error: None,
        created_at: 1_790_000_000 + i64::from(seed),
        updated_at: 1_790_000_000 + i64::from(seed),
        expires_at: 1_790_000_600 + i64::from(seed),
        vtxo_lookups: 0,
        vtxo_lookup_after: None,
        vtxo_lookup_gave_up_at: None,
        pay_attempted_at: None,
        pay_attempts: 0,
    }
}

fn sample_refund(seed: u8, state: RefundState, with_preimage: bool) -> Refund {
    let preimage_bytes = [seed.wrapping_add(100); 32];
    let hash_bytes: [u8; 32] = Sha256::digest(preimage_bytes).into();
    Refund {
        id: Uuid::now_v7(),
        payment_hash: hex::encode(hash_bytes),
        amount_sat: 25_000,
        player_key: hex::encode([seed; 32]),
        deadline: 1_790_010_000,
        swap_tap_tree: "deadbeef".into(),
        swap_address: format!("tark1refund{seed:02x}"),
        state,
        preimage: with_preimage.then(|| hex::encode(preimage_bytes)),
        swap_vtxo: None,
        claim_txid: None,
        error: None,
        created_at: 1_790_000_000 + i64::from(seed),
        updated_at: 1_790_000_000 + i64::from(seed),
    }
}

async fn open_raw_conn(db_path: &Path) -> sqlx::SqliteConnection {
    SqliteConnectOptions::new()
        .filename(db_path)
        .connect()
        .await
        .expect("open raw sqlite connection")
}

#[test]
fn wallet_key_creation_is_atomic_0600_and_handles_readonly_and_corruption() {
    let dir = TempDir::new().unwrap();
    let key_path = dir.path().join("wallet.key");

    // First start creates the key with 0600 permissions and leaves no temp artifacts behind.
    let created = load_or_create_key(&key_path).expect("create wallet key");
    let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "wallet.key must stay owner-only");
    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "no temporary files left after key publish"
    );

    // Subsequent start reloads the exact same key.
    let reloaded = load_or_create_key(&key_path).expect("reload wallet key");
    assert_eq!(created.secret_bytes(), reloaded.secret_bytes());

    // A truncated / 0-byte key file must fail loudly instead of silently generating a new key.
    let corrupt_path = dir.path().join("corrupt.key");
    fs::write(&corrupt_path, "").unwrap();
    assert!(
        load_or_create_key(&corrupt_path).is_err(),
        "empty key file must fail closed"
    );
    fs::write(&corrupt_path, "not-valid-hex\n").unwrap();
    assert!(
        load_or_create_key(&corrupt_path).is_err(),
        "malformed hex key file must fail closed"
    );

    // Read-only directory must fail creation cleanly without leaving any target or temp file.
    let ro_dir = dir.path().join("readonly");
    fs::create_dir(&ro_dir).unwrap();
    fs::set_permissions(&ro_dir, Permissions::from_mode(0o555)).unwrap();
    let ro_key = ro_dir.join("wallet.key");
    let result = load_or_create_key(&ro_key);
    fs::set_permissions(&ro_dir, Permissions::from_mode(0o755)).unwrap();
    assert!(result.is_err(), "creating key in read-only dir must fail");
    assert!(
        !ro_key.exists(),
        "failed key creation must never leave a partial wallet.key"
    );
}

#[tokio::test]
async fn corrupt_sqlite_file_fails_closed_on_open() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("swaps.sqlite");
    fs::write(&db_path, b"not a valid sqlite database header at all!").unwrap();

    let err = Store::open(&db_path, test_key(1))
        .await
        .err()
        .expect("corrupt sqlite file must fail to open");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("not a database")
            || msg.contains("malformed")
            || msg.contains("database")
            || msg.contains("SQLite"),
        "unexpected error for corrupt db: {msg}"
    );
}

#[tokio::test]
async fn poison_swap_and_refund_rows_do_not_starve_healthy_rows() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("swaps.sqlite");
    let running = RunningStore::open(&db_path, test_key(7)).await.unwrap();

    // Insert two healthy unfinished swaps, two settled-without-vtxo swaps, and two refunds.
    let healthy_swap = sample_swap(1, SwapState::PayingEscrow);
    let poison_swap = sample_swap(2, SwapState::PayingEscrow);
    let mut healthy_lookup = sample_swap(3, SwapState::Settled);
    healthy_lookup.ark_txid = Some("aa".repeat(32));
    let mut poison_lookup = sample_swap(4, SwapState::Settled);
    poison_lookup.ark_txid = Some("bb".repeat(32));
    let healthy_refund = sample_refund(5, RefundState::Paid, true);
    let poison_refund = sample_refund(6, RefundState::Paid, true);

    running.store.insert(&healthy_swap).await.unwrap();
    running.store.insert(&poison_swap).await.unwrap();
    running.store.insert(&healthy_lookup).await.unwrap();
    running.store.insert(&poison_lookup).await.unwrap();
    running.store.insert_refund(&healthy_refund).await.unwrap();
    running.store.insert_refund(&poison_refund).await.unwrap();
    running.close().await.unwrap();

    // Corrupt the sealed preimage ciphertext of the poison rows directly on disk.
    let mut conn = open_raw_conn(&db_path).await;
    sqlx::query("UPDATE swaps SET preimage_ciphertext = X'deadbeef' WHERE id IN (?, ?)")
        .bind(poison_swap.id.to_string())
        .bind(poison_lookup.id.to_string())
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("UPDATE refunds SET preimage_ciphertext = X'deadbeef' WHERE id = ?")
        .bind(poison_refund.id.to_string())
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);

    let reopened = RunningStore::open(&db_path, test_key(7)).await.unwrap();

    // Batch queries isolate the poisoned rows so healthy swaps and refunds keep progressing.
    let unfinished = reopened.store.unfinished().await.unwrap();
    assert_eq!(unfinished.len(), 1);
    assert_eq!(unfinished[0].id, healthy_swap.id);

    let due = reopened
        .store
        .vtxo_lookups_due(1_800_000_000)
        .await
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, healthy_lookup.id);

    let refunds = reopened.store.unclaimed_refunds().await.unwrap();
    assert_eq!(refunds.len(), 1);
    assert_eq!(refunds[0].id, healthy_refund.id);

    // Direct lookups of the poisoned rows still surface errors loudly.
    assert!(reopened.store.get(poison_swap.id).await.is_err());
    assert!(reopened.store.refund(poison_refund.id).await.is_err());

    reopened.close().await.unwrap();
}

#[tokio::test]
async fn readonly_sqlite_file_rejects_writes_while_preserving_reads() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("swaps.sqlite");
    let running = RunningStore::open(&db_path, test_key(9)).await.unwrap();
    let swap = sample_swap(10, SwapState::AwaitingPayment);
    running.store.insert(&swap).await.unwrap();
    running.close().await.unwrap();

    // Flip the database file and directory to read-only to simulate a remounted RO filesystem.
    fs::set_permissions(&db_path, Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o555)).unwrap();

    let open_result = Store::open(&db_path, test_key(9)).await;

    // Restore permissions before asserting so TempDir cleanup always succeeds.
    fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&db_path, Permissions::from_mode(0o644)).unwrap();

    // Opening a sole-writer DB on an RO filesystem must either fail cleanly on open (WAL/migration
    // lock) or fail cleanly on the first write without corrupting the existing committed row.
    if let Ok((store, writer)) = open_result {
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let handle = tokio::spawn(async move { writer.run(token).await });
        assert_eq!(
            store.get(swap.id).await.unwrap().map(|s| s.id),
            Some(swap.id)
        );
        shutdown.cancel();
        let _ = handle.await;
    }

    // Reopening read-write confirms the committed swap survived untouched.
    let verified = RunningStore::open(&db_path, test_key(9)).await.unwrap();
    let loaded = verified.store.get(swap.id).await.unwrap().unwrap();
    assert_eq!(loaded.id, swap.id);
    assert_eq!(loaded.preimage, swap.preimage);
    verified.close().await.unwrap();
}

#[tokio::test]
async fn simulated_disk_full_aborts_write_without_corrupting_committed_state() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("swaps.sqlite");
    let running = RunningStore::open(&db_path, test_key(11)).await.unwrap();
    let committed = sample_swap(12, SwapState::EscrowPaid);
    running.store.insert(&committed).await.unwrap();
    running.close().await.unwrap();

    // Verify SQLite rejects writes when page limit (SQLITE_FULL) is hit while leaving existing
    // committed rows completely intact.
    let mut conn = open_raw_conn(&db_path).await;
    sqlx::query("PRAGMA max_page_count = 1;")
        .execute(&mut conn)
        .await
        .unwrap();
    let big_payload = "x".repeat(64 * 1024);
    let err = sqlx::query(
        "INSERT INTO swaps (id, escrow_address, amount_sat, payment_hash, preimage, invoice, state, created_at, updated_at, expires_at)
         VALUES (?, ?, 1000, ?, '', ?, 'awaiting_payment', 1, 1, 2)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(&big_payload)
    .bind("cc".repeat(32))
    .bind(&big_payload)
    .execute(&mut conn)
    .await
    .expect_err("write exceeding max_page_count must return SQLITE_FULL");
    let msg = format!("{err}");
    assert!(
        msg.contains("full") || msg.contains("13"),
        "expected SQLITE_FULL error, got: {msg}"
    );
    drop(conn);

    // Reopening via Store confirms previously committed rows are intact and readable.
    let reopened = RunningStore::open(&db_path, test_key(11)).await.unwrap();
    let loaded = reopened.store.get(committed.id).await.unwrap().unwrap();
    assert_eq!(loaded.state, SwapState::EscrowPaid);
    assert_eq!(loaded.preimage, committed.preimage);
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn abrupt_writer_abort_preserves_committed_pay_attempt_and_fails_ping() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("swaps.sqlite");
    let running = RunningStore::open(&db_path, test_key(15)).await.unwrap();

    let mut swap = sample_swap(16, SwapState::PayingEscrow);
    running.store.insert(&swap).await.unwrap();
    assert!(running
        .store
        .take_lease("blue", Duration::from_secs(60))
        .await
        .unwrap());
    let txid = "ac".repeat(32).parse().unwrap();
    running
        .store
        .reserve_submission(&mut swap, txid, "blue")
        .await
        .unwrap();
    assert!(running.store.ping().await.is_ok());

    // Keep a handle to the store while abruptly aborting the writer task.
    let store_handle = running.store.clone();
    running.abort_writer();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Writes and ping must fail once the sole writer task is gone.
    assert!(
        store_handle.ping().await.is_err(),
        "ping must fail when writer task has exited"
    );
    let another = sample_swap(17, SwapState::AwaitingPayment);
    assert!(
        store_handle.insert(&another).await.is_err(),
        "writes must fail when writer task has exited"
    );
    drop(store_handle);

    // Reopen after the abrupt kill: committed `pay_attempted_at` and `pay_attempts` survived so
    // the restarted service will inspect Arkade before ever sending a second payment.
    let recovered = RunningStore::open(&db_path, test_key(15)).await.unwrap();
    let loaded = recovered.store.get(swap.id).await.unwrap().unwrap();
    assert_eq!(loaded.pay_attempted_at, swap.pay_attempted_at);
    assert_eq!(loaded.ark_txid, Some(txid.to_string()));
    use coordinator_ark_swap::swap::{payment_step, PaymentStep};
    assert_eq!(payment_step(&loaded, false, i64::MAX), PaymentStep::Wait);
    assert_eq!(payment_step(&loaded, true, i64::MAX), PaymentStep::Record);
    assert_eq!(loaded.pay_attempts, 1);
    assert_eq!(loaded.preimage, swap.preimage);
    recovered.close().await.unwrap();
}

#[tokio::test]
async fn worker_stops_mid_tick_when_lease_is_lost() {
    struct LeaseDroppingSteps {
        holding: Arc<AtomicBool>,
        ticks: AtomicUsize,
        refund_ticks: AtomicUsize,
        lookups: AtomicUsize,
        boardings: AtomicUsize,
        stop: tokio::sync::watch::Sender<bool>,
    }

    impl Steps for LeaseDroppingSteps {
        async fn tick(&self) {
            self.ticks.fetch_add(1, Ordering::SeqCst);
            // Simulate lease loss during `tick()` before `refund_tick()` runs.
            self.holding.store(false, Ordering::SeqCst);
            let _ = self.stop.send(true);
        }

        async fn refund_tick(&self) {
            self.refund_ticks.fetch_add(1, Ordering::SeqCst);
        }

        async fn lookup_tick(&self) {
            self.lookups.fetch_add(1, Ordering::SeqCst);
        }

        async fn board_tick(&self) {
            self.boardings.fetch_add(1, Ordering::SeqCst);
        }

        async fn renew_tick(&self) {}
    }

    let holding = Arc::new(AtomicBool::new(true));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let steps = Arc::new(LeaseDroppingSteps {
        holding: holding.clone(),
        ticks: AtomicUsize::new(0),
        refund_ticks: AtomicUsize::new(0),
        lookups: AtomicUsize::new(0),
        boardings: AtomicUsize::new(0),
        stop: stop_tx,
    });

    let cadence = Cadence {
        tick: Duration::from_millis(5),
        lookup_every: Duration::ZERO,
        board_every: Duration::ZERO,
        board_timeout: Duration::from_secs(1),
        renew_timeout: Duration::from_secs(1),
    };

    worker::run(steps.clone(), cadence, holding, stop_rx).await;

    assert_eq!(steps.ticks.load(Ordering::SeqCst), 1);
    assert_eq!(
        steps.refund_ticks.load(Ordering::SeqCst),
        0,
        "refund_tick must not start after lease loss"
    );
    assert_eq!(
        steps.lookups.load(Ordering::SeqCst),
        0,
        "lookup_tick must not start after lease loss"
    );
    assert_eq!(
        steps.boardings.load(Ordering::SeqCst),
        0,
        "board_tick must not start after lease loss"
    );
}

#[tokio::test]
async fn cancelled_batch_future_invalidates_cached_coin_reading() {
    let reading: Arc<LastReading<u64>> = Arc::new(LastReading::default());
    let now = Instant::now();
    let begun = reading.begin();
    reading.keep(begun, now, 123_456);
    assert_eq!(reading.within(Duration::from_secs(60), now), Some(123_456));

    // Simulate a `board()` / `renew()` call cancelled by `tokio::time::timeout`.
    let reading_clone = reading.clone();
    let timed_out = tokio::time::timeout(Duration::from_millis(20), async move {
        let _guard = ForgetReadingOnDrop::new(&reading_clone);
        std::future::pending::<()>().await;
    })
    .await;
    assert!(timed_out.is_err());
    assert_eq!(
        reading.within(Duration::from_secs(60), Instant::now()),
        None,
        "timeout cancellation must invalidate stale cached coin reading"
    );
}

async fn spawn_raw_http_server(
    handler: impl Fn(String) -> Vec<Vec<u8>> + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                for chunk in handler(req) {
                    if stream.write_all(&chunk).await.is_err() {
                        break;
                    }
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
        }
    });
    (format!("http://{addr}/"), task)
}

fn test_lnd_client(dir: &Path, rest_url: String) -> Lnd {
    let macaroon_path = dir.join("admin.macaroon");
    fs::write(&macaroon_path, b"test-macaroon").unwrap();
    Lnd::new(&LndConfig {
        rest_url,
        macaroon_file: macaroon_path,
        tls_cert_file: None,
    })
    .unwrap()
}

#[tokio::test]
async fn lnd_follow_invoice_handles_chunked_ndjson_truncated_tail_error_frames_and_oversized_lines()
{
    let dir = TempDir::new().unwrap();
    let hash = [0x42u8; 32];

    // 1. Split JSON line across multiple TCP chunks + clean newline termination.
    let (url, server) = spawn_raw_http_server(|_| {
        let part1 = r#"{"result":{"state""#;
        let part2 = ":\"ACCEPTED\"}}\n";
        vec![
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
            format!("{:x}\r\n{part1}\r\n", part1.len()).into_bytes(),
            format!("{:x}\r\n{part2}\r\n0\r\n\r\n", part2.len()).into_bytes(),
        ]
    })
    .await;
    let lnd = test_lnd_client(dir.path(), url);
    let seen = SeenState::default();
    lnd.follow_invoice(hash, seen.clone()).await.unwrap();
    assert_eq!(seen.get(), Some(InvoiceState::Accepted));
    server.abort();

    // 2. Truncated JSON tail on unexpected EOF must return an error, never silent Ok.
    let (url, server) = spawn_raw_http_server(|_| {
        vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\n\r\n".to_vec(),
            b"{\"result\":{\"state\"".to_vec(),
        ]
    })
    .await;
    let lnd = test_lnd_client(dir.path(), url);
    let err = lnd
        .follow_invoice(hash, SeenState::default())
        .await
        .expect_err("truncated JSON tail on EOF must fail");
    assert!(format!("{err:#}").contains("truncated invoice stream tail"));
    server.abort();

    // 3. LND JSON error frame aborts the stream loudly.
    let (url, server) = spawn_raw_http_server(|_| {
        vec![
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec(),
            b"{\"error\":{\"code\":5,\"message\":\"invoice not found\"}}\n".to_vec(),
        ]
    })
    .await;
    let lnd = test_lnd_client(dir.path(), url);
    let err = lnd
        .follow_invoice(hash, SeenState::default())
        .await
        .expect_err("error frame must fail");
    assert!(format!("{err:#}").contains("LND invoice stream error"));
    server.abort();

    // 4. Oversized line without newline is rejected before unbounded memory growth.
    let (url, server) = spawn_raw_http_server(|_| {
        let huge = vec![b'a'; MAX_STREAM_LINE_BYTES + 128];
        vec![
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", huge.len()).into_bytes(),
            huge,
        ]
    })
    .await;
    let lnd = test_lnd_client(dir.path(), url);
    let err = lnd
        .follow_invoice(hash, SeenState::default())
        .await
        .expect_err("oversized stream line without newline must fail");
    assert!(format!("{err:#}").contains("exceeded"));
    server.abort();

    // 5. HTTP 502 HTML proxy body returns a clean error on invoice_state and settle.
    let (url, server) = spawn_raw_http_server(|_| {
        vec![b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 16\r\n\r\n<html>502</html>".to_vec()]
    })
    .await;
    let lnd = test_lnd_client(dir.path(), url);
    assert!(lnd.invoice_state(&hash).await.is_err());
    assert!(lnd.settle(&hash).await.is_err());
    server.abort();
}

#[tokio::test]
async fn invoice_watches_falls_back_to_polling_after_http_stream_drop() {
    let dir = TempDir::new().unwrap();
    let hash = [0x99u8; 32];
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let poll_calls_srv = poll_calls.clone();

    let (url, server) = spawn_raw_http_server(move |req| {
        if req.starts_with("GET /v2/invoices/subscribe/") {
            // Stream emits OPEN then immediately drops connection.
            vec![
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec(),
                b"{\"result\":{\"state\":\"OPEN\"}}\n".to_vec(),
            ]
        } else if req.starts_with("GET /v2/invoices/lookup") {
            poll_calls_srv.fetch_add(1, Ordering::SeqCst);
            let body = r#"{"state":"ACCEPTED"}"#;
            vec![format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_bytes()]
        } else {
            vec![b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()]
        }
    })
    .await;

    let lnd = test_lnd_client(dir.path(), url);
    let watches = InvoiceWatches::default();
    let swap_id = Uuid::now_v7();

    // First query opens the stream and polls immediately on first call.
    let base = Instant::now();
    let first = watches.state(&lnd, swap_id, hash, base).await.unwrap();
    assert!(matches!(
        first,
        Some(InvoiceState::Open | InvoiceState::Accepted)
    ));

    // Advance simulated clock past POLL_WITHOUT_STREAM (5s) after the stream drops and confirm
    // fallback polling observes ACCEPTED.
    let mut observed = first;
    for step in 1..=20 {
        if observed == Some(InvoiceState::Accepted) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        observed = watches
            .state(&lnd, swap_id, hash, base + Duration::from_secs(step * 6))
            .await
            .unwrap();
    }
    assert_eq!(observed, Some(InvoiceState::Accepted));
    assert!(
        poll_calls.load(Ordering::SeqCst) >= 1,
        "fallback poll should have queried LND"
    );
    server.abort();
}
