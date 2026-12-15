//! `ark-swapd`: swaps Lightning payments into Arkade escrow VTXOs.
//!
//! The coordinator asks for a swap into an entry's escrow address and shows the player its invoice.
//! This service holds the payment for seconds, pays the escrow from its own Ark wallet, then settles.
//! It needs no third-party swap provider. See `swap.rs` for the steps and `api.rs` for the routes.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;

use coordinator_ark_swap::config::Config;
use coordinator_ark_swap::lnd::Lnd;
use coordinator_ark_swap::preimages::PreimageKey;
use coordinator_ark_swap::store::Store;
use coordinator_ark_swap::swap::Swapper;
use coordinator_ark_swap::wallet::ArkWallet;
use coordinator_ark_swap::{api, request_context, wallet, worker};

#[derive(Parser)]
#[command(
    name = "ark-swapd",
    about = "Swap Lightning payments into Arkade escrow VTXOs"
)]
struct Cli {
    /// The TOML settings file.
    #[arg(long, env = "ARK_SWAPD_CONFIG")]
    config: PathBuf,
}

/// How often unfinished swaps advance. An HTLC is held for about this long before the escrow is paid.
const TICK: Duration = Duration::from_secs(1);
/// How often the wallet's holder boards what has confirmed at its boarding address, and renews
/// the VTXOs that are recoverable or close to expiry.
const BOARD_EVERY: Duration = Duration::from_secs(240);
/// How often settled swaps whose escrow VTXO is unknown are checked for lookups that are due.
/// Each swap waits out its own backoff; see `Swapper::lookup_tick`.
const LOOKUP_EVERY: Duration = Duration::from_secs(10);

/// How often preimages an older release stored only in plaintext are sealed, and how many rows
/// at a time. Every write seals its preimage, so this finds rows only after a rollback.
const SEAL_EVERY: Duration = Duration::from_secs(600);
const SEAL_BATCH: u32 = 100;

/// How long the worker lease outlives its holder. Another instance takes over a stopped one's
/// swaps after this, or at once when it shuts down cleanly.
const LEASE_TTL: Duration = Duration::from_secs(15);
const DATABASE_CLOSE_TIMEOUT: Duration = Duration::from_secs(15);

struct CancelOnDrop(tokio_util::sync::CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fern::Dispatch::new()
        .format(
            |out, message, record| match request_context::log_suffix(record.target()) {
                Some(rid) => out.finish(format_args!(
                    "{} {} {}: {} rid={}",
                    time::OffsetDateTime::now_utc(),
                    record.level(),
                    record.target(),
                    message,
                    rid
                )),
                None => out.finish(format_args!(
                    "{} {} {}: {}",
                    time::OffsetDateTime::now_utc(),
                    record.level(),
                    record.target(),
                    message
                )),
            },
        )
        .level(log::LevelFilter::Info)
        .chain(std::io::stdout())
        .apply()?;

    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("create {}", config.data_dir.display()))?;
    let token = config.api_token()?;
    let read_token = config.read_token()?;

    // Preimages are sealed under a key derived from the wallet key, which survives redeploys and
    // is already backed up with the wallet.
    let preimages = PreimageKey::from_wallet_secret(
        &wallet::load_or_create_key(&config.data_dir.join("wallet.key"))?.secret_bytes(),
    );
    let (store, db_writer) = Store::open(&config.data_dir.join("swaps.sqlite"), preimages).await?;
    let db_shutdown = tokio_util::sync::CancellationToken::new();
    let writer_exited = tokio_util::sync::CancellationToken::new();
    let mut writer_task = {
        let shutdown = db_shutdown.clone();
        let exited = writer_exited.clone();
        tokio::spawn(async move {
            let _guard = CancelOnDrop(exited);
            db_writer.run(shutdown).await
        })
    };

    let service_result = run_service(config, token, read_token, store.clone(), writer_exited).await;

    store.stop_readiness();
    db_shutdown.cancel();
    let writer_result = match tokio::time::timeout(DATABASE_CLOSE_TIMEOUT, &mut writer_task).await {
        Ok(Ok(result)) => result,
        Ok(Err(join_error)) => {
            Err(anyhow::Error::new(join_error).context("database writer task panicked"))
        }
        Err(_) => {
            writer_task.abort();
            Err(anyhow::anyhow!(
                "database writer did not drain before shutdown timeout"
            ))
        }
    };
    match (service_result, writer_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(service_error), Err(writer_error)) => {
            log::error!("database writer shutdown also failed: {writer_error:#}");
            Err(service_error)
        }
    }
}

async fn run_service(
    config: Config,
    token: String,
    read_token: Option<String>,
    store: Store,
    writer_exited: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    ark_grpc::set_vtxo_request_budget(&config.ark_server_url, Arc::new(store.clone())).await;

    // Two instances can share the database during a blue/green deploy. Only the lease holder
    // advances swaps and moves the wallet's coins; both serve the API.
    let holder = format!("ark-swapd-{}", uuid::Uuid::now_v7());
    let holding = Arc::new(AtomicBool::new(false));

    let swapper = Arc::new(Swapper {
        store: store.clone(),
        lnd: Lnd::new(&config.lnd)?,
        wallet: ArkWallet::open(&config).await?,
        invoice_expiry_secs: config.invoice_expiry_secs,
        invoice_cltv_expiry: config.invoice_cltv_expiry,
        invoices: Default::default(),
        errors: Default::default(),
        refund_turn: Default::default(),
        claim_lookups: Default::default(),
        renewed: Default::default(),
        holder: holder.clone(),
        holding: holding.clone(),
    });
    // A restart must not reset an exhausted quota or crash-loop until it refills.
    // Coin selection still requires a fresh successful read before spending.
    match swapper.wallet.view().await {
        Ok(view) => log::info!(
            "Ark wallet {} holds {} sat confirmed and {} sat preconfirmed, {} sat of it too close to \
             expiry to pay an escrow, and {} sat recoverable; {} sat await boarding at {}",
            view.ark_address,
            view.confirmed_sat,
            view.pre_confirmed_sat,
            view.expiring_sat,
            view.recoverable_sat,
            view.boarding_sat,
            view.boarding_address
        ),
        Err(error) => log::warn!("initial wallet reading deferred: {error:#}"),
    }

    let listener = tokio::net::TcpListener::bind(config.listen).await?;

    let (stop, stopped) = tokio::sync::watch::channel(false);

    // A busy indexer must not delay startup or use the quota reserved for payments.
    let inventory_task = {
        let swapper = swapper.clone();
        let mut stopped = stopped.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = stopped.changed() => {}
                _ = report_pending_inputs(|| swapper.wallet.pending_inputs()) => {}
            }
        })
    };

    // Keep reporting stuck submissions even if SubmitTx hangs, the worker
    // restarts, or indexer reads are unavailable. No Ark requests are needed.
    let submission_watch = {
        let store = store.clone();
        let mut stopped = stopped.clone();
        tokio::spawn(async move {
            loop {
                let cutoff = coordinator_ark_swap::swap::unix_now() - 60;
                match store.unresolved_submissions(cutoff).await {
                    Ok(0) => {}
                    Ok(count) => {
                        log::error!(target: "ark_escrow_submission", "unresolved: {count} awaiting reconciliation for at least 60 seconds")
                    }
                    Err(error) => log::warn!("cannot check unresolved Ark submissions: {error}"),
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    _ = stopped.changed() => break,
                }
            }
        })
    };

    let recovery_task = {
        let swapper = swapper.clone();
        let stopped = stopped.clone();
        tokio::spawn(async move {
            if let Some(plan) = config.signet_recovery {
                plan.run(&swapper, &config.data_dir, stopped).await;
            }
        })
    };

    let seal_task = {
        let store = swapper.store.clone();
        let mut stopped = stopped.clone();
        tokio::spawn(async move {
            loop {
                match store.seal_plaintext_preimages(SEAL_BATCH).await {
                    Ok(0) => {}
                    Ok(sealed) => log::info!("sealed {sealed} stored preimages"),
                    Err(error) => log::warn!("cannot seal stored preimages: {error:#}"),
                }
                tokio::select! {
                    _ = tokio::time::sleep(SEAL_EVERY) => {}
                    _ = stopped.changed() => break,
                }
            }
        })
    };

    // The lease is renewed apart from the work, so a slow tick or HTTP board cannot let it
    // lapse. It is released ONLY after BOTH `axum::serve` drains active HTTP handlers
    // (including `POST /v1/wallet/board`) AND `worker_task` finishes its last tick/boarding.
    let (lease_stop, lease_stopped) = tokio::sync::watch::channel(false);
    let lease_task = {
        let swapper = swapper.clone();
        let holder = holder.clone();
        let holding = holding.clone();
        tokio::spawn(async move {
            swapper
                .store
                .keep_lease(&holder, LEASE_TTL, TICK, &holding, lease_stopped)
                .await
        })
    };

    let session = swapper.wallet.session_duration();
    let cadence = worker::Cadence {
        tick: TICK,
        lookup_every: LOOKUP_EVERY,
        board_every: BOARD_EVERY,
        // ark-client gives up on a batch only when no event comes for two sessions and half a
        // minute (see `wallet::ArkWallet::open`); these bound the whole boarding or renewal.
        board_timeout: worker::board_timeout(session),
        renew_timeout: worker::renew_timeout(session),
    };
    let worker_task = {
        let stopped = stopped.clone();
        let swapper = swapper.clone();
        tokio::spawn(async move {
            worker::run(swapper, cadence, holding, stopped).await;
        })
    };

    log::info!("listening on {} as {holder}", config.listen);
    // The peer address goes into each request's log line (request_context.rs).
    let shutdown_stop = stop.clone();
    let shutdown_store = store.clone();
    let server_result = axum::serve(
        listener,
        api::router(swapper, token, read_token, holder)
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = terminate.recv() => {
                log::info!("stopping: finishing the current swap tick, then handing over");
            }
            _ = tokio::signal::ctrl_c() => {
                log::info!("stopping: finishing the current swap tick, then handing over");
            }
            _ = writer_exited.cancelled() => {
                log::error!("database writer exited unexpectedly; shutting down");
            }
        }
        shutdown_store.stop_readiness();
        let _ = shutdown_stop.send(true);
    })
    .await;

    store.stop_readiness();
    let _ = stop.send(true);

    let mut first_error: Option<anyhow::Error> = server_result.err().map(anyhow::Error::from);
    // Drain the worker (and any active HTTP handlers have already drained once `axum::serve`
    // returned above) BEFORE releasing the SQLite worker lease.
    if let Err(error) = worker_task.await {
        let error = anyhow::Error::new(error).context("worker task failed");
        if first_error.is_none() {
            first_error = Some(error);
        } else {
            log::error!("{error:#}");
        }
    }
    // Let an in-flight checkpoint finish before handing the lease to another slot.
    let recovery = recovery_task.await;
    let _ = lease_stop.send(true);
    for (name, result) in [
        ("recovery", recovery),
        ("lease", lease_task.await),
        ("seal", seal_task.await),
        ("inventory", inventory_task.await),
        ("submission watch", submission_watch.await),
    ] {
        if let Err(error) = result {
            let error = anyhow::Error::new(error).context(format!("{name} task failed"));
            if first_error.is_none() {
                first_error = Some(error);
            } else {
                log::error!("{error:#}");
            }
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Report one complete snapshot. A service restart preserves the shared request budget,
/// so wait a full window before each retry. Never run this loop around a wallet spend.
async fn report_pending_inputs<F, Fut>(mut read: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(usize, u64)>>,
{
    use coordinator_ark_swap::indexer_budget::WINDOW_MS;
    for attempt in 1..=6 {
        if attempt > 1 {
            tokio::time::sleep(Duration::from_millis(WINDOW_MS as u64)).await;
        }
        match tokio::time::timeout(Duration::from_secs(3), read()).await {
            Ok(Ok((count, sats))) => {
                log::info!("Ark wallet pending inputs: {count} totaling {sats} sat");
                return;
            }
            Ok(Err(error)) => log::warn!(
                "pending Ark input inventory unavailable on attempt {attempt}: {error:#}"
            ),
            Err(_) => log::warn!("pending Ark input inventory timed out on attempt {attempt}"),
        }
    }
    log::warn!("pending Ark input inventory remains unknown after six attempts");
}

#[cfg(test)]
mod tests {
    use super::*;
    use coordinator_ark_swap::indexer_budget::WINDOW_MS;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn deferred_inventory_waits_a_window_and_stops_on_success() {
        let mut attempts = Vec::new();
        report_pending_inputs(|| {
            attempts.push(Instant::now());
            std::future::ready(if attempts.len() == 1 {
                Err(anyhow::anyhow!("background quota exhausted"))
            } else {
                Ok((0, 0))
            })
        })
        .await;
        assert_eq!(attempts.len(), 2);
        assert_eq!(
            attempts[1] - attempts[0],
            Duration::from_millis(WINDOW_MS as u64)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hung_inventory_exhausts_a_bounded_number_of_attempts() {
        let mut attempts = 0;
        let start = Instant::now();
        report_pending_inputs(|| {
            attempts += 1;
            std::future::pending()
        })
        .await;
        assert_eq!(attempts, 6);
        assert_eq!(
            start.elapsed(),
            5 * Duration::from_millis(WINDOW_MS as u64) + Duration::from_secs(18)
        );
    }
}
