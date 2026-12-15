//! Returning a funded escrow to its player, when the competition it paid for never kicked off.
//!
//! The player runs no Ark wallet, so the escrow is refunded into a swap that pays their Lightning
//! Address, and the swap service takes the VTXO in exchange:
//!
//! 1. Ask the Keymeld verifier to resolve the player's address and authorize its invoice.
//!    Persist that proof, then ask `ark-swapd` for a swap committed to the invoice.
//! 2. Spend the escrow into the swap on Arkade, with Keymeld signing as the player. That takes
//!    two signatures with the server's co-signature between them.
//! 3. Pay the invoice, and give `ark-swapd` the preimage so it can claim the swap.
//!
//! Every step is recorded before the next begins, so an outage resumes rather than repeats. The
//! player is paid once, and a refunded escrow is never spent twice. Until the escrow's refund
//! locktime passes there is nothing to do: the refund leaf is not open yet.
//!
//! A kickoff that never finished can leave its batch intent queued at the Arkade server, which
//! then refuses any other spend of the escrows it names (`VTXO_ALREADY_REGISTERED`). The refund
//! deletes that intent, with a proof over this escrow that Keymeld and the coordinator sign and
//! that moves nothing, and submits again. If the intent cannot be deleted, the refund keeps its
//! swap and waits, rather than asking the player's provider for a new invoice every hour.
//!
//! An escrow's VTXO expires with the coin that paid it, and the Arkade server then refuses to
//! spend it offchain (`VTXO_RECOVERABLE`). The server sweeps the expired coins and gives their
//! value back only in a batch, so the refund then goes through one: an intent spends the escrow's
//! refund leaf, with Keymeld signing as the player, and receives the same swap as a new VTXO
//! (`coordinator_ark::recover_escrow`). From there the refund is paid and claimed as usual. Until
//! Arkade has swept the escrow the refund is held: it keeps the swap it has, and nothing is
//! minted or signed for it. A recovery that fails is tried again after a pause, and asks the
//! player's provider for a new invoice at most every six hours, then twelve, then once a day
//! while it keeps failing.
//!
//! Keymeld signs with the entry key the player's browser sealed to its enclave. The browser sends
//! that registration before it shows the ticket's invoice, and again with the entry. Entries are
//! registered with Keymeld when a competition fills, so a refund registers every paid ticket first
//! for one that died before, entered or not. For a competition that never filled, Keymeld is
//! given only those players, and signs each refund with that player's own key; no key is formed
//! from the roster. Once Keymeld has a competition's roster it cannot change, so a ticket counted
//! after that needs an operator, as does a paid ticket whose player never sent a registration
//! (`docs/ops/stuck-escrow-check.md`).
//!
//! An operator can write off a refund that can never finish. Cleanup then leaves its escrow
//! alone, and the pages no longer count it as owed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context};
use coordinator_ark::{
    build_refund, EscrowInput, KeypairSigner, KickoffConfig, RefundTransactions,
};
use coordinator_ark_escrow::{EntryEscrow, RefundSwap, VtxoScript};
use coordinator_escrow::ark::{psbt_hex, ArkEscrowSpend, RefundPurpose, MIN_REFUND_DEADLINE_SECS};
use dlctix::bitcoin::absolute::LockTime;
use dlctix::bitcoin::{Amount, OutPoint};
use log::{debug, info, warn};
use time::OffsetDateTime;
use uuid::Uuid;

use super::KeymeldRecovery;
use super::{ArkRefundState, Coordinator, KeymeldIntentDelete, TicketArkEscrow, TicketArkRefund};
use super::{PaidTicketRegistration, TicketRegistration};
use super::{RefundWriteOff, UnrefundedArkEscrow};
use crate::competitions::EntryStatus;
use crate::Error;
use crate::PaymentStatus;
use coordinator_infra::keymeld::{DlcKeygenSession, KeymeldError, ParticipantRegistrationData};
use std::collections::BTreeSet;

/// How long a refund's swap waits for its payment before the player may take it back. The
/// verifier bounds this too, so a swap minted with anything wilder is refused.
const SWAP_DEADLINE: Duration = Duration::from_secs(60 * 60);

/// A minted refund is replaced once its swap's deadline is this close beyond the soonest
/// deadline the verifier signs for, or its invoice this close to expiring: signing and paying
/// take a moment. Nothing was signed or paid for it yet.
const STALE_MARGIN: Duration = Duration::from_secs(5 * 60);
const INVOICE_MARGIN: Duration = Duration::from_secs(2 * 60);

/// A refund that keeps failing is minted again at most this often, so a player's Lightning
/// Address provider is not asked for a new invoice on every cleanup pass.
const REMINT_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How long a refund's payment may take before this gives up and retries later.
const REFUND_PAYMENT_TIMEOUT: Duration = Duration::from_secs(60);

/// Reports about a ticket's refund, by ticket.
pub(super) const REFUND_REPORTS: &str = "escrow refund";

/// What a minted refund notes while a queued batch intent holds its escrow and cannot be deleted.
/// Until it is, the refund keeps its swap: a new one would be refused too.
pub(super) const HELD_BY_INTENT: &str = "the escrow is held by a queued Arkade batch intent";

/// What a minted refund notes once its escrow's VTXO has expired on Arkade, which then refuses
/// to spend it offchain. The refund goes through a batch instead, once Arkade has swept the
/// escrow. After a recovery that failed, the note goes on with `: ` and why.
pub(super) const HELD_EXPIRED: &str = "the escrow's VTXO expired on Arkade";

/// How long a recovery that failed waits before it is tried again. Longer than a batch takes,
/// so that one whose outcome was lost has finished, or failed, by then.
const RECOVERY_RETRY: Duration = Duration::from_secs(10 * 60);

/// While its recoveries keep failing, a stale refund is minted again at most this often, so the
/// player's Lightning Address provider is not asked for an invoice every hour. Each remint in a
/// row doubles the wait, up to [`MAX_RECOVERY_REMINT_INTERVAL`]: a batch that fails on Arkade's
/// side, as when it cannot estimate its fee, fails as well for a fresh swap.
const RECOVERY_REMINT_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_RECOVERY_REMINT_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a stale refund whose recoveries keep failing waits to be minted again, after it was
/// minted again `remints` times in a row already.
pub(super) fn recovery_remint_interval(remints: u32) -> Duration {
    RECOVERY_REMINT_INTERVAL
        .saturating_mul(1 << remints.min(2))
        .min(MAX_RECOVERY_REMINT_INTERVAL)
}

/// What a refund that cannot finish without an operator says, when it is logged. Such a refund
/// may be written off without `force`.
const NEEDS_OPERATOR: &str = "it needs an operator";

/// Why a refund cannot be minted when its player gave no Lightning Address.
const NO_ADDRESS: &str = "the player gave no Lightning Address to refund to";

/// The longest reason a write-off keeps.
const MAX_WRITE_OFF_REASON: usize = 500;

/// Which refunds to write off: one ticket's, or every stuck one of a competition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOffTarget {
    Ticket(Uuid),
    Competition(Uuid),
}

/// A refund a write-off left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RefusedWriteOff {
    pub ticket_id: Uuid,
    pub why: String,
}

/// What a write-off did.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct WriteOffReport {
    pub written_off: Vec<RefundWriteOff>,
    pub refused: Vec<RefusedWriteOff>,
}

/// What a player is told about their refund.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TicketRefund {
    /// minted, submitting, submitted, paid, or settled.
    pub state: String,
    /// What the player is paid, after the swap service's fee.
    pub paid_sats: u64,
    /// The Arkade transaction that moved the escrow into the swap, or for an escrow that had
    /// expired, the commitment transaction of the batch that did.
    pub ark_txid: Option<String>,
    /// The invoice the refund pays, from the player's Lightning Address, and its payment hash:
    /// what the player's wallet shows the refund as. Empty for a refund written off before it
    /// was minted.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub invoice: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub payment_hash: String,
    /// Creation of the current refund swap, in UNIX seconds. A remint starts a new swap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    /// UNIX seconds.
    pub updated_at: i64,
    /// An operator wrote the refund off: it will not finish on its own, and is no longer owed.
    /// Its `state` is where it stopped, or `written_off` if it never started.
    #[serde(default)]
    pub written_off: bool,
}

/// The player of a paid ticket, and what Keymeld registers for them, or why it cannot.
struct RefundPlayer {
    ticket_id: Uuid,
    registration: Result<ParticipantRegistrationData, String>,
}

impl RefundPlayer {
    fn registration(&self) -> Result<&ParticipantRegistrationData, Error> {
        self.registration
            .as_ref()
            .map_err(|e| anyhow!("{e}").into())
    }
}

/// A funded escrow whose refund leaf is open.
struct Refundable {
    escrow: TicketArkEscrow,
    script: EntryEscrow,
    outpoint: OutPoint,
    sats: u64,
    refund: Option<TicketArkRefund>,
}

/// Where Arkade says an escrow's VTXO went.
enum EscrowSpend {
    Unspent,
    /// Into this refund's swap, by a submission whose checkpoint was never kept, so this
    /// process cannot tell whether it was finalized.
    ByRefund(dlctix::bitcoin::Txid),
    /// By something other than this refund.
    Elsewhere,
}

impl Coordinator {
    /// The refund of a player's own ticket, once their competition has one.
    pub async fn get_ticket_refund(
        &self,
        user_pubkey: String,
        competition_id: Uuid,
        ticket_id: Uuid,
    ) -> Result<Option<TicketRefund>, Error> {
        let ticket = self
            .competition_store
            .get_ticket(ticket_id)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => Error::NotFound("Ticket not found".into()),
                e => Error::from(e),
            })?;
        if ticket.competition_id != competition_id {
            return Err(Error::BadRequest(
                "Ticket does not belong to this competition".into(),
            ));
        }
        if ticket.reserved_by.as_deref() != Some(&user_pubkey) {
            return Err(Error::BadRequest("Ticket not reserved by this user".into()));
        }
        let (refund, written_off_at) = tokio::try_join!(
            self.competition_store.ticket_ark_refund(ticket_id),
            self.competition_store
                .ticket_ark_refund_written_off(ticket_id, &ticket.hash),
        )?;
        let Some(refund) = refund else {
            return Ok(written_off_at.map(|at| TicketRefund {
                state: "written_off".into(),
                paid_sats: 0,
                ark_txid: None,
                invoice: String::new(),
                payment_hash: String::new(),
                created_at: None,
                updated_at: at,
                written_off: true,
            }));
        };
        let escrow = self
            .competition_store
            .ticket_ark_escrow(ticket_id, &ticket.hash)
            .await?;
        let paid_sats = escrow
            .and_then(|escrow| escrow.vtxo_sats)
            .unwrap_or_default()
            .saturating_sub(refund.fee_sats);
        Ok(Some(TicketRefund {
            state: refund.state.as_str().into(),
            paid_sats,
            ark_txid: refund.ark_txid,
            invoice: refund.invoice,
            payment_hash: refund.payment_hash,
            created_at: Some(refund.created_at),
            updated_at: refund.updated_at,
            written_off: written_off_at.is_some(),
        }))
    }

    /// How far the escrow refunds of `competition_ids` have got, and when the first escrow
    /// not refunded yet opens for its refund, with their entry fees paid by held Lightning
    /// payments. The pages ask for the competitions they show.
    pub async fn refund_status(
        &self,
        competition_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, super::RefundProgress>, Error> {
        if competition_ids.is_empty() {
            return Ok(Default::default());
        }
        let (mut progress, trees, lightning) = tokio::try_join!(
            self.competition_store
                .ark_refund_progress(Some(competition_ids)),
            self.competition_store
                .unrefunded_ark_escrow_trees(competition_ids),
            self.competition_store
                .lightning_refund_progress(competition_ids),
        )?;
        for (competition_id, held) in lightning {
            let status = progress.entry(competition_id).or_default();
            status.held = held.held;
            status.released = held.released;
            status.settled = held.settled;
        }
        for (competition_id, tap_tree) in trees {
            let Some(status) = progress.get_mut(&competition_id) else {
                continue;
            };
            if let Some(opens_at) = refund_opens_at(&tap_tree) {
                status.opens_at = Some(status.opens_at.map_or(opens_at, |at| at.min(opens_at)));
            }
        }
        Ok(progress)
    }

    /// Write off the refunds of `target` that can never finish, so cleanup stops trying them
    /// and the pages stop counting them as owed. Nothing moves: the escrow stays where it is.
    ///
    /// A refund is stuck when its player never sent a registration, so nothing can sign it, or
    /// when cleanup last reported that it needs an operator. Any other refund still in progress
    /// is refused unless `force`. A settled refund, one already written off, an escrow a batch
    /// spent into its pool, and one whose competition may still run are always refused.
    ///
    /// For one ticket a refusal is an error; for a competition it is listed with the rest.
    pub async fn write_off_refunds(
        &self,
        target: WriteOffTarget,
        reason: &str,
        force: bool,
    ) -> Result<WriteOffReport, Error> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(Error::BadRequest("give a reason for the write-off".into()));
        }
        if reason.chars().count() > MAX_WRITE_OFF_REASON {
            return Err(Error::BadRequest(format!(
                "the reason is longer than {MAX_WRITE_OFF_REASON} characters"
            )));
        }
        let escrows = match target {
            WriteOffTarget::Ticket(ticket_id) => {
                let escrows = self
                    .competition_store
                    .unrefunded_ark_escrows(Some(ticket_id), None)
                    .await?;
                if escrows.is_empty() {
                    return Err(Error::NotFound(format!(
                        "ticket {ticket_id} has no funded escrow waiting for a refund"
                    )));
                }
                escrows
            }
            WriteOffTarget::Competition(competition_id) => {
                self.competition_store
                    .unrefunded_ark_escrows(None, Some(competition_id))
                    .await?
            }
        };
        let mut report = WriteOffReport::default();
        let mut written = Vec::new();
        for escrow in escrows {
            let ticket_id = escrow.ticket_id;
            if let Err(why) = self.may_write_off(&escrow, force) {
                report.refused.push(RefusedWriteOff { ticket_id, why });
                continue;
            }
            if !self
                .competition_store
                .write_off_ticket_ark_refund(
                    ticket_id,
                    escrow.ticket_hash.clone(),
                    reason.to_string(),
                    escrow.refund_state,
                )
                .await?
            {
                report.refused.push(RefusedWriteOff {
                    ticket_id,
                    why: "its refund is already written off".into(),
                });
                continue;
            }
            self.reported.clear(REFUND_REPORTS, ticket_id);
            written.push(ticket_id);
            info!(
                "Wrote off the refund of ticket {ticket_id} in competition {}: its escrow {} \
                 holds {} sats and will not be refunded ({reason})",
                escrow.competition_id,
                escrow.vtxo_outpoint.as_deref().unwrap_or("?"),
                escrow.vtxo_sats.unwrap_or_default(),
            );
        }
        report.written_off = self
            .competition_store
            .ark_refund_write_offs(None)
            .await?
            .into_iter()
            .filter(|write_off| written.contains(&write_off.ticket_id))
            .collect();
        if let WriteOffTarget::Ticket(ticket_id) = target {
            if let Some(refused) = report.refused.first() {
                return Err(Error::BadRequest(format!(
                    "the refund of ticket {ticket_id} was not written off: {}",
                    refused.why
                )));
            }
        }
        Ok(report)
    }

    /// The written-off refunds of `competition_id`, or of every competition.
    pub async fn refund_write_offs(
        &self,
        competition_id: Option<Uuid>,
    ) -> Result<Vec<RefundWriteOff>, Error> {
        Ok(self
            .competition_store
            .ark_refund_write_offs(competition_id.as_ref().map(std::slice::from_ref))
            .await?)
    }

    /// Whether an unrefunded escrow's refund may be written off, or why not.
    fn may_write_off(&self, escrow: &UnrefundedArkEscrow, force: bool) -> Result<(), String> {
        if let Some(reason) = &escrow.written_off {
            return Err(format!("its refund is already written off ({reason})"));
        }
        if escrow.pooled {
            let why = "a batch spent its escrow into the pool, so nothing is owed back";
            return Err(why.into());
        }
        if !escrow.ended {
            let why = "its competition has not been cancelled or failed, so nothing is owed back";
            return Err(why.into());
        }
        let never_registered = escrow.refund_state.is_none() && !escrow.registered;
        let needs_operator = self
            .reported
            .last(REFUND_REPORTS, escrow.ticket_id)
            .is_some_and(|problem| {
                problem.contains(NEEDS_OPERATOR) || problem.contains(NO_ADDRESS)
            });
        if never_registered || needs_operator || force {
            return Ok(());
        }
        Err(match escrow.refund_state {
            Some(state) => format!(
                "its refund is in progress ({}); --force writes it off anyway",
                state.as_str()
            ),
            None => "its player sent a registration, so cleanup can still refund it; --force \
                     writes it off anyway"
                .into(),
        })
    }

    /// Refund every funded escrow of a competition that will never kick off.
    ///
    /// Runs from the cleanup queue, so a refund that cannot finish now is retried later: a
    /// provider that is down, an escrow whose locktime has not passed, or a payment that failed.
    /// Each lasting problem is logged once per ticket.
    ///
    /// Arkade lists the escrows a pass needs to see in one listing. A refund that needed it and
    /// still could not go on waits longer each pass it fails, up to [`MAX_REFUND_BACKOFF`],
    /// before Arkade is asked about its escrow again.
    pub(super) async fn refund_ark_escrows(&self, competition_id: Uuid) {
        let Some(ark) = self.ark() else {
            return;
        };
        let escrows = match self
            .competition_store
            .refundable_ark_escrows(competition_id)
            .await
        {
            Ok(escrows) => escrows,
            Err(e) => {
                warn!("Cannot list the escrows of competition {competition_id} to refund: {e}");
                return;
            }
        };
        // arkd opens a refund leaf's locktime by the chain's time, which lags the clock. Checked
        // by the clock alone, a refund went out a little early and was refused
        // (FORFEIT_CLOSURE_LOCKED) until the blocks caught up.
        let now = match self
            .bitcoin
            .get_confirmed_blockchain_time(
                coordinator_infra::bitcoin::REQUIRED_CONFIRMATIONS_FOR_TIME,
            )
            .await
        {
            Ok(chain_time) => i64::try_from(chain_time)
                .unwrap_or(i64::MAX)
                .min(OffsetDateTime::now_utc().unix_timestamp()),
            Err(e) => {
                debug!("Cannot read the chain's time to refund competition {competition_id}: {e}");
                return;
            }
        };
        let mut open = Vec::new();
        for escrow in escrows {
            let ticket_id = escrow.ticket_id;
            match self.refundable(escrow, now).await {
                Ok(Some(refundable)) => open.push(refundable),
                Ok(None) => {}
                Err(e) => self.report_refund(ticket_id, &e.detail()),
            }
        }
        if open.is_empty() {
            return;
        }
        let players = match self.refund_players(competition_id).await {
            Ok(players) => players,
            Err(e) => {
                if self
                    .reported
                    .is_new(REFUND_REPORTS, competition_id, &e.detail())
                {
                    warn!(
                        "Cannot read the players of competition {competition_id} to refund: {}",
                        e.detail()
                    );
                }
                return;
            }
        };
        let signing = open.iter().any(needs_signing);
        let (session, late) = if signing {
            match self.refund_session(competition_id, &players).await {
                Ok((session, late)) => (Some(session), late),
                Err(e) => {
                    if self
                        .reported
                        .is_new(REFUND_REPORTS, competition_id, &e.detail())
                    {
                        warn!(
                            "Cannot sign the refunds of competition {competition_id}: {}",
                            e.detail()
                        );
                    }
                    (None, BTreeSet::new())
                }
            }
        } else {
            (None, BTreeSet::new())
        };
        let mut ready = Vec::new();
        for refundable in open {
            let ticket_id = refundable.escrow.ticket_id;
            let Some(player) = players.iter().find(|player| player.ticket_id == ticket_id) else {
                self.report_refund(
                    ticket_id,
                    &format!(
                        "its escrow {} holds {} sats, but its player never sent Keymeld the \
                         entry key to sign its refund with; it needs an operator \
                         (docs/ops/stuck-escrow-check.md)",
                        refundable.outpoint, refundable.sats
                    ),
                );
                continue;
            };
            // Without Keymeld nothing can be signed, and a refund is not minted, asking the
            // player's provider for an invoice, until it can be. The reason was logged above.
            if needs_signing(&refundable) && session.is_none() {
                continue;
            }
            if needs_signing(&refundable) && late.contains(&ticket_id) {
                self.report_refund(
                    ticket_id,
                    &format!(
                        "its escrow {} holds {} sats, but its ticket was counted after Keymeld \
                         was given the competition's roster, which cannot change, so Keymeld \
                         cannot sign its refund; it needs an operator \
                         (docs/ops/stuck-escrow-check.md)",
                        refundable.outpoint, refundable.sats
                    ),
                );
                continue;
            }
            if needs_signing(&refundable) && !self.refund_backoff.due(ticket_id, Instant::now()) {
                debug!("The refund of ticket {ticket_id} waits before Arkade is asked again");
                continue;
            }
            ready.push((refundable, player));
        }
        // A refund not yet spent into its swap reads its escrow from Arkade, before minting and
        // before spending. All of them share one listing: one or two each used to spend the
        // shared GetVtxos budget on a single competition's refunds, starving the rest of them.
        let addresses: Vec<String> = ready
            .iter()
            .filter(|(refundable, _)| needs_signing(refundable))
            .map(|(refundable, _)| refundable.escrow.escrow_address.clone())
            .collect();
        let listing = if addresses.is_empty() {
            Ok(Vec::new())
        } else {
            coordinator_ark::indexer_budget::payment(ark.transport.vtxos(addresses))
                .await
                .map_err(|e| format!("Arkade will not list the escrow's VTXOs: {e}"))
        };
        for (refundable, player) in ready {
            let ticket_id = refundable.escrow.ticket_id;
            let listed = needs_signing(&refundable);
            let listing = match &listing {
                Ok(vtxos) => vtxos.as_slice(),
                // A listing refused says nothing about the escrow, so the next pass asks again.
                Err(e) if listed => {
                    self.report_refund(ticket_id, e);
                    continue;
                }
                Err(_) => &[],
            };
            match self
                .refund_ark_escrow(ark, session.as_ref(), refundable, player, listing)
                .await
            {
                Ok(()) => {
                    self.refund_backoff.clear(ticket_id);
                    self.reported.clear(REFUND_REPORTS, ticket_id);
                    info!("Refunded the escrow of ticket {ticket_id}");
                }
                Err(e) => {
                    if listed {
                        self.refund_backoff.failed(ticket_id, Instant::now());
                    }
                    self.report_refund(ticket_id, &e.detail());
                }
            }
        }
    }

    /// Log why a ticket's refund cannot finish yet, once until the reason changes.
    fn report_refund(&self, ticket_id: Uuid, problem: &str) {
        if self.reported.is_new(REFUND_REPORTS, ticket_id, problem) {
            warn!("Cannot refund the escrow of ticket {ticket_id} yet: {problem}");
        } else {
            debug!("The escrow of ticket {ticket_id} is still not refunded: {problem}");
        }
    }

    /// The players of a competition's paid tickets, and what Keymeld registers for each: an
    /// entry's registration, or for a ticket never used for an entry, the one its player sent
    /// before paying. An unpaid ticket's is never included.
    async fn refund_players(&self, competition_id: Uuid) -> Result<Vec<RefundPlayer>, Error> {
        let mut players = Vec::new();
        for entry in self
            .competition_store
            .get_competition_entries(competition_id, vec![EntryStatus::Paid])
            .await?
        {
            let registration = self
                .keymeld_registration(&entry)
                .await
                .map_err(|e| format!("entry {} cannot be registered with Keymeld: {e}", entry.id));
            players.push(RefundPlayer {
                ticket_id: entry.ticket_id,
                registration,
            });
        }
        for ticket in self
            .competition_store
            .paid_ticket_registrations(competition_id)
            .await?
        {
            players.push(RefundPlayer {
                ticket_id: ticket.ticket_id,
                registration: ticket_registration(&ticket).map_err(|e| {
                    format!(
                        "ticket {}'s registration cannot be registered with Keymeld: {e}",
                        ticket.ticket_id
                    )
                }),
            });
        }
        Ok(players)
    }

    /// The competition's Keymeld session, with every paid ticket's player registered in it, and
    /// the tickets that were counted too late to join it.
    ///
    /// Entries are registered when a competition's contract is built, so one that died before
    /// registered none. Registering is idempotent, so this repeats safely on every pass.
    ///
    /// Keymeld is sent the roster with the first refund it signs, and it cannot change after
    /// that. So no refund is signed while a ticket's invoice can still be paid: that player
    /// would be left out. A ticket counted after the roster was sent is returned, to be left for
    /// an operator; any other failure to register stops every refund until the next pass, so a
    /// passing fault cannot leave a player out.
    async fn refund_session(
        &self,
        competition_id: Uuid,
        players: &[RefundPlayer],
    ) -> Result<(DlcKeygenSession, BTreeSet<Uuid>), Error> {
        let payable = self
            .competition_store
            .payable_ticket_count(competition_id)
            .await
            .map_err(|e| anyhow!("Cannot read the competition's unpaid tickets: {e}"))?;
        if payable > 0 {
            return Err(anyhow!(
                "{payable} of its tickets can still be paid, and Keymeld's roster cannot change \
                 once it signs a refund, so the refunds wait for those invoices to expire"
            )
            .into());
        }
        let mut stored = self
            .competition_store
            .get_keymeld_session(competition_id)
            .await
            .map_err(|e| anyhow!("Cannot load the competition's Keymeld session: {e}"))?;
        if stored.is_none() {
            // A queued competition, or a pool that never got its session, has its players'
            // deposits registered in a session made for their refunds. Every ticket that can be
            // paid is paid by now, so its members are final.
            let members = players
                .iter()
                .filter_map(|player| {
                    let registration = player.registration.as_ref().ok()?;
                    Some((player.ticket_id, registration.context.enclave_id))
                })
                .collect();
            if self
                .make_queued_refund_session(competition_id, members)
                .await?
                .is_some()
            {
                stored = self
                    .competition_store
                    .get_keymeld_session(competition_id)
                    .await
                    .map_err(|e| anyhow!("Cannot load the competition's Keymeld session: {e}"))?;
            }
        }
        let stored = stored.context("the competition has no Keymeld session")?;
        let session = self.restore_keymeld_session(&stored)?;
        let manifest = &session.authorization_manifest.manifest;
        let mut late = BTreeSet::new();
        for player in players {
            // A session of key deposits names its members when it is made, so a ticket it
            // does not name cannot join it; it cannot sign for this ticket.
            if manifest.deposit_scope.is_some()
                && !manifest
                    .participant_verifiers
                    .contains_key(&keymeld_sdk::UserId::from(player.ticket_id))
            {
                late.insert(player.ticket_id);
                continue;
            }
            match self
                .keymeld
                .register_participant(
                    &session,
                    keymeld_sdk::UserId::from(player.ticket_id),
                    player.registration()?,
                )
                .await
            {
                Ok(()) => {}
                Err(KeymeldError::RosterFixed(_)) => {
                    late.insert(player.ticket_id);
                }
                Err(e) => {
                    return Err(anyhow!(
                        "Keymeld will not register the player of ticket {}: {e}",
                        player.ticket_id
                    )
                    .into())
                }
            }
        }
        Ok((session, late))
    }

    /// Carry one escrow's refund as far as it can go now.
    ///
    /// `listing` is what Arkade listed at the escrows' addresses on this pass. A refund not yet
    /// spent into its swap reads its escrow from it, before minting and again before spending,
    /// so minting never leaves the spend waiting for a listing of its own.
    async fn refund_ark_escrow(
        &self,
        ark: &super::Arkade,
        session: Option<&DlcKeygenSession>,
        refundable: Refundable,
        player: &RefundPlayer,
        listing: &[coordinator_ark::VirtualTxOutPoint],
    ) -> Result<(), Error> {
        let Refundable {
            escrow,
            script,
            outpoint,
            sats,
            refund,
        } = refundable;
        let mut refund = match refund {
            Some(refund) => refund,
            None => {
                // Nothing was ever submitted for this escrow, so it must still be unspent.
                let listed = listed_escrow(listing, outpoint)?;
                if listed.is_spent {
                    return Err(anyhow!(
                        "its escrow {outpoint} was spent by something other than a refund; \
                         it needs an operator"
                    )
                    .into());
                }
                // Nor is anything minted for an expired escrow until Arkade has swept it:
                // until then nothing could pay the invoice the player's provider would be
                // asked for.
                if expired_on_arkade(&listed) && !listed.is_swept {
                    return Err(awaiting_sweep(outpoint, sats, &listed));
                }
                let refund = self
                    .mint_refund(
                        ark,
                        session.context("the refund needs Keymeld")?,
                        &escrow,
                        player,
                        &script,
                        sats,
                    )
                    .await?;
                self.competition_store
                    .store_ticket_ark_refund(refund.clone())
                    .await?;
                refund
            }
        };

        match refund.state {
            ArkRefundState::Minted => {
                let mut swap = self.refund_swap(ark, &refund).await?;
                let mut built = build(ark, &script, outpoint, sats, &swap)?;
                let listed = listed_escrow(listing, outpoint)?;
                match escrow_spend(&listed, &built) {
                    EscrowSpend::Unspent => {
                        let session = session.context("the refund needs Keymeld, see above")?;
                        let input = EscrowInput {
                            escrow: script.clone(),
                            outpoint,
                            amount: Amount::from_sat(sats),
                        };
                        // Expiry does not pass, so once Arkade has refused the escrow for it,
                        // the refund goes through a batch whatever the listing says.
                        if expired_on_arkade(&listed) || held_expired(&refund) {
                            refund = self
                                .recover_refund(
                                    ark, session, &escrow, &input, player, &listed, refund, swap,
                                )
                                .await?;
                        } else {
                            // Arkade refuses the refund while the intent holds the escrow, so
                            // it is freed before a stale refund is minted again.
                            if refund.error.as_deref() == Some(HELD_BY_INTENT) {
                                self.delete_held_intent(ark, session, &escrow, &input)
                                    .await?;
                            }
                            if self.is_stale(&refund, &swap, Duration::ZERO)? {
                                refund = self
                                    .remint_refund(
                                        ark,
                                        session,
                                        &escrow,
                                        player,
                                        &script,
                                        sats,
                                        &refund,
                                        REMINT_INTERVAL,
                                        0,
                                    )
                                    .await?;
                                swap = self.refund_swap(ark, &refund).await?;
                                built = build(ark, &script, outpoint, sats, &swap)?;
                            }
                            self.submit_refund(
                                ark, session, &escrow, &input, &swap, &built, &refund,
                            )
                            .await?;
                        }
                    }
                    // Either way the player is not paid: paying for a swap the service may
                    // never be able to claim could pay them twice.
                    EscrowSpend::ByRefund(ark_txid) => {
                        return Err(anyhow!(
                            "its escrow {outpoint} went into its refund in {ark_txid}, but \
                             the refund's checkpoint was not kept, so whether Arkade \
                             finalized it is unknown; it needs an operator"
                        )
                        .into());
                    }
                    EscrowSpend::Elsewhere => {
                        // A batch that recovered the escrow may have finished after this
                        // process stopped following it. It paid this refund's swap, or the
                        // escrow went somewhere else.
                        if self.is_stale(&refund, &swap, Duration::ZERO)? {
                            return Err(anyhow!(
                                "its escrow {outpoint} was spent elsewhere, and its minted refund \
                                 swap is already stale; refusing to pay over Lightning without an \
                                 operator check"
                            )
                            .into());
                        }
                        let Some(commitment) =
                            self.recovered_into(ark, &listed, &swap, sats).await?
                        else {
                            return Err(anyhow!(
                                "its escrow {outpoint} was spent by something other than its \
                                 refund; it needs an operator"
                            )
                            .into());
                        };
                        info!(
                            "The expired escrow of ticket {} was recovered into its swap by \
                             the batch of commitment {commitment}",
                            escrow.ticket_id
                        );
                        self.competition_store
                            .advance_ticket_ark_refund(
                                escrow.ticket_id,
                                ArkRefundState::Submitted,
                                Some(commitment.to_string()),
                                None,
                                None,
                            )
                            .await?;
                    }
                }
            }
            ArkRefundState::Submitting => self.resume_refund(ark, &escrow, &refund).await?,
            ArkRefundState::Submitted | ArkRefundState::Paid | ArkRefundState::Settled => {}
        }
        if refund.state != ArkRefundState::Settled {
            self.pay_refund(ark, &refund, sats).await?;
        }
        Ok(())
    }

    /// The escrow's funded VTXO, once its refund leaf has opened; `None` until then.
    async fn refundable(
        &self,
        escrow: TicketArkEscrow,
        now: i64,
    ) -> Result<Option<Refundable>, Error> {
        let script = entry_escrow(&escrow)?;
        let LockTime::Seconds(open_at) = script.terms().refund_locktime else {
            return Err(anyhow!("The escrow's refund locktime is not a timestamp").into());
        };
        let open_at = i64::from(open_at.to_consensus_u32());
        if now < open_at {
            debug!(
                "The refund leaf of ticket {}'s escrow opens at {open_at}",
                escrow.ticket_id
            );
            return Ok(None);
        }
        let outpoint = escrow
            .vtxo_outpoint
            .as_deref()
            .context("the escrow has no funded VTXO")?
            .parse()
            .map_err(|e| anyhow!("The escrow's VTXO outpoint is invalid: {e}"))?;
        let sats = escrow
            .vtxo_sats
            .context("the escrow has no recorded value")?;
        let refund = self
            .competition_store
            .ticket_ark_refund(escrow.ticket_id)
            .await
            .map_err(|e| anyhow!("Cannot read the refund: {e}"))?;
        Ok(Some(Refundable {
            escrow,
            script,
            outpoint,
            sats,
            refund,
        }))
    }

    /// Resolve the player's Lightning Address, and mint the swap that pays it.
    async fn mint_refund(
        &self,
        ark: &super::Arkade,
        session: &DlcKeygenSession,
        escrow: &TicketArkEscrow,
        player: &RefundPlayer,
        escrow_script: &EntryEscrow,
        sats: u64,
    ) -> Result<TicketArkRefund, Error> {
        // The coordinator never authenticates the recipient by copying LNURL metadata.
        // Keymeld resolves the exact invoice and persists its policy-bound signature first.
        let _ = player
            .registration()?
            .payout_policy
            .as_ref()
            .and_then(|policy| policy.automatic_lightning_address.as_ref())
            .context(NO_ADDRESS)?;
        let fee_sats = ark.max_refund_fee_sats.min(sats.saturating_sub(1));
        let owed_sats = sats
            .checked_sub(fee_sats)
            .filter(|owed| *owed > 0)
            .context("the refund fee leaves the player nothing")?;
        let authenticated = self
            .keymeld
            .request_ark_refund_invoice(
                session,
                keymeld_sdk::UserId::from(escrow.ticket_id),
                owed_sats,
            )
            .await
            .map_err(|e| anyhow!("Cannot authenticate the refund invoice: {e}"))?;
        let invoice: lightning_invoice::Bolt11Invoice = authenticated
            .parse()
            .map_err(|e| anyhow!("The authenticated refund invoice is invalid: {e}"))?;
        let payment_hash = hex::encode(invoice.payment_hash().as_ref() as &[u8]);
        let deadline = u32::try_from(
            OffsetDateTime::now_utc().unix_timestamp() + SWAP_DEADLINE.as_secs() as i64,
        )
        .map_err(|_| anyhow!("The clock is out of range"))?;
        let minted = ark
            .swaps
            .mint_refund(
                &payment_hash,
                sats,
                &escrow_script.terms().player.to_string(),
                deadline,
            )
            .await
            .map_err(|e| anyhow!("ark-swapd cannot mint the refund's swap: {e}"))?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        debug!(
            "Minted swap {} to refund the escrow of ticket {}",
            minted.id, escrow.ticket_id
        );
        Ok(TicketArkRefund {
            ticket_id: escrow.ticket_id,
            refund_id: minted.id,
            invoice: invoice.to_string(),
            payment_hash,
            fee_sats,
            state: ArkRefundState::Minted,
            ark_txid: None,
            checkpoint_psbt: None,
            error: None,
            created_at: now,
            updated_at: now,
            recovery_remints: 0,
        })
    }

    /// Whether a minted refund can no longer be signed: the verifier signs only for a swap
    /// whose deadline is at least `MIN_REFUND_DEADLINE_SECS` away, and an unexpired invoice.
    ///
    /// `within` is how long spending the escrow may take before the invoice is paid: nothing
    /// for an offchain spend, and a batch for a recovery. An invoice that expired meanwhile
    /// could not be paid, and a refund past `Minted` is never minted again.
    fn is_stale(
        &self,
        refund: &TicketArkRefund,
        swap: &RefundSwap,
        within: Duration,
    ) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc().unix_timestamp().max(0) as u64 + within.as_secs();
        let soonest_deadline = now + u64::from(MIN_REFUND_DEADLINE_SECS) + STALE_MARGIN.as_secs();
        let LockTime::Seconds(deadline) = swap.terms().deadline else {
            return Err(anyhow!("The refund's swap deadline is not a timestamp").into());
        };
        let invoice: lightning_invoice::Bolt11Invoice = refund
            .invoice
            .parse()
            .map_err(|e| anyhow!("The refund's invoice is invalid: {e}"))?;
        Ok(u64::from(deadline.to_consensus_u32()) < soonest_deadline
            || invoice.would_expire(Duration::from_secs(now + INVOICE_MARGIN.as_secs())))
    }

    /// Replace a stale minted refund with a new swap and invoice, once `interval` has passed
    /// since it was minted. The new one records `recovery_remints`.
    ///
    /// Nothing was spent or paid for the stale one: a minted refund's escrow is unspent. Its
    /// swap at `ark-swapd` retires by itself at its deadline.
    #[allow(clippy::too_many_arguments)]
    async fn remint_refund(
        &self,
        ark: &super::Arkade,
        session: &DlcKeygenSession,
        escrow: &TicketArkEscrow,
        player: &RefundPlayer,
        escrow_script: &EntryEscrow,
        sats: u64,
        stale: &TicketArkRefund,
        interval: Duration,
        recovery_remints: u32,
    ) -> Result<TicketArkRefund, Error> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        if now < stale.created_at + interval.as_secs() as i64 {
            return Err(anyhow!(
                "its minted refund went stale before its escrow could be spent; it is minted \
                 again from {}",
                stale.created_at + interval.as_secs() as i64
            )
            .into());
        }
        let fresh = TicketArkRefund {
            recovery_remints,
            ..self
                .mint_refund(ark, session, escrow, player, escrow_script, sats)
                .await?
        };
        if !self
            .competition_store
            .replace_minted_ticket_ark_refund(stale.refund_id, fresh.clone())
            .await?
        {
            return Err(anyhow!("its refund moved on while it was minted again").into());
        }
        info!(
            "Minted the refund of ticket {} again: swap {} replaces {}, which went stale unspent",
            escrow.ticket_id, fresh.refund_id, stale.refund_id
        );
        Ok(fresh)
    }

    /// The swap a refund pays, as `ark-swapd` minted it.
    async fn refund_swap(
        &self,
        ark: &super::Arkade,
        refund: &TicketArkRefund,
    ) -> Result<RefundSwap, Error> {
        let minted = ark
            .swaps
            .refund(refund.refund_id)
            .await
            .map_err(|e| anyhow!("ark-swapd cannot recall the refund's swap: {e}"))?;
        let tap_tree = hex::decode(&minted.swap_tap_tree)
            .map_err(|e| anyhow!("The swap's tap tree is not hex: {e}"))?;
        RefundSwap::from_vtxo_script(
            &VtxoScript::decode_tap_tree(&tap_tree)
                .map_err(|e| anyhow!("The swap's tap tree is invalid: {e}"))?,
        )
        .map_err(|e| anyhow!("The swap's leaves are not a refund swap: {e}").into())
    }

    /// Spend the escrow into its swap, with Keymeld signing as the player.
    #[allow(clippy::too_many_arguments)]
    async fn submit_refund(
        &self,
        ark: &super::Arkade,
        session: &DlcKeygenSession,
        escrow: &TicketArkEscrow,
        input: &EscrowInput,
        swap: &RefundSwap,
        built: &RefundTransactions,
        refund: &TicketArkRefund,
    ) -> Result<(), Error> {
        let escrow_script = &input.escrow;
        let user = keymeld_sdk::UserId::from(escrow.ticket_id);
        let spend = |purpose| ArkEscrowSpend::Refund {
            purpose,
            ark_psbt: psbt_hex(&built.ark),
            checkpoint_psbt: psbt_hex(&built.checkpoint),
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        };

        // The server co-signs between the two signatures, so the Ark transaction goes first.
        let mut ark_tx = built.ark.clone();
        let signature = self
            .keymeld
            .sign_ark_refund(
                session,
                user.clone(),
                spend(RefundPurpose::ArkTransaction),
                refund.invoice.clone(),
                refund.fee_sats,
            )
            .await
            .map_err(|e| anyhow!("Keymeld will not sign the refund: {e}"))?;
        coordinator_ark::sign_refund_ark_tx(&mut ark_tx, escrow_script.terms().player, signature)
            .map_err(|e| anyhow!("Cannot place the refund's signature: {e}"))?;
        let checkpoints = vec![built.checkpoint.clone()];
        let submitted = match ark
            .transport
            .submit_offchain(ark_tx.clone(), checkpoints.clone())
            .await
        {
            // A kickoff's batch intent holds the escrow. Deleting it moves nothing, and Arkade
            // still lets the escrow be spent once, so the refund signed above goes in again.
            Err(e) if e.is_vtxo_already_registered() => {
                self.delete_held_intent(ark, session, escrow, input).await?;
                let resubmitted = ark.transport.submit_offchain(ark_tx, checkpoints).await;
                if resubmitted
                    .as_ref()
                    .is_err_and(coordinator_ark::Error::is_vtxo_already_registered)
                {
                    self.note_held(escrow.ticket_id).await?;
                }
                resubmitted
            }
            submitted => submitted,
        };
        if let Err(e) = &submitted {
            if e.is_server_fault() {
                self.arkade_health
                    .failed(&e.to_string(), OffsetDateTime::now_utc());
            }
        }
        let submitted = match submitted {
            // The escrow's VTXO expired, perhaps since it was listed. No swap or signature
            // changes that, so the refund is noted as held, and goes through a batch from
            // the next pass on.
            Err(e) if e.is_vtxo_recoverable() => {
                self.note_expired(escrow.ticket_id, None).await?;
                return Err(anyhow!(
                    "its escrow {} holds {} sats, but its VTXO expired on Arkade, which will \
                     not spend it offchain ({e}); it is recovered in a batch instead",
                    input.outpoint,
                    input.amount.to_sat(),
                )
                .into());
            }
            submitted => submitted.map_err(|e| anyhow!("Arkade will not take the refund: {e}"))?,
        };

        let mut checkpoint = coordinator_ark::verify_server_offchain_submission(
            escrow_script.terms().server,
            built,
            &submitted,
        )
        .map_err(|e| anyhow!("Arkade returned an invalid refund submission: {e}"))?;
        let signature = self
            .keymeld
            .sign_ark_refund(
                session,
                user,
                spend(RefundPurpose::Checkpoint),
                refund.invoice.clone(),
                refund.fee_sats,
            )
            .await
            .map_err(|e| anyhow!("Keymeld will not sign the refund's checkpoint: {e}"))?;
        coordinator_ark::sign_refund_checkpoint(
            &mut checkpoint,
            escrow_script.terms().player,
            signature,
        )
        .map_err(|e| anyhow!("Cannot place the checkpoint's signature: {e}"))?;
        let ark_txid = built.ark.unsigned_tx.compute_txid();
        // Only the escrow's owner can sign this checkpoint, so it is kept before finalizing:
        // an interruption here finishes from it rather than signing the escrow again.
        self.competition_store
            .advance_ticket_ark_refund(
                escrow.ticket_id,
                ArkRefundState::Submitting,
                Some(ark_txid.to_string()),
                Some(psbt_hex(&checkpoint)),
                None,
            )
            .await?;
        self.finalize_refund(ark, escrow.ticket_id, ark_txid, checkpoint)
            .await?;
        info!(
            "Refunded the escrow of ticket {} into its swap in {ark_txid}",
            escrow.ticket_id
        );
        Ok(())
    }

    /// Delete the queued batch intent that holds the escrow, with a proof over this escrow alone.
    ///
    /// Keymeld signs as the player and the coordinator with its own key, each over the escrow's
    /// funding leaf; the proof pays nothing. Arkade deletes the whole intent, freeing the other
    /// escrows it held too. If it cannot be deleted, the refund notes that its escrow is held.
    async fn delete_held_intent(
        &self,
        ark: &super::Arkade,
        session: &DlcKeygenSession,
        escrow: &TicketArkEscrow,
        input: &EscrowInput,
    ) -> Result<(), Error> {
        let player = KeymeldIntentDelete {
            keymeld: self.keymeld.as_ref(),
            session,
            user: keymeld_sdk::UserId::from(escrow.ticket_id),
        };
        let coordinator = KeypairSigner::new([self.escrow_keypair()?]);
        match coordinator_ark::delete_escrow_intent(
            ark.transport.as_ref(),
            input,
            &player,
            &coordinator,
        )
        .await
        {
            Ok(deleted) => {
                if deleted {
                    info!(
                        "Deleted the Arkade batch intent that held the escrow of ticket {}",
                        escrow.ticket_id
                    );
                }
                self.competition_store
                    .note_minted_ticket_ark_refund(escrow.ticket_id, None)
                    .await?;
                Ok(())
            }
            Err(e) => {
                self.note_held(escrow.ticket_id).await?;
                Err(anyhow!(
                    "its escrow {} is held by an Arkade batch intent that cannot be deleted \
                     yet, so its refund waits with the swap it has: {e}",
                    input.outpoint
                )
                .into())
            }
        }
    }

    /// Note that a queued batch intent holds the minted refund's escrow.
    async fn note_held(&self, ticket_id: Uuid) -> Result<(), Error> {
        Ok(self
            .competition_store
            .note_minted_ticket_ark_refund(ticket_id, Some(HELD_BY_INTENT.into()))
            .await?)
    }

    /// Note that the minted refund's escrow expired on Arkade, and why its recovery failed if
    /// one did.
    async fn note_expired(&self, ticket_id: Uuid, failure: Option<&str>) -> Result<(), Error> {
        let note = match failure {
            Some(failure) => format!("{HELD_EXPIRED}: {failure}"),
            None => HELD_EXPIRED.into(),
        };
        Ok(self
            .competition_store
            .note_minted_ticket_ark_refund(ticket_id, Some(note))
            .await?)
    }

    /// Refund an escrow whose VTXO expired, in a batch: the offchain refund's swap receives the
    /// escrow's value as a new VTXO, and the refund is then paid and claimed like any other.
    ///
    /// Returns the refund that was recovered, which is a fresh one if the one given was stale.
    #[allow(clippy::too_many_arguments)]
    async fn recover_refund(
        &self,
        ark: &super::Arkade,
        session: &DlcKeygenSession,
        escrow: &TicketArkEscrow,
        input: &EscrowInput,
        player: &RefundPlayer,
        listed: &coordinator_ark::VirtualTxOutPoint,
        mut refund: TicketArkRefund,
        mut swap: RefundSwap,
    ) -> Result<TicketArkRefund, Error> {
        let ticket_id = escrow.ticket_id;
        let (outpoint, sats) = (input.outpoint, input.amount.to_sat());
        // Arkade gives an expired VTXO's value back without more ado only once it has swept
        // its coins. Until then a batch would want a forfeit, which only a kickoff signs.
        if !listed.is_swept {
            if !held_expired(&refund) {
                self.note_expired(ticket_id, None).await?;
            }
            return Err(awaiting_sweep(outpoint, sats, listed));
        }
        // A recovery that failed waits before the next one, and says the same meanwhile.
        let failed = failed_recovery(&refund).map(str::to_owned);
        if let Some(failure) = &failed {
            let retry_at = refund.updated_at + RECOVERY_RETRY.as_secs() as i64;
            if OffsetDateTime::now_utc().unix_timestamp() < retry_at {
                return Err(anyhow!("{failure}").into());
            }
        }
        // The invoice is paid only after the batch, which can take as long as this waits for
        // one. A swap or invoice that would not last that long is replaced first.
        let info = ark.server.info();
        let config = KickoffConfig::for_server(info);
        if self.is_stale(&refund, &swap, config.timeout)? {
            let (interval, remints) = match failed {
                Some(_) => (
                    recovery_remint_interval(refund.recovery_remints),
                    refund.recovery_remints.saturating_add(1),
                ),
                None => (REMINT_INTERVAL, 0),
            };
            refund = self
                .remint_refund(
                    ark,
                    session,
                    escrow,
                    player,
                    &input.escrow,
                    sats,
                    &refund,
                    interval,
                    remints,
                )
                .await?;
            swap = self.refund_swap(ark, &refund).await?;
        }

        let signer = KeymeldRecovery {
            keymeld: self.keymeld.as_ref(),
            session,
            user: keymeld_sdk::UserId::from(ticket_id),
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
            invoice: refund.invoice.clone(),
            fee_sats: refund.fee_sats,
        };
        let coordinator = KeypairSigner::new([self.escrow_keypair()?]);
        let recovered = coordinator_ark::recover_escrow(
            ark.transport.as_ref(),
            info,
            input,
            &swap,
            &signer,
            &coordinator,
            &config,
        )
        .await;
        self.arkade_health.record(&recovered);
        match recovered {
            Ok(recovery) => {
                info!(
                    "Recovered the expired escrow of ticket {ticket_id} into its swap, as {} \
                     in batch {} (commitment {})",
                    recovery.swap_vtxo, recovery.batch_id, recovery.commitment_txid
                );
                self.competition_store
                    .advance_ticket_ark_refund(
                        ticket_id,
                        ArkRefundState::Submitted,
                        Some(recovery.commitment_txid.to_string()),
                        None,
                        None,
                    )
                    .await?;
                Ok(refund)
            }
            Err(e) => {
                let failure = format!(
                    "its escrow {outpoint} holds {sats} sats and its VTXO expired on Arkade; \
                     recovering it in a batch failed, and is tried again: {e}"
                );
                self.note_expired(ticket_id, Some(&failure)).await?;
                Err(anyhow!(failure).into())
            }
        }
    }

    /// The commitment transaction of the batch that recovered the escrow into `swap`, if one
    /// did: Arkade lists the escrow as settled by it, and a VTXO of that batch worth the
    /// escrow at the swap's address.
    ///
    /// That VTXO is all the swap service needs to claim once the player is paid, so the refund
    /// can go on from there.
    async fn recovered_into(
        &self,
        ark: &super::Arkade,
        listed: &coordinator_ark::VirtualTxOutPoint,
        swap: &RefundSwap,
        sats: u64,
    ) -> Result<Option<dlctix::bitcoin::Txid>, Error> {
        let Some(commitment) = listed.settled_by else {
            return Ok(None);
        };
        let expected_script = swap.script_pubkey();
        let address = swap
            .address(ark.server.hrp())
            .map_err(|e| anyhow!("The swap has no Ark address: {e}"))?
            .encode();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let paid = coordinator_ark::indexer_budget::payment(ark.transport.vtxos(vec![address]))
            .await
            .map_err(|e| anyhow!("Arkade will not list the swap's VTXOs: {e}"))?
            .into_iter()
            .any(|vtxo| {
                !vtxo.is_spent
                    && !vtxo.is_swept
                    && !vtxo.is_unrolled
                    && vtxo.expires_at > now
                    && vtxo.script == expected_script
                    && vtxo.amount.to_sat() == sats
                    && vtxo.commitment_txids.contains(&commitment)
            });
        Ok(paid.then_some(commitment))
    }

    /// Finish a submitted refund, and record that its escrow is spent.
    async fn finalize_refund(
        &self,
        ark: &super::Arkade,
        ticket_id: Uuid,
        ark_txid: dlctix::bitcoin::Txid,
        checkpoint: dlctix::bitcoin::Psbt,
    ) -> Result<(), Error> {
        let finalized = ark
            .transport
            .finalize_offchain(ark_txid, vec![checkpoint])
            .await;
        self.arkade_health.record(&finalized);
        finalized.map_err(|e| anyhow!("Arkade will not finalize the refund: {e}"))?;
        self.competition_store
            .advance_ticket_ark_refund(ticket_id, ArkRefundState::Submitted, None, None, None)
            .await?;
        Ok(())
    }

    /// Carry on a refund that was interrupted while Arkade had it.
    ///
    /// Its checkpoint is signed only by the escrow's owner and was kept with the Ark
    /// transaction's id, so the refund finishes from it rather than signing again.
    async fn resume_refund(
        &self,
        ark: &super::Arkade,
        escrow: &TicketArkEscrow,
        refund: &TicketArkRefund,
    ) -> Result<(), Error> {
        let (Some(txid), Some(psbt)) = (&refund.ark_txid, &refund.checkpoint_psbt) else {
            return Err(anyhow!("its refund was submitted without keeping its checkpoint").into());
        };
        let txid = txid
            .parse()
            .map_err(|e| anyhow!("The refund's Arkade transaction id is invalid: {e}"))?;
        let checkpoint = hex::decode(psbt)
            .ok()
            .and_then(|bytes| dlctix::bitcoin::Psbt::deserialize(&bytes).ok())
            .context("the refund's kept checkpoint is invalid")?;
        self.finalize_refund(ark, escrow.ticket_id, txid, checkpoint)
            .await
    }

    /// Pay the player, and give `ark-swapd` the preimage that claims the swap.
    ///
    /// The payment is looked up rather than trusted to the send, so a refund resumed after a
    /// restart finds the proof of a payment already made instead of paying again.
    async fn pay_refund(
        &self,
        ark: &super::Arkade,
        refund: &TicketArkRefund,
        sats: u64,
    ) -> Result<(), Error> {
        let hash = coordinator_infra::lightning::extract_payment_hash_from_invoice(&refund.invoice)
            .map_err(|e| anyhow!("The refund's invoice has no payment hash: {e}"))?;
        let owed = sats.saturating_sub(refund.fee_sats);
        if !matches!(
            self.ln.lookup_payment(&hash).await.map(|paid| paid.status),
            Ok(PaymentStatus::Succeeded)
        ) {
            self.ln
                .send_payment(
                    refund.invoice.clone(),
                    owed,
                    REFUND_PAYMENT_TIMEOUT.as_secs(),
                    refund.fee_sats,
                )
                .await
                .map_err(|e| anyhow!("Cannot pay the player's refund: {e}"))?;
        }
        let settled = self
            .ln
            .lookup_payment(&hash)
            .await
            .map_err(|e| anyhow!("Cannot look up the refund's payment: {e}"))?;
        if settled.status != PaymentStatus::Succeeded {
            return Err(anyhow!("the refund's payment has not settled").into());
        }
        let preimage = settled
            .payment_preimage
            .context("LND returned no proof of the refund's payment")?;
        self.competition_store
            .advance_ticket_ark_refund(refund.ticket_id, ArkRefundState::Paid, None, None, None)
            .await?;
        let preimage: [u8; 32] = hex::decode(&preimage)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .context("the payment proof is not 32 bytes")?;
        ark.swaps
            .refund_paid(refund.refund_id, &preimage)
            .await
            .map_err(|e| anyhow!("ark-swapd cannot claim the refund's swap: {e}"))?;
        self.competition_store
            .advance_ticket_ark_refund(refund.ticket_id, ArkRefundState::Settled, None, None, None)
            .await?;
        Ok(())
    }
}

/// What Keymeld registers for a paid ticket never used for an entry: the registration its player
/// sent before paying, with the payout policy they accepted for the ticket.
fn ticket_registration(
    ticket: &PaidTicketRegistration,
) -> Result<ParticipantRegistrationData, serde_json::Error> {
    let sent: TicketRegistration = serde_json::from_str(&ticket.registration)?;
    Ok(ParticipantRegistrationData {
        encrypted_private_key: sent.encrypted_keymeld_private_key,
        public_key: sent.ephemeral_pubkey,
        auth_pubkey: sent.keymeld_auth_pubkey,
        context: sent.keymeld_registration_context,
        payout_policy: ticket
            .payout_policy
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        escrow_policy: sent.keymeld_escrow_policy,
    })
}

/// The escrow VTXO at `outpoint`, as the pass's `listing` shows it.
fn listed_escrow(
    listing: &[coordinator_ark::VirtualTxOutPoint],
    outpoint: OutPoint,
) -> Result<coordinator_ark::VirtualTxOutPoint, Error> {
    listing
        .iter()
        .find(|vtxo| vtxo.outpoint == outpoint)
        .cloned()
        .ok_or_else(|| anyhow!("Arkade does not list its escrow {outpoint}").into())
}

/// How long a refund that could not go on waits before Arkade is asked about its escrow again,
/// after its first failure in a row: until the next pass. Each further failure doubles it, up to
/// [`MAX_REFUND_BACKOFF`].
const FIRST_REFUND_BACKOFF: Duration = Duration::from_secs(30);
/// An escrow that waits for Arkade to sweep it, a kickoff intent that holds it, or an operator,
/// is listed four times an hour instead of every pass.
const MAX_REFUND_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// How long to wait after the `failures`th failure in a row.
fn refund_backoff(failures: u32) -> Duration {
    FIRST_REFUND_BACKOFF
        .saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(MAX_REFUND_BACKOFF)
}

/// The refunds that need Arkade to list their escrow and could not go on, and when each may be
/// tried again. Kept in memory: after a restart each is tried on the first pass.
#[derive(Default)]
pub(crate) struct RefundBackoff {
    /// By ticket: failures in a row, and when the next try is due.
    held: std::sync::Mutex<HashMap<Uuid, (u32, Instant)>>,
    /// Every refund is due: for tests.
    immediate: AtomicBool,
}

impl RefundBackoff {
    #[cfg(test)]
    pub(crate) fn set_immediate(&self, immediate: bool) {
        self.immediate.store(immediate, Ordering::Relaxed);
    }

    /// Bring every wait `by` closer: for tests.
    #[cfg(test)]
    pub(crate) fn elapse(&self, by: Duration) {
        for (_, due) in self.held().values_mut() {
            *due = due.checked_sub(by).unwrap_or(*due);
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, (u32, Instant)>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the refund of `ticket_id` may be tried at `now`.
    fn due(&self, ticket_id: Uuid, now: Instant) -> bool {
        self.immediate.load(Ordering::Relaxed)
            || self
                .held()
                .get(&ticket_id)
                .is_none_or(|(_, due)| *due <= now)
    }

    /// The refund of `ticket_id` could not go on at `now`.
    fn failed(&self, ticket_id: Uuid, now: Instant) {
        let mut held = self.held();
        let failures = held
            .get(&ticket_id)
            .map_or(1, |(failures, _)| failures.saturating_add(1));
        held.insert(ticket_id, (failures, now + refund_backoff(failures)));
    }

    /// The refund of `ticket_id` went as far as it could.
    fn clear(&self, ticket_id: Uuid) {
        self.held().remove(&ticket_id);
    }
}

/// Whether an escrow's refund still has to be signed: it was never minted, or was minted but
/// never submitted.
fn needs_signing(refundable: &Refundable) -> bool {
    refundable
        .refund
        .as_ref()
        .is_none_or(|refund| refund.state == ArkRefundState::Minted)
}

/// An escrow's script, from the tap tree recorded with it.
fn entry_escrow(escrow: &TicketArkEscrow) -> Result<EntryEscrow, Error> {
    escrow_script(&escrow.escrow_tap_tree)
}

/// When the escrow a stored tap tree (hex) describes opens for its refund: its refund locktime,
/// when that is a time.
pub(super) fn refund_opens_at(tap_tree: &str) -> Option<OffsetDateTime> {
    match escrow_script(tap_tree).ok()?.terms().refund_locktime {
        LockTime::Seconds(at) => {
            OffsetDateTime::from_unix_timestamp(i64::from(at.to_consensus_u32())).ok()
        }
        LockTime::Blocks(_) => None,
    }
}

/// The entry escrow a stored tap tree (hex) describes.
fn escrow_script(tap_tree: &str) -> Result<EntryEscrow, Error> {
    let tap_tree =
        hex::decode(tap_tree).map_err(|e| anyhow!("The escrow's tap tree is not hex: {e}"))?;
    Ok(EntryEscrow::from_vtxo_script(
        &VtxoScript::decode_tap_tree(&tap_tree)
            .map_err(|e| anyhow!("The escrow's tap tree is invalid: {e}"))?,
    )
    .map_err(|e| anyhow!("The escrow's leaves are not an entry escrow: {e}"))?)
}

/// Whether Arkade will no longer spend the VTXO offchain: it expired, or the server swept it.
///
/// arkd decides by its own clock. A server that lists no expiry gives nothing to judge by, and
/// says so itself when the refund is submitted.
fn expired_on_arkade(vtxo: &coordinator_ark::VirtualTxOutPoint) -> bool {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    vtxo.is_swept || (vtxo.expires_at > 0 && vtxo.expires_at <= now)
}

/// Whether the refund noted that its escrow expired on Arkade.
fn held_expired(refund: &TicketArkRefund) -> bool {
    refund
        .error
        .as_deref()
        .is_some_and(|note| note.starts_with(HELD_EXPIRED))
}

/// Why the refund's last recovery failed, if it noted one.
fn failed_recovery(refund: &TicketArkRefund) -> Option<&str> {
    refund
        .error
        .as_deref()?
        .strip_prefix(HELD_EXPIRED)?
        .strip_prefix(": ")
}

/// Why the refund of an escrow that expired, and that Arkade has not swept yet, is held.
fn awaiting_sweep(
    outpoint: OutPoint,
    sats: u64,
    vtxo: &coordinator_ark::VirtualTxOutPoint,
) -> Error {
    let at = OffsetDateTime::from_unix_timestamp(vtxo.expires_at)
        .map(|at| at.to_string())
        .unwrap_or_else(|_| vtxo.expires_at.to_string());
    anyhow!(
        "its escrow {outpoint} holds {sats} sats, but its VTXO expired on Arkade (it lists its \
         expiry as {at}), which will not spend it offchain (VTXO_RECOVERABLE); its refund is \
         held until Arkade has swept the escrow, and then goes through a batch"
    )
    .into()
}

/// Where the escrow's VTXO went: nowhere yet, into `refund` (by its checkpoint or Ark
/// transaction), or somewhere else.
fn escrow_spend(
    vtxo: &coordinator_ark::VirtualTxOutPoint,
    refund: &RefundTransactions,
) -> EscrowSpend {
    if !vtxo.is_spent {
        return EscrowSpend::Unspent;
    }
    let ark_txid = refund.ark.unsigned_tx.compute_txid();
    let checkpoint_txid = refund.checkpoint.unsigned_tx.compute_txid();
    if vtxo.ark_txid == Some(ark_txid) || vtxo.spent_by == Some(checkpoint_txid) {
        EscrowSpend::ByRefund(ark_txid)
    } else {
        EscrowSpend::Elsewhere
    }
}

/// The transactions that refund the escrow into `swap`. They depend only on their inputs, so
/// they are the same each time a refund is resumed.
fn build(
    ark: &super::Arkade,
    script: &EntryEscrow,
    outpoint: OutPoint,
    sats: u64,
    swap: &RefundSwap,
) -> Result<RefundTransactions, Error> {
    Ok(build_refund(
        ark.server.info(),
        script,
        outpoint,
        Amount::from_sat(sats),
        swap,
    )
    .map_err(|e| anyhow!("Cannot build the refund: {e}"))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refund_that_keeps_failing_waits_longer_each_time_up_to_a_quarter_hour() {
        let backoff = RefundBackoff::default();
        let ticket = Uuid::now_v7();
        let start = Instant::now();
        assert!(backoff.due(ticket, start));
        let mut now = start;
        for wait in [30, 60, 120, 240, 480, 900, 900] {
            backoff.failed(ticket, now);
            assert!(!backoff.due(ticket, now + Duration::from_secs(wait - 1)));
            now += Duration::from_secs(wait);
            assert!(backoff.due(ticket, now), "due {wait}s after the failure");
        }
        assert!(
            backoff.due(Uuid::now_v7(), start),
            "each refund waits on its own"
        );
        backoff.clear(ticket);
        assert!(backoff.due(ticket, start));
        backoff.failed(ticket, start);
        assert!(
            !backoff.due(ticket, start + Duration::from_secs(29)),
            "a refund that went on starts over"
        );
        assert!(backoff.due(ticket, start + Duration::from_secs(30)));
    }
}
