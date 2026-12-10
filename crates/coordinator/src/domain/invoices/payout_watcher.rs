use log::{debug, error, info, warn};
use std::{future::Future, sync::Arc, time::Duration};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use super::SubscriptionHealth;
use crate::{
    domain::{
        competitions::{payout_resend_delay_secs, EntryPayout, PayoutError},
        CompetitionStore, Coordinator, PaymentStatus,
    },
    infra::{
        bitcoin::{Bitcoin, PayoutOutputStatus},
        db::DatabaseWriteError,
        lightning::{
            classify_payment_failure, extract_payment_hash_from_invoice, invoice_is_expired,
            invoice_payee_node_id, payout_cltv_limit, payout_htlc_expiry_height, Ln,
            PaymentDeadline, PaymentNotFound,
        },
    },
    metrics::{record_payment_persist_failure, record_payout_send_failure},
};
use lightning_invoice::Bolt11Invoice;

pub struct PayoutWatcher {
    competition_store: Arc<CompetitionStore>,
    ln: Arc<dyn Ln>,
    bitcoin: Arc<dyn Bitcoin>,
    leases: Arc<crate::domain::WorkerLeases>,
    /// Between sweeps while the payment subscription is down.
    sync_interval: Duration,
    /// Between sweeps while the payment subscription is up.
    subscribed_interval: Duration,
    subscription: Arc<SubscriptionHealth>,
    cancel_token: CancellationToken,
}

impl PayoutWatcher {
    pub fn new(
        coordinator: Arc<Coordinator>,
        ln: Arc<dyn Ln>,
        cancel_token: CancellationToken,
        sync_interval: Duration,
    ) -> Self {
        Self {
            competition_store: coordinator.competition_store.clone(),
            bitcoin: coordinator.bitcoin.clone(),
            leases: coordinator.worker_leases().clone(),
            ln,
            sync_interval,
            subscribed_interval: sync_interval,
            subscription: Arc::new(SubscriptionHealth::new("Payment")),
            cancel_token,
        }
    }

    /// Sweep only every `subscribed_interval` while `subscription` is up.
    pub fn with_subscription(
        mut self,
        subscription: Arc<SubscriptionHealth>,
        subscribed_interval: Duration,
    ) -> Self {
        self.subscription = subscription;
        self.subscribed_interval = subscribed_interval;
        self
    }

    pub async fn watch(&self) -> Result<(), anyhow::Error> {
        info!("Starting Payout watcher");

        loop {
            if self.cancel_token.is_cancelled() {
                info!("Payout watcher received cancellation");
                break;
            }

            // Payments to winners run in one coordinator at a time.
            tokio::select! {
                result = self
                    .leases
                    .tick("payout-watcher", self.handle_pending_payouts()) => match result {
                    Some(Ok(_)) => debug!("Payout handling completed successfully"),
                    Some(Err(e)) => error!("Payout handling error: {}", e),
                    None => debug!("Another coordinator watches payouts"),
                },
                _ = self.cancel_token.cancelled() => break,
            }

            // The sweep also reconciles events the subscription missed.
            tokio::select! {
                _ = self.subscription.wait(self.sync_interval, self.subscribed_interval) => continue,
                _ = self.cancel_token.cancelled() => {
                    info!("Payout watcher cancelled during sleep");
                    break;
                }
            }
        }

        self.leases.release("payout-watcher").await;
        Ok(())
    }

    async fn send_eligibility(
        &self,
        payout: &EntryPayout,
        invoice: &Bolt11Invoice,
    ) -> Result<SendEligibility, anyhow::Error> {
        send_eligibility(
            &self.competition_store,
            self.bitcoin.as_ref(),
            payout.entry_id,
            payout.payout_amount_sats,
            invoice,
        )
        .await
    }

    /// Whether the payout's entry is held after a restore (`restore_reconcile.rs`): LND made a
    /// payment the database does not know, for an amount this entry could be owed, so nothing is
    /// sent until an operator releases it.
    async fn held(&self, payout: &EntryPayout) -> Result<bool, anyhow::Error> {
        let held = self.competition_store.payout_held(payout.entry_id).await?;
        if held {
            debug!(
                "Payout {} waits: the Lightning payout of entry {} is held for an operator",
                payout.id, payout.entry_id
            );
        }
        Ok(held)
    }

    /// Ask LND to pay the payout's invoice before `deadline`. Every send of a payout uses the
    /// invoice it was stored with, so LND sees one payment hash however often it is sent.
    async fn send(
        &self,
        payout: &EntryPayout,
        invoice: &Bolt11Invoice,
        deadline: PaymentDeadline,
        attempt: u32,
    ) -> Result<(), anyhow::Error> {
        info!(
            "Sending payout {} ({}), attempt {}",
            payout.id,
            send_fields(payout, Some(invoice), Some(deadline)),
            attempt
        );
        self.ln
            .send_payment_before_height(
                payout.payout_payment_request.clone(),
                payout.payout_amount_sats,
                60,
                1000,
                deadline,
            )
            .await
    }

    /// LND reports the payment failed, so no attempt for its hash is live. A failure that can
    /// pass keeps the payout pending, and its invoice is sent again when its retry time
    /// comes. The payout fails only on a conclusive reason, or once the invoice has expired
    /// or the Lightning window has closed.
    async fn handle_failed_payment(
        &self,
        payout: &EntryPayout,
        reason: &str,
    ) -> Result<(), anyhow::Error> {
        let store = &self.competition_store;
        if record_payment_failure(store, self.bitcoin.as_ref(), payout, reason).await?
            == FailedPayment::Failed
        {
            return Ok(());
        }
        let invoice = payout
            .payout_payment_request
            .parse::<Bolt11Invoice>()
            .map_err(|error| anyhow::anyhow!("Invalid stored payout invoice: {error}"))?;
        if invoice_is_expired(&invoice) || !store.payout_send_allowed(payout.id).await? {
            if store
                .mark_payout_failed(
                    payout.id,
                    OffsetDateTime::now_utc(),
                    PayoutError::FailedToPayOut(format!(
                        "Invoice expired or on-chain settlement began before a payment succeeded; last failure: {reason}"
                    )),
                )
                .await?
            {
                info!(
                    "Payout {} will be resolved via onchain sellback or reclaim transaction for entry {}",
                    payout.id, payout.entry_id
                );
            }
            return Ok(());
        }
        let Some(state) = store.payout_send_state(payout.id).await? else {
            return Ok(());
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        if state.next_send_at.is_none_or(|at| at > now) {
            return Ok(());
        }
        if self.held(payout).await? {
            return Ok(());
        }
        let deadline = match self.send_eligibility(payout, &invoice).await {
            Ok(SendEligibility::Ready(deadline)) => deadline,
            Ok(SendEligibility::Closed(closed)) => {
                store
                    .mark_payout_failed(
                        payout.id,
                        OffsetDateTime::now_utc(),
                        PayoutError::FailedToPayOut(closed),
                    )
                    .await?;
                return Ok(());
            }
            Ok(SendEligibility::Deferred(deferred)) => {
                debug!(
                    "Payout {} waits for safe chain state: {}",
                    payout.id, deferred
                );
                return Ok(());
            }
            Err(error) => {
                warn!("Payout {} chain state unavailable: {}", payout.id, error);
                return Ok(());
            }
        };
        if !store.begin_payout_resend(payout.id).await? {
            return Ok(());
        }
        // LND drops the failed attempt when the same hash is paid again, and refuses the
        // request while an attempt is in flight or has succeeded.
        if let Err(error) = self
            .send(payout, &invoice, deadline, state.send_attempts + 1)
            .await
        {
            warn!(
                "Payout {} remains pending after send error: {}",
                payout.id, error
            );
            store
                .defer_payout_resend(
                    payout.id,
                    OffsetDateTime::now_utc().unix_timestamp()
                        + payout_resend_delay_secs(state.send_attempts),
                )
                .await?;
        }
        Ok(())
    }

    async fn handle_pending_payouts(&self) -> Result<(), anyhow::Error> {
        let pending_payouts = self.competition_store.get_all_pending_payouts().await?;

        debug!("Checking {} pending payouts", pending_payouts.len());

        for payout in pending_payouts {
            let payment_hash =
                match extract_payment_hash_from_invoice(&payout.payout_payment_request) {
                    Ok(hash) => hash,
                    Err(e) => {
                        error!("Invalid lightning invoice for payout {}: {}", payout.id, e);

                        // Mark payout as failed due to invalid invoice
                        if let Err(mark_err) = self
                            .competition_store
                            .mark_payout_failed(
                                payout.id,
                                OffsetDateTime::now_utc(),
                                PayoutError::FailedToPayOut(e.to_string()),
                            )
                            .await
                        {
                            error!(
                                "Failed to mark payout {} as failed: {}",
                                payout.id, mark_err
                            );
                        }
                        continue;
                    }
                };

            match self.ln.lookup_payment(&payment_hash).await {
                Ok(payment) => {
                    debug!("Payout {}: payment status: {:?}", payout.id, payment.status);

                    match payment.status {
                        PaymentStatus::Succeeded => {
                            info!(
                                "Payment succeeded for payout {}, marking as succeeded",
                                payout.id
                            );

                            match record_payment_success(
                                &self.competition_store,
                                &payout,
                                &payment.payment_preimage,
                            )
                            .await
                            {
                                Ok(_) => {
                                    info!("Successfully marked payout {} as succeeded", payout.id);
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to mark payout {} as succeeded: {}",
                                        payout.id, e
                                    );
                                }
                            }
                        }
                        PaymentStatus::Failed => {
                            if let Err(e) = self
                                .handle_failed_payment(&payout, &payment.failure_reason)
                                .await
                            {
                                error!(
                                    "Failed to handle the failed payment of payout {}: {}",
                                    payout.id, e
                                );
                            }
                        }
                        PaymentStatus::InFlight => {
                            debug!("Payment still in flight for payout {}", payout.id);
                        }
                        PaymentStatus::Initiated => {
                            debug!("Payment initiated for payout {}", payout.id);
                        }
                        PaymentStatus::Unknown => {
                            warn!("Payment status unknown for payout {}", payout.id);
                        }
                    }
                }
                Err(e) if e.is::<PaymentNotFound>() => {
                    // A queued invoice can expire while the process is offline.
                    // LND confirms that no payment exists before we release it.
                    let invoice = payout
                        .payout_payment_request
                        .parse::<Bolt11Invoice>()
                        .map_err(|error| {
                            anyhow::anyhow!("Invalid stored payout invoice: {error}")
                        })?;
                    if invoice_is_expired(&invoice)
                        || !self
                            .competition_store
                            .payout_send_allowed(payout.id)
                            .await?
                    {
                        self.competition_store
                            .mark_payout_failed(
                                payout.id,
                                OffsetDateTime::now_utc(),
                                PayoutError::FailedToPayOut(
                                    "Invoice expired or on-chain settlement began before payment initiation".into(),
                                ),
                            )
                            .await?;
                        continue;
                    }
                    let deadline = match self.send_eligibility(&payout, &invoice).await {
                        Ok(SendEligibility::Ready(deadline)) => deadline,
                        Ok(SendEligibility::Closed(reason)) => {
                            // NotFound was established above; accepted/in-flight payments never enter this branch.
                            self.competition_store
                                .mark_payout_failed(
                                    payout.id,
                                    OffsetDateTime::now_utc(),
                                    PayoutError::FailedToPayOut(reason),
                                )
                                .await?;
                            continue;
                        }
                        Ok(SendEligibility::Deferred(reason)) => {
                            debug!(
                                "Payout {} waits for safe chain state: {}",
                                payout.id, reason
                            );
                            continue;
                        }
                        Err(error) => {
                            warn!("Payout {} chain state unavailable: {}", payout.id, error);
                            continue;
                        }
                    };
                    if self.held(&payout).await? {
                        continue;
                    }
                    // Recover a crash between persisting the payout and sending it.
                    // Keep using the same invoice/hash: LND deduplicates attempts
                    // if the original request is accepted concurrently.
                    if let Err(error) = self.send(&payout, &invoice, deadline, 1).await {
                        warn!(
                            "Payout {} remains pending after send error: {}",
                            payout.id, error
                        );
                    }
                }
                Err(e) => {
                    debug!("Failed to lookup payment for payout {}: {}", payout.id, e);
                }
            }
        }

        Ok(())
    }
}

/// Delays before the second and third tries of a payment outcome's write.
const PERSIST_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];

fn is_write_contention(error: &DatabaseWriteError) -> bool {
    matches!(error, DatabaseWriteError::Unavailable)
        || matches!(error, DatabaseWriteError::Database(e) if crate::infra::db::is_sqlite_busy(e))
}

/// Write a payment's outcome, trying again while the write is refused before it runs: the write
/// queue full, or SQLite's write lock held by another connection past the busy timeout. The
/// outcome writes are idempotent, so the payout watcher's next sweep also records one this gave
/// up on. Every refused write counts in `coordinator_payment_persist_failures_total`.
pub(crate) async fn persist_payment_outcome<T, F, Fut>(
    payout_id: uuid::Uuid,
    mut write: F,
) -> Result<T, anyhow::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, anyhow::Error>>,
{
    let mut delays = PERSIST_RETRY_DELAYS.into_iter();
    loop {
        let error = match write().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let refused = error.downcast_ref::<DatabaseWriteError>();
        record_payment_persist_failure(match refused {
            Some(DatabaseWriteError::Unavailable) => "queue_full",
            Some(DatabaseWriteError::Database(e)) if crate::infra::db::is_sqlite_busy(e) => "busy",
            _ => "error",
        });
        match delays.next() {
            Some(delay) if refused.is_some_and(is_write_contention) => {
                warn!(
                    "Recording the payment of payout {} was refused ({}); trying again in {} ms",
                    payout_id,
                    error,
                    delay.as_millis()
                );
                tokio::time::sleep(delay).await;
            }
            _ => return Err(error),
        }
    }
}

/// Record a payment LND reports as succeeded, with its proof of payment.
pub(crate) async fn record_payment_success(
    store: &CompetitionStore,
    payout: &EntryPayout,
    preimage: &Option<String>,
) -> Result<(), anyhow::Error> {
    persist_payment_outcome(payout.id, || async move {
        store
            .mark_payout_succeeded(payout.id, OffsetDateTime::now_utc(), preimage.clone())
            .await
            .map_err(anyhow::Error::from)
    })
    .await
}

/// What a failed payment left of its payout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailedPayment {
    /// The payout stays pending, and the payout watcher sends its invoice again.
    Retrying,
    /// The payout failed and its claim is retired.
    Failed,
}

/// Record a payment LND reports as failed. The payout watcher and the payment subscriber
/// both see each failure; the first to record it counts and logs it. Only a conclusive
/// reason fails the payout here.
pub(crate) async fn record_payment_failure(
    store: &CompetitionStore,
    bitcoin: &dyn Bitcoin,
    payout: &EntryPayout,
    reason: &str,
) -> Result<FailedPayment, anyhow::Error> {
    let failure = classify_payment_failure(reason);
    if !failure.transient {
        if store
            .mark_payout_failed(
                payout.id,
                OffsetDateTime::now_utc(),
                PayoutError::FailedToPayOut(reason.to_owned()),
            )
            .await?
        {
            record_payout_send_failure(failure.reason);
            warn!(
                "Payment failed for payout {} ({}): {}. Will resolve via onchain transaction.",
                payout.id,
                failed_send_fields(store, bitcoin, payout).await,
                reason
            );
        }
        return Ok(FailedPayment::Failed);
    }
    if let Some(state) = store.schedule_payout_resend(payout.id).await? {
        record_payout_send_failure(failure.reason);
        warn!(
            "Payment failed for payout {} ({}): {}. {} sends failed; the same invoice is sent again in {} seconds.",
            payout.id,
            failed_send_fields(store, bitcoin, payout).await,
            reason,
            state.send_attempts,
            payout_resend_delay_secs(state.send_attempts)
        );
    }
    Ok(FailedPayment::Retrying)
}

/// What a send of a payout is logged with: its entry, amount, payee node and the CLTV limit
/// its deadline allows. LND is given that limit unless its tip is past the height checked,
/// which leaves fewer blocks.
fn send_fields(
    payout: &EntryPayout,
    invoice: Option<&Bolt11Invoice>,
    deadline: Option<PaymentDeadline>,
) -> String {
    let payee = invoice.map_or_else(|| "unknown".to_owned(), invoice_payee_node_id);
    let cltv_limit = invoice
        .zip(deadline)
        .and_then(|(invoice, deadline)| {
            let height = deadline.minimum_chain_height;
            payout_cltv_limit(deadline, height, invoice.min_final_cltv_expiry_delta())
                .ok()
                .map(|limit| format!("{limit} at height {height}"))
        })
        .unwrap_or_else(|| "unknown".to_owned());
    format!(
        "entry {}, {} sats, payee {}, CLTV limit {}",
        payout.entry_id, payout.payout_amount_sats, payee, cltv_limit
    )
}

/// The same fields for a send that failed, with the CLTV limit of a send made now.
async fn failed_send_fields(
    store: &CompetitionStore,
    bitcoin: &dyn Bitcoin,
    payout: &EntryPayout,
) -> String {
    let invoice = payout.payout_payment_request.parse::<Bolt11Invoice>().ok();
    let deadline = match &invoice {
        Some(invoice) => match send_eligibility(
            store,
            bitcoin,
            payout.entry_id,
            payout.payout_amount_sats,
            invoice,
        )
        .await
        {
            Ok(SendEligibility::Ready(deadline)) => Some(deadline),
            _ => None,
        },
        None => None,
    };
    send_fields(payout, invoice.as_ref(), deadline)
}

async fn send_eligibility(
    store: &CompetitionStore,
    chain: &dyn Bitcoin,
    entry_id: uuid::Uuid,
    amount_sats: u64,
    invoice: &Bolt11Invoice,
) -> Result<SendEligibility, anyhow::Error> {
    let entry = store
        .get_entry_by_id(entry_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Payout entry no longer exists"))?;
    let competition = store.get_competition(entry.event_id).await?;
    if competition.completed_at.is_some()
        || competition.failed_at.is_some()
        || competition.cancelled_at.is_some()
        || entry.sellback_broadcasted_at.is_some()
        || entry.reclaimed_broadcasted_at.is_some()
        || entry.sweep_uneconomic_at.is_some()
        || entry.split_output_spent_at.is_some()
    {
        return Ok(SendEligibility::Closed(
            "Competition has entered on-chain resolution".into(),
        ));
    }
    let Some(outcome) = competition.outcome_transaction.as_ref() else {
        return Ok(SendEligibility::Deferred("Outcome is not available".into()));
    };
    let params = competition
        .contract_parameters
        .as_ref()
        .or_else(|| {
            competition
                .signed_contract
                .as_ref()
                .map(|signed| signed.params())
        })
        .ok_or_else(|| anyhow::anyhow!("Payout has no persisted contract parameters"))?;
    // A payout pays what the outcome the contract settles on owes the entry. One prepared for
    // another outcome, such as the attested one when the expiry transaction confirmed instead,
    // is never sent.
    if competition
        .owed_to_entry(&entry.ephemeral_pubkey)
        .is_some_and(|owed| owed != amount_sats)
    {
        return Ok(SendEligibility::Closed(
            "The payout is not what the outcome the contract settles on owes this entry".into(),
        ));
    }
    let output = outcome_contract_output(outcome)?;
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        chain.payout_output_status(
            bitcoin::OutPoint {
                txid: outcome.compute_txid(),
                vout: 0,
            },
            output.clone(),
        ),
    )
    .await??;
    // Once the outcome output is spent, by the split transaction, the winner's own output of it
    // decides how long they may still be paid.
    let split = match winner_split_output(&competition, &entry) {
        Some((outpoint, output)) if !status.unspent && status.confirmation_height.is_some() => {
            Some(
                tokio::time::timeout(
                    Duration::from_secs(20),
                    chain.payout_output_status(outpoint, output),
                )
                .await??,
            )
        }
        _ => None,
    };
    Ok(classify_output(
        status,
        split,
        params.relative_locktime_block_delta,
        invoice.min_final_cltv_expiry_delta(),
    ))
}

/// The entry's output of the split transaction, when it won the competition's outcome.
fn winner_split_output(
    competition: &crate::domain::Competition,
    entry: &crate::domain::UserEntry,
) -> Option<(bitcoin::OutPoint, bitcoin::TxOut)> {
    let contract = competition.signed_contract.as_ref()?;
    let outcome = competition.get_current_outcome().ok()?;
    let entry_key = entry.ephemeral_pubkey.parse::<dlctix::secp::Point>().ok()?;
    let player_index = contract
        .params()
        .players
        .iter()
        .position(|player| player.pubkey == entry_key)?;
    let (input, output) = contract
        .split_reclaim_tx_input_and_prevout(&dlctix::WinCondition {
            outcome,
            player_index,
        })
        .ok()?;
    Some((input.previous_output, output.clone()))
}

/// The contract output of an outcome or expiry transaction: its first output. Contracts built
/// with anchors (dlctix 0.2) put a pay-to-anchor output after it; any other shape is not this
/// contract's outcome.
fn outcome_contract_output(
    outcome: &bitcoin::Transaction,
) -> Result<&bitcoin::TxOut, anyhow::Error> {
    match outcome.output.as_slice() {
        [output] => Ok(output),
        [output, anchor] if dlctix::anchor::is_anchor_script(&anchor.script_pubkey) => Ok(output),
        _ => Err(anyhow::anyhow!(
            "DLC outcome must have one contract output, optionally followed by its anchor"
        )),
    }
}

#[derive(Debug)]
enum SendEligibility {
    Ready(PaymentDeadline),
    Deferred(String),
    Closed(String),
}
/// Whether a payout may be sent now, and the latest block its HTLC may expire at.
///
/// A winner paid over Lightning releases their entry key, and the coordinator closes their
/// output with it. That must happen before the winner could also claim the output on chain:
/// `delta` blocks after the split transaction confirms (the win path's relative locktime). So a
/// payout's HTLC must expire 13 blocks before the earliest block such a claim could confirm in:
///
/// - while the outcome output is unspent, the split can confirm no sooner than the next block,
///   nor before the outcome is `delta` blocks deep;
/// - once the split spent it, `split` is the winner's own output of it, which counts from the
///   block the split confirmed in.
///
/// Payouts therefore go on after a restart past the old fixed cutoff (outcome + `delta` - 13),
/// for as long as no winner can claim on chain yet.
fn classify_output(
    outcome: PayoutOutputStatus,
    split: Option<PayoutOutputStatus>,
    delta: u16,
    final_cltv: u64,
) -> SendEligibility {
    let Some(outcome_height) = outcome.confirmation_height else {
        return SendEligibility::Deferred("Outcome is not confirmed".into());
    };
    if outcome_height > outcome.current_height {
        return SendEligibility::Deferred("Chain observations disagree".into());
    }
    let (split_height, current_height) = if outcome.unspent {
        let earliest_split = outcome_height
            .saturating_add(u32::from(delta))
            .max(outcome.current_height.saturating_add(1));
        (earliest_split, outcome.current_height)
    } else {
        let Some(split) = split else {
            return SendEligibility::Closed("DLC outcome output has already been spent".into());
        };
        let Some(split_height) = split.confirmation_height else {
            return SendEligibility::Deferred("The split transaction is not confirmed".into());
        };
        if split_height > split.current_height {
            return SendEligibility::Deferred("Chain observations disagree".into());
        }
        if !split.unspent {
            return SendEligibility::Closed(
                "The winner's split output has already been spent".into(),
            );
        }
        (split_height, split.current_height)
    };
    let expiry = match payout_htlc_expiry_height(split_height, delta) {
        Ok(value) => value,
        Err(error) => return SendEligibility::Closed(error.to_string()),
    };
    let deadline = PaymentDeadline {
        max_htlc_expiry_height: expiry,
        minimum_chain_height: current_height,
    };
    match payout_cltv_limit(deadline, current_height, final_cltv) {
        Ok(_) => SendEligibility::Ready(deadline),
        Err(error) => SendEligibility::Closed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::{
        db::{DBConnection, DatabasePoolConfig, DatabaseType},
        lightning::LnClient,
    };
    use axum::{
        extract::{Path, State},
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use base64::Engine;
    use bitcoin::{
        hashes::{sha256, Hash},
        secp256k1::{Secp256k1, SecretKey},
    };
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };
    use uuid::Uuid;

    /// A payout may start until 13 blocks before the winner could claim their output on chain:
    /// `delta` blocks after the split confirms. While the outcome output is unspent the split can
    /// confirm no sooner than the next block, so payouts go on past the old fixed cutoff
    /// (outcome + `delta` - 13), as after a restart; once the split spent it, the winner's own
    /// output decides.
    #[test]
    fn payouts_may_start_until_13_blocks_before_the_winner_could_claim_on_chain() {
        let confirmed = PayoutOutputStatus {
            confirmation_height: Some(100),
            current_height: 103,
            unspent: true,
        };
        let ready_until = |outcome, split| match classify_output(outcome, split, 72, 40) {
            SendEligibility::Ready(deadline) => Some(deadline.max_htlc_expiry_height),
            _ => None,
        };
        // The split confirms no sooner than outcome + delta, the winner's claim delta later.
        assert_eq!(ready_until(confirmed, None), Some(100 + 72 + 72 - 13));
        // Past the old cutoff at block 159 the split could confirm in the next block at best.
        let restarted = PayoutOutputStatus {
            current_height: 200,
            ..confirmed
        };
        assert_eq!(ready_until(restarted, None), Some(201 + 72 - 13));

        for waiting in [
            PayoutOutputStatus {
                confirmation_height: None,
                ..confirmed
            },
            PayoutOutputStatus {
                current_height: 99,
                ..confirmed
            },
        ] {
            assert!(matches!(
                classify_output(waiting, None, 72, 40),
                SendEligibility::Deferred(_)
            ));
        }

        // The split spent the outcome output: the winner's output of it counts from its block.
        let spent = PayoutOutputStatus {
            unspent: false,
            current_height: 260,
            ..confirmed
        };
        assert!(matches!(
            classify_output(spent, None, 72, 40),
            SendEligibility::Closed(_)
        ));
        let split = PayoutOutputStatus {
            confirmation_height: Some(250),
            current_height: 260,
            unspent: true,
        };
        assert_eq!(ready_until(spent, Some(split)), Some(250 + 72 - 13));
        assert!(matches!(
            classify_output(
                spent,
                Some(PayoutOutputStatus {
                    confirmation_height: None,
                    ..split
                }),
                72,
                40
            ),
            SendEligibility::Deferred(_)
        ));
        assert!(matches!(
            classify_output(
                spent,
                Some(PayoutOutputStatus {
                    unspent: false,
                    ..split
                }),
                72,
                40
            ),
            SendEligibility::Closed(_)
        ));
        // Too few blocks left for the invoice's final CLTV.
        assert!(matches!(
            classify_output(
                PayoutOutputStatus {
                    current_height: 270,
                    ..spent
                },
                Some(PayoutOutputStatus {
                    current_height: 270,
                    ..split
                }),
                72,
                40
            ),
            SendEligibility::Closed(_)
        ));
        assert!(matches!(
            classify_output(confirmed, None, 1, 18),
            SendEligibility::Closed(_)
        ));
    }

    /// Contracts built with anchors put a pay-to-anchor output after the outcome transaction's
    /// contract output. Their winners are paid like any other's.
    #[tokio::test]
    async fn an_anchored_outcome_is_ready_for_payouts() {
        let (_directory, database, store, event_id, entry_id) = fixture().await;
        let outcome = |output: Vec<bitcoin::TxOut>| bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output,
        };
        let contract_output = bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(99_000),
            script_pubkey: bitcoin::ScriptBuf::new(),
        };
        let anchor = dlctix::AnchorParams::default().output();
        let anchored = outcome(vec![contract_output.clone(), anchor.clone()]);
        assert_eq!(
            outcome_contract_output(&anchored).unwrap(),
            &contract_output
        );
        assert!(outcome_contract_output(&outcome(vec![contract_output.clone()])).is_ok());
        // Two contract outputs, an anchor first, or no output at all are not an outcome.
        for output in [
            vec![contract_output.clone(), contract_output.clone()],
            vec![anchor.clone(), contract_output.clone()],
            vec![],
        ] {
            assert!(outcome_contract_output(&outcome(output)).is_err());
        }

        let stored = serde_json::to_vec(&anchored).unwrap();
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query("UPDATE competitions SET outcome_transaction = ? WHERE id = ?")
                        .bind(stored)
                        .bind(event_id.to_string())
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let chain = crate::infra::bitcoin_mock::MockBitcoinClient::new(bitcoin::Network::Regtest);
        let invoice = fresh_invoice(7).parse::<Bolt11Invoice>().unwrap();
        assert!(matches!(
            send_eligibility(&store, &chain, entry_id, 10, &invoice)
                .await
                .unwrap(),
            SendEligibility::Ready(_)
        ));
        database.close().await.unwrap();
    }

    /// A competition with a confirmed outcome and one entry owed a payout.
    async fn fixture() -> (
        tempfile::TempDir,
        DBConnection,
        CompetitionStore,
        Uuid,
        Uuid,
    ) {
        fixture_with(DatabasePoolConfig::default()).await
    }

    async fn fixture_with(
        config: DatabasePoolConfig,
    ) -> (
        tempfile::TempDir,
        DBConnection,
        CompetitionStore,
        Uuid,
        Uuid,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let database = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            config,
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let store = CompetitionStore::new(database.clone());
        let event_id = Uuid::now_v7();
        let ticket_id = Uuid::now_v7();
        let entry_id = Uuid::now_v7();
        let entry_submission=serde_json::json!({"id":entry_id,"ticket_id":ticket_id,"ephemeral_pubkey":"key","payout_hash":"hash","event_id":event_id,"expected_observations":[]}).to_string();
        let event_submission=serde_json::json!({"id":event_id,"signing_date":"2030-01-01T00:00:00Z","start_observation_date":"2030-01-02T00:00:00Z","end_observation_date":"2030-01-03T00:00:00Z","locations":["KORD"],"number_of_values_per_entry":1,"number_of_places_win":1,"total_allowed_entries":2,"entry_fee":10,"coordinator_fee_percentage":0,"total_competition_pool":20,"relative_locktime_block_delta":72}).to_string();
        let scalar = |n| {
            dlctix::secp::Scalar::from_slice(&[n; 32])
                .unwrap()
                .base_point_mul()
        };
        let params = dlctix::ContractParameters {
            market_maker: dlctix::MarketMaker { pubkey: scalar(1) },
            players: vec![dlctix::Player {
                pubkey: scalar(2),
                ticket_hash: [3; 32],
                payout_hash: [4; 32],
            }],
            event: dlctix::EventLockingConditions {
                locking_points: vec![scalar(5).into()],
                expiry: Some(500_000),
            },
            outcome_payouts: std::collections::BTreeMap::from([(
                dlctix::Outcome::Attestation(0),
                std::collections::BTreeMap::from([(0, 100)]),
            )]),
            funding_value: bitcoin::Amount::from_sat(100_000),
            fee_rate: bitcoin::FeeRate::from_sat_per_vb_u32(1),
            relative_locktime_block_delta: 72,
            anchor: None,
            outcome_bound_splits: false,
        };
        let params = serde_json::to_vec(&params).unwrap();
        let outcome = serde_json::to_vec(&bitcoin::Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(100_000),
                script_pubkey: bitcoin::ScriptBuf::new(),
            }],
        })
        .unwrap();
        database.execute_write(move |conn| Box::pin(async move {
            sqlx::query("INSERT INTO competitions (id, created_at, event_submission, contract_parameters, outcome_transaction) VALUES (?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?, ?, ?)")
                .bind(event_id.to_string()).bind(event_submission).bind(params).bind(outcome).execute(&mut *conn).await?;
            sqlx::query("INSERT INTO tickets (id, event_id, encrypted_preimage, hash) VALUES (?, ?, 'preimage', 'hash')")
                .bind(ticket_id.to_string()).bind(event_id.to_string()).execute(&mut *conn).await?;
            sqlx::query("INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey, payout_hash, entry_submission) VALUES (?, ?, ?, 'owner', 'key', 'hash', ?)")
                .bind(entry_id.to_string()).bind(event_id.to_string()).bind(ticket_id.to_string()).bind(entry_submission).execute(&mut *conn).await?;
            Ok(())
        })).await.unwrap();
        (directory, database, store, event_id, entry_id)
    }

    fn invoice(timestamp: Duration, hash: u8) -> String {
        InvoiceBuilder::new(Currency::Regtest)
            .description("payout".into())
            .payment_hash(sha256::Hash::from_byte_array([hash; 32]))
            .payment_secret(PaymentSecret([8; 32]))
            .amount_milli_satoshis(10_000)
            .duration_since_epoch(timestamp)
            .min_final_cltv_expiry_delta(18)
            .build_signed(|hash| {
                Secp256k1::new()
                    .sign_ecdsa_recoverable(hash, &SecretKey::from_slice(&[9; 32]).unwrap())
            })
            .unwrap()
            .to_string()
    }

    fn fresh_invoice(hash: u8) -> String {
        invoice(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap(),
            hash,
        )
    }

    fn watcher(store: &CompetitionStore, address: std::net::SocketAddr) -> PayoutWatcher {
        PayoutWatcher {
            leases: Arc::new(crate::domain::WorkerLeases::new(
                Arc::new(store.clone()),
                "test".into(),
                Duration::from_secs(30),
            )),
            competition_store: Arc::new(store.clone()),
            bitcoin: Arc::new(crate::infra::bitcoin_mock::MockBitcoinClient::new(
                bitcoin::Network::Regtest,
            )),
            ln: Arc::new(LnClient {
                base_url: reqwest::Url::parse(&format!("http://{address}/")).unwrap(),
                client: reqwest_middleware::ClientBuilder::new(reqwest::Client::new()).build(),
                payment_client: reqwest::Client::new(),
                macaroon: secrecy::SecretString::from("test-macaroon"),
                sync: Default::default(),
            }),
            sync_interval: Duration::from_secs(1),
            subscribed_interval: Duration::from_secs(1),
            subscription: Arc::new(SubscriptionHealth::new("Payment")),
            cancel_token: CancellationToken::new(),
        }
    }

    async fn tick(watcher: &PayoutWatcher) {
        tokio::time::timeout(Duration::from_secs(5), watcher.handle_pending_payouts())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn payout_outbox_recovers_an_unsent_payment_and_keeps_ambiguous_errors_locked() {
        let (_directory, database, store, event_id, entry_id) = fixture().await;
        // This queued invoice expired while the process was stopped.
        let expired_id = store
            .store_payout_info_pending(
                entry_id,
                "preimage".into(),
                "private".into(),
                invoice(Duration::from_secs(1), 6),
                10,
            )
            .await
            .unwrap();
        let invoice = fresh_invoice(7);
        let sends = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/v1/getinfo", get(||async{Json(serde_json::json!({"synced_to_chain":true,"block_height":100}))}))
            .route("/v2/router/track/{hash}", get(|State(sends): State<Arc<AtomicUsize>>| async move {
                if sends.load(Ordering::SeqCst) == 0 {
                    return reqwest::StatusCode::NOT_FOUND.into_response();
                }
                Json(serde_json::json!({"result": {
                    "payment_hash": hex::encode([7; 32]), "status": "SUCCEEDED",
                    "value": "10", "creation_date": "0", "fee": "0",
                    "value_sat": "10", "value_msat": "10000", "payment_request": "invoice",
                    "fee_sat": "0", "fee_msat": "0", "creation_time_ns": "0", "failure_reason": "FAILURE_REASON_NONE"
                }})).into_response()
            }))
            .route("/v2/router/send", post(|State(sends): State<Arc<AtomicUsize>>| async move {
                sends.fetch_add(1, Ordering::SeqCst);
                // LND paid, but the proxy lost its successful response.
                reqwest::StatusCode::BAD_GATEWAY
            }))
            .with_state(sends.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let watcher = watcher(&store, address);
        tokio::time::timeout(Duration::from_secs(5), watcher.handle_pending_payouts())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert!(store
            .get_payout(expired_id)
            .await
            .unwrap()
            .unwrap()
            .failed_at
            .is_some());
        // Simulate another stop after persisting a fresh invoice, before its RPC.
        let payout_id = store
            .store_payout_info_pending(
                entry_id,
                "preimage".into(),
                "private".into(),
                invoice.clone(),
                10,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), watcher.handle_pending_payouts())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert_eq!(store.get_all_pending_payouts().await.unwrap().len(), 1);
        assert!(store
            .store_payout_info_pending(entry_id, "preimage".into(), "private".into(), invoice, 10)
            .await
            .is_err());
        // Closing the on-chain window must not prevent reconciliation of a
        // payment LND already accepted before the HTTP response was lost.
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query(
                        "UPDATE competitions SET delta_broadcasted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?",
                    )
                    .bind(event_id.to_string())
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), watcher.handle_pending_payouts())
            .await
            .unwrap()
            .unwrap();
        assert!(store
            .get_payout(payout_id)
            .await
            .unwrap()
            .unwrap()
            .succeed_at
            .is_some());
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        server.abort();
        database.close().await.unwrap();
    }

    /// An LND that accepts every payment and then fails it for `reason`.
    #[derive(Clone)]
    struct FailingLnd {
        /// The payment hash of each send, in order.
        sent: Arc<Mutex<Vec<String>>>,
        reason: Arc<Mutex<&'static str>>,
    }

    async fn retry_time_passes(database: &DBConnection, payout_id: Uuid) {
        database
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query("UPDATE payouts SET next_send_at = 0 WHERE id = ?")
                        .bind(payout_id.to_string())
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_transient_failure_sends_the_same_invoice_again_and_a_conclusive_one_fails_the_payout(
    ) {
        let (_directory, database, store, event_id, entry_id) = fixture().await;
        let lnd = FailingLnd {
            sent: Arc::default(),
            reason: Arc::new(Mutex::new("FAILURE_REASON_NO_ROUTE")),
        };
        let router = Router::new()
            .route("/v1/getinfo", get(||async{Json(serde_json::json!({"synced_to_chain":true,"block_height":100}))}))
            .route("/v2/router/track/{hash}", get(|State(lnd): State<FailingLnd>, Path(hash): Path<String>| async move {
                let hash = hex::encode(base64::engine::general_purpose::URL_SAFE.decode(hash).unwrap());
                if !lnd.sent.lock().unwrap().contains(&hash) {
                    return reqwest::StatusCode::NOT_FOUND.into_response();
                }
                Json(serde_json::json!({"result": {
                    "payment_hash": hash, "status": "FAILED",
                    "value": "10", "creation_date": "0", "fee": "0",
                    "value_sat": "10", "value_msat": "10000", "payment_request": "invoice",
                    "fee_sat": "0", "fee_msat": "0", "creation_time_ns": "0", "failure_reason": *lnd.reason.lock().unwrap()
                }})).into_response()
            }))
            .route("/v2/router/send", post(|State(lnd): State<FailingLnd>, Json(body): Json<serde_json::Value>| async move {
                let hash = extract_payment_hash_from_invoice(body["payment_request"].as_str().unwrap()).unwrap();
                lnd.sent.lock().unwrap().push(hash);
                // The stream ends once LND has given up on the payment.
                reqwest::StatusCode::OK
            }))
            .with_state(lnd.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let watcher = watcher(&store, address);
        let sent = || lnd.sent.lock().unwrap().clone();
        let no_route_failures = || {
            crate::metrics::PAYOUT_SEND_FAILURES
                .with_label_values(&["FAILURE_REASON_NO_ROUTE"])
                .get()
        };
        let hash = hex::encode([7; 32]);
        let payout_id = store
            .store_payout_info_pending(
                entry_id,
                "preimage".into(),
                "private".into(),
                fresh_invoice(7),
                10,
            )
            .await
            .unwrap();
        tick(&watcher).await;
        assert_eq!(sent(), vec![hash.clone()]);
        let counted = no_route_failures();

        // LND found no route. The payout keeps its invoice and waits to send it again.
        tick(&watcher).await;
        let payout = store.get_payout(payout_id).await.unwrap().unwrap();
        assert!(payout.failed_at.is_none() && payout.succeed_at.is_none());
        let waiting = store.payout_send_state(payout_id).await.unwrap().unwrap();
        assert_eq!(waiting.send_attempts, 1);
        let now = OffsetDateTime::now_utc().unix_timestamp();
        assert!(waiting.next_send_at.unwrap() > now);
        assert!(waiting.next_send_at.unwrap() <= now + 30);
        assert!(no_route_failures() > counted);

        // The payment subscriber reports the same failure, and later ticks see it again.
        // It is one failed send, and nothing is sent before the retry time.
        assert_eq!(
            record_payment_failure(
                &store,
                watcher.bitcoin.as_ref(),
                &payout,
                "FAILURE_REASON_NO_ROUTE"
            )
            .await
            .unwrap(),
            FailedPayment::Retrying
        );
        tick(&watcher).await;
        assert_eq!(
            store.payout_send_state(payout_id).await.unwrap().unwrap(),
            waiting
        );
        assert_eq!(sent().len(), 1);

        // At the retry time LND is asked to pay the same payment hash again.
        retry_time_passes(&database, payout_id).await;
        tick(&watcher).await;
        assert_eq!(sent(), vec![hash.clone(), hash.clone()]);
        let resent = store.payout_send_state(payout_id).await.unwrap().unwrap();
        assert_eq!((resent.send_attempts, resent.next_send_at), (1, None));
        assert_eq!(store.get_all_pending_payouts().await.unwrap().len(), 1);

        // The second failure waits twice as long.
        tick(&watcher).await;
        let waiting = store.payout_send_state(payout_id).await.unwrap().unwrap();
        assert_eq!(waiting.send_attempts, 2);
        assert!(waiting.next_send_at.unwrap() > OffsetDateTime::now_utc().unix_timestamp() + 30);
        assert_eq!(sent().len(), 2);

        // The payee rejecting the invoice is conclusive.
        retry_time_passes(&database, payout_id).await;
        tick(&watcher).await;
        assert_eq!(sent().len(), 3);
        *lnd.reason.lock().unwrap() = "FAILURE_REASON_INCORRECT_PAYMENT_DETAILS";
        tick(&watcher).await;
        let payout = store.get_payout(payout_id).await.unwrap().unwrap();
        assert!(payout.failed_at.is_some());
        assert!(payout
            .error
            .unwrap()
            .to_string()
            .contains("FAILURE_REASON_INCORRECT_PAYMENT_DETAILS"));
        tick(&watcher).await;
        assert_eq!(sent().len(), 3);

        // A payout waiting to be sent again fails once the Lightning window closes.
        *lnd.reason.lock().unwrap() = "FAILURE_REASON_NO_ROUTE";
        let waiting_id = store
            .store_payout_info_pending(
                entry_id,
                "preimage".into(),
                "private".into(),
                fresh_invoice(5),
                10,
            )
            .await
            .unwrap();
        tick(&watcher).await;
        tick(&watcher).await;
        assert_eq!(sent().len(), 4);
        assert!(store
            .get_payout(waiting_id)
            .await
            .unwrap()
            .unwrap()
            .failed_at
            .is_none());
        store.enable_automatic_payouts(event_id).await.unwrap();
        store.close_payout_window(event_id).await.unwrap();
        tick(&watcher).await;
        assert!(store
            .get_payout(waiting_id)
            .await
            .unwrap()
            .unwrap()
            .failed_at
            .is_some());
        assert_eq!(sent().len(), 4);
        server.abort();
        database.close().await.unwrap();
    }

    /// The payout of the fixture's entry, queued and not yet sent.
    async fn pending_payout(store: &CompetitionStore, entry_id: Uuid) -> EntryPayout {
        let payout_id = store
            .store_payout_info_pending(
                entry_id,
                "preimage".into(),
                "private".into(),
                fresh_invoice(1),
                10,
            )
            .await
            .unwrap();
        store.get_payout(payout_id).await.unwrap().unwrap()
    }

    /// Another process, such as replication, holding SQLite's write lock.
    async fn hold_write_lock(
        database: &DBConnection,
    ) -> (sqlx::SqlitePool, sqlx::Transaction<'static, sqlx::Sqlite>) {
        let other = sqlx::SqlitePool::connect(&format!("sqlite:{}", database.database_path))
            .await
            .unwrap();
        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        (other, held)
    }

    /// Marking a payout succeeded reads the payout before it writes. Its transaction takes the
    /// write lock first, so it waits for another writer instead of failing at once with
    /// `SQLITE_BUSY`, as it did when the lock was asked for only at the write.
    #[tokio::test]
    async fn a_payment_success_waits_for_another_sqlite_writer() {
        let (_directory, database, store, _event_id, entry_id) = fixture().await;
        let payout_id = pending_payout(&store, entry_id).await.id;
        let (other, held) = hold_write_lock(&database).await;
        let marking = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .mark_payout_succeeded(payout_id, OffsetDateTime::now_utc(), None)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!marking.is_finished(), "a busy writer is waited for");
        held.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), marking)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let marked = store.get_payout(payout_id).await.unwrap().unwrap();
        assert!(marked.succeed_at.is_some());
        other.close().await;
        database.close().await.unwrap();
    }

    /// A success write refused because the lock was held past the busy timeout is counted and
    /// written again.
    #[tokio::test]
    async fn a_refused_payment_success_is_counted_and_written_again() {
        let mut config = DatabasePoolConfig::default();
        config.sqlite_config.busy_timeout_ms = 50;
        let (_directory, database, store, _event_id, entry_id) = fixture_with(config).await;
        let payout = pending_payout(&store, entry_id).await;
        let busy = crate::metrics::PAYMENT_PERSIST_FAILURES.with_label_values(&["busy"]);
        let refused_before = busy.get();
        let (other, held) = hold_write_lock(&database).await;
        let recording = {
            let (store, payout) = (store.clone(), payout.clone());
            tokio::spawn(async move { record_payment_success(&store, &payout, &None).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while busy.get() == refused_before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first write is refused");
        assert!(!recording.is_finished(), "a refused write is tried again");
        held.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), recording)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let marked = store.get_payout(payout.id).await.unwrap().unwrap();
        assert!(marked.succeed_at.is_some());
        other.close().await;
        database.close().await.unwrap();
    }

    /// Only a write refused before it ran is tried again, at most three times in all; any other
    /// error returns at once. Each refusal is counted by its reason.
    #[tokio::test(start_paused = true)]
    async fn only_refused_payment_writes_are_tried_again() {
        let payout_id = Uuid::now_v7();
        let counted = |reason: &str| {
            crate::metrics::PAYMENT_PERSIST_FAILURES
                .with_label_values(&[reason])
                .get()
        };
        let (queue_full, other) = (counted("queue_full"), counted("error"));

        let tries = AtomicUsize::new(0);
        let attempts = &tries;
        let written = persist_payment_outcome(payout_id, || async move {
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err(anyhow::Error::from(DatabaseWriteError::Unavailable)),
                _ => Ok(7),
            }
        })
        .await
        .unwrap();
        assert_eq!((written, tries.load(Ordering::SeqCst)), (7, 2));

        let tries = AtomicUsize::new(0);
        let attempts = &tries;
        persist_payment_outcome(payout_id, || async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(anyhow::Error::from(DatabaseWriteError::Unavailable))
        })
        .await
        .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 3);

        let tries = AtomicUsize::new(0);
        let attempts = &tries;
        persist_payment_outcome(payout_id, || async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(anyhow::anyhow!("the preimage does not match the invoice"))
        })
        .await
        .unwrap_err();
        assert_eq!(tries.load(Ordering::SeqCst), 1);

        assert!(counted("queue_full") >= queue_full + 4);
        assert!(counted("error") > other);
    }
}
