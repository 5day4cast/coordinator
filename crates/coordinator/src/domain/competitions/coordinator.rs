#[path = "anchor_bump.rs"]
mod anchor_bump;
#[path = "ark_coordinator.rs"]
mod ark_coordinator;
#[path = "automatic_coordinator.rs"]
mod automatic;
#[path = "competition_steps.rs"]
mod competition_steps;
#[path = "escrow_watch.rs"]
mod escrow_watch;
#[path = "kickoff_check.rs"]
mod kickoff_check;
#[path = "network_fee.rs"]
mod network_fee;
#[path = "owed_winners.rs"]
mod owed_winners;
#[path = "queued_coordinator.rs"]
mod queued_coordinator;
#[path = "queued_kickoff.rs"]
mod queued_kickoff;
#[path = "restore_reconcile.rs"]
mod restore_reconcile;
#[path = "settle_only.rs"]
mod settle_only;
#[path = "settled_outputs.rs"]
mod settled_outputs;
#[path = "signing_retention.rs"]
mod signing_retention;
pub use ark_coordinator::{ARK_SWAP_BOARDS_EVERY, SWAPS_UNAVAILABLE};
pub use automatic::{InvoiceFallbackRequest, PayoutAuthorizationInfo, PayoutTermsQuote};
pub use kickoff_check::{KickoffCheck, KickoffPool};
pub use network_fee::{
    network_fee_sats, NetworkFeeQuote, TicketPrice, ARKADE_UNAVAILABLE, ENTRIES_PAUSED,
    FEE_ESTIMATE_UNAVAILABLE,
};
pub use owed_winners::{OwedWinner, OwedWinnerCounts, MAX_SETTLED_NOTE_CHARS};
pub use restore_reconcile::{PayoutHold, Reconciled, RestoreReconciliation};
pub use settle_only::{SettleOnly, SETTLE_ONLY_PAUSED};

use super::{
    parse_invoice,
    states::CompetitionStatus,
    store::{EntryAdmission, ReservedTicket, TicketReservation},
    verify_entry_key, verify_payout_preimage, winner_payout_sats, AddEntry, CompetitionError,
    CompetitionStore, ContractOptions, FundedContract, KeymeldSigningInfo, PayoutClaimInfo,
    PayoutClaimReceipt, PayoutInfo, PayoutRejection, RegistrationStored, SearchBy, Ticket,
    TicketRegistration, TicketStatus, UserEntry, UserEntryView,
};
use coordinator_core::FinalSignatures;

use crate::{
    domain::{leaderboard::Metric, Competition, CreateEvent, EntryStatus, Error},
    infra::{
        bitcoin::{
            economy_fee_rate, fee_rate_for_target, Bitcoin, ForeignUtxo, LND_FEE_RATE_FLOOR,
            REQUIRED_CONFIRMATIONS_FOR_TIME,
        },
        db::DatabaseWriteError,
        escrow::{
            escrow_descriptor_for_output, get_escrow_outpoint, reclaim_escrow_tx,
            ESCROW_RECLAIM_DELAY_BLOCKS,
        },
        keymeld::{
            DlcKeygenSession, DlcSubsetInfo, Keymeld, ParticipantRegistrationData,
            StoredDlcKeygenSession, SubsetDefinition,
        },
        lightning::Ln,
        lnurl::{LightningAddress, LnurlError, LnurlPay},
        oracle::{
            AddEventEntries, AddEventEntry, Error as OracleError, Event, EventRoundsResponse,
            Oracle, StreakPrediction, StreakRoundPick, SubmitStreakPick,
        },
    },
};
use anyhow::anyhow;
use bitcoin::{
    absolute::LockTime,
    consensus::encode::deserialize,
    hashes::{sha256, Hash, HashEngine},
    script::Instruction,
    sighash::EcdsaSighashType,
    transaction::Version,
    Amount, FeeRate, OutPoint, Psbt, PublicKey as BitcoinPublicKey, ScriptBuf, Transaction, TxIn,
    TxOut, Txid,
};
use coordinator_core::RegistrationAssignment;
use dlctix::{
    bitcoin::{
        consensus,
        key::TweakedPublicKey,
        psbt::Input,
        sighash::Prevouts,
        transaction::{predict_weight, InputWeightPrediction},
        PublicKey as BdkPublicKey,
    },
    convert_xonly_key,
    musig2::{AggNonce, PartialSignature, PubNonce},
    secp::{Point, Scalar},
    ContractParameters, ContractSignatures, NonceSharingRound, Outcome, PayoutWeights, Player,
    PlayerIndex, SigMap, SignedContract, SigningSession, TicketedDLC, WinCondition,
};
use futures::TryFutureExt;
use itertools::Itertools;
use keymeld_sdk::prelude::UserId;
use keymeld_sdk::types::{RegistrationContext, SignedRoster};
use log::{debug, error, info, warn};
use nostr::{nips::nip44, Keys, PublicKey as NostrPublicKey, SecretKey};
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use serde::Serialize;
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    str::FromStr,
};
use time::OffsetDateTime;
use uuid::Uuid;

fn confirmation_depth(tip: u32, inclusion_height: u32) -> u32 {
    tip.checked_sub(inclusion_height)
        .and_then(|blocks| blocks.checked_add(1))
        .unwrap_or(0)
}

/// Settlement errors kept on a competition; older ones are dropped.
const KEPT_SETTLEMENT_ERRORS: usize = 5;

/// Confirmations the outcome transaction needs before the coordinator closes the whole outcome
/// to itself, once every winner was paid over Lightning: enough that a shallow reorganization
/// does not undo the outcome under the close, and far fewer than the `delta` blocks before any
/// winner could broadcast the split.
const UNIFIED_CLOSE_CONFIRMATIONS: u32 = 6;

/// Confirmations the expiry transaction needs, when it confirmed in place of the outcome
/// transaction, before the competition settles on the expiry outcome instead: enough that a
/// shallow reorganization does not bring the outcome transaction back.
const EXPIRY_SWITCH_CONFIRMATIONS: u32 = 6;

/// Each winner of `winners` with their entry, in player order. A winner without an entry is
/// left out.
fn winner_entries<'e>(
    params: &ContractParameters,
    winners: &PayoutWeights,
    entries: &'e [UserEntry],
) -> Vec<(PlayerIndex, &'e UserEntry)> {
    winners
        .keys()
        .filter_map(|&player_index| {
            let player = params.players.get(player_index)?;
            entries
                .iter()
                .find(|entry| {
                    Point::from_hex(&entry.ephemeral_pubkey).is_ok_and(|key| key == player.pubkey)
                })
                .map(|entry| (player_index, entry))
        })
        .collect()
}

/// Whether the winner's Lightning payout succeeded and released their entry key, so the
/// coordinator can close their output. A payout still in flight does not count.
fn paid_and_released(entry: &UserEntry, paid_out: &HashSet<Uuid>) -> bool {
    paid_out.contains(&entry.id) && entry.ephemeral_privatekey.is_some()
}

/// Whether `spender` is a genuine coordinator sweep of the split output (`outpoint`, `prevout_value`)
/// to `ours`, rather than a winner claim spoofing attribution with a dust output to `ours`.
///
/// Coordinator sweeps (`simple_sweep_tx` for both sellback/close and reclaim) send all value solely
/// to `ours` and never spend through the winner's `split_win` preimage script path (4+ witness
/// items). Requiring every output to pay `ours`, at least half of `prevout_value` to arrive at
/// `ours` (above dust), and rejecting `split_win` witnesses blocks dust-output attribution spoofs.
fn is_coordinator_split_sweep(
    spender: &Transaction,
    outpoint: &OutPoint,
    prevout_value: Amount,
    ours: &dlctix::bitcoin::ScriptBuf,
) -> bool {
    if spender.output.is_empty() || !spender.output.iter().all(|out| out.script_pubkey == *ours) {
        return false;
    }
    if let Some(spending_input) = spender
        .input
        .iter()
        .find(|txin| txin.previous_output == *outpoint)
    {
        // A winner's `split_win` tapscript spend pushes `[sig, preimage, script, control_block]`
        // (4+ items), whereas coordinator `split_close` (key-path: 1 item) and `split_reclaim`
        // (CSV script-path: 3 items) never carry a 4+ item witness.
        if spending_input.witness.len() >= 4 {
            return false;
        }
    }
    let to_ours: Amount = spender
        .output
        .iter()
        .map(|out| out.value)
        .fold(Amount::ZERO, |acc, v| {
            acc.checked_add(v).unwrap_or(Amount::MAX)
        });
    to_ours >= ours.minimal_non_dust()
        && to_ours.to_sat().saturating_mul(2) >= prevout_value.to_sat()
}

/// Whether the winner's output needs nothing more: closed after their payout, swept, left on
/// chain as dust, or spent by a transaction the coordinator has no record of making.
fn winner_output_settled(entry: &UserEntry) -> bool {
    entry.sellback_broadcasted_at.is_some()
        || entry.reclaimed_broadcasted_at.is_some()
        || entry.sweep_uneconomic_at.is_some()
        || entry.split_output_spent_at.is_some()
}

/// Keep a competition whose contract holds the pot on-chain in its state after an error, so
/// the next step tries again.
///
/// Once funding has confirmed, only settling the contract moves the pot. Failing would stop the
/// competition for good, and an hour later it would be cancelled with the money left in the
/// contract's outputs: that is how an outage, or a transaction broadcast before its timelock,
/// stranded winners' payouts.
fn retry_settlement(status: CompetitionStatus, error: CompetitionError) -> CompetitionStatus {
    let mut competition = status.into_competition();
    competition.errors.push(error);
    let dropped = competition
        .errors
        .len()
        .saturating_sub(KEPT_SETTLEMENT_ERRORS);
    competition.errors.drain(..dropped);
    CompetitionStatus::from(competition)
}

/// What a failed oracle step leaves its competition in: creating its oracle event, or sending
/// the oracle its entries.
///
/// Until `deadline` the competition stays where it is, keeping the latest errors, and its next
/// step tries again, as a pool waits for its oracle event. After it, the competition fails and
/// every entry is refunded. A single competition used to fail at the first oracle error, so an
/// oracle unreachable for a minute refunded a full competition.
fn oracle_step_failed(
    status: CompetitionStatus,
    error: CompetitionError,
    deadline: OffsetDateTime,
    now: OffsetDateTime,
) -> CompetitionStatus {
    let competition_id = status.competition_id();
    if now < deadline {
        warn!(
            "Competition {competition_id} oracle step failed, and is tried again until \
             {deadline}: {error}"
        );
        return retry_settlement(status, error);
    }
    error!(
        "Competition {competition_id} oracle step failed, and it fails: its deadline, {deadline}, \
         has passed: {error}"
    );
    status.fail(error)
}

/// Until when a competition's oracle steps are tried again: a pool's setup deadline
/// (`POOL_SETUP_DEADLINE`) after the competition became ready for them.
fn oracle_step_deadline(competition: &Competition) -> OffsetDateTime {
    [
        competition.escrow_funds_confirmed_at,
        competition.event_created_at,
    ]
    .into_iter()
    .flatten()
    .fold(competition.created_at, |latest, at| latest.max(at))
        + queued_kickoff::POOL_SETUP_DEADLINE
}

/// What a failed Arkade kickoff leaves its competition in.
///
/// A failed batch spends nothing, and the Arkade server's outages pass. So while `deadline` is
/// ahead the competition stays where it is and its next step tries again, and the failure does
/// not count toward `should_abort`: a short outage used to fail a competition after a handful of
/// attempts a minute apart. Once `deadline` has passed the competition fails with the last
/// error, and every entry is refunded.
fn kickoff_failed(
    status: CompetitionStatus,
    error: &anyhow::Error,
    deadline: OffsetDateTime,
    now: OffsetDateTime,
) -> CompetitionStatus {
    let competition_id = status.competition_id();
    crate::metrics::COMPETITION_STEP_FAILURES.inc();
    if now < deadline {
        warn!(
            "Competition {competition_id} Arkade kickoff failed, and is tried again until \
             {deadline}: {error:#}"
        );
        return status;
    }
    error!(
        "Competition {competition_id} Arkade kickoff failed, and it fails: its deadline to kick \
         off, {deadline}, has passed: {error:#}"
    );
    status.fail(CompetitionError::FailedBroadcast(format!(
        "the Arkade kickoff was still failing at its deadline, {deadline}: {error:#}"
    )))
}

/// Whether the split-reclaim transactions can be broadcast yet.
///
/// The market maker's reclaim path on a split output is locked for the contract's reclaim delay
/// relative to the split transaction's own confirmation, not the outcome's. Broadcast earlier,
/// the reclaim is rejected as non-final.
#[derive(Debug, PartialEq, Eq)]
enum ReclaimReadiness {
    Ready,
    SplitUnconfirmed,
    Wait { blocks: u32 },
}

fn reclaim_readiness(
    split_confirmation: Option<u32>,
    current_height: u32,
    reclaim_delay: u32,
) -> ReclaimReadiness {
    let Some(confirmed_at) = split_confirmation else {
        return ReclaimReadiness::SplitUnconfirmed;
    };
    let elapsed = current_height.saturating_sub(confirmed_at);
    if elapsed >= reclaim_delay {
        ReclaimReadiness::Ready
    } else {
        ReclaimReadiness::Wait {
            blocks: reclaim_delay - elapsed,
        }
    }
}

impl Competition {
    pub(crate) fn funding_reservation_deadline(
        &self,
        now: OffsetDateTime,
    ) -> Result<u64, anyhow::Error> {
        let deadline = self
            .event_submission
            .signing_date
            .unix_timestamp()
            .max(self.event_submission.end_observation_date.unix_timestamp())
            .max(
                self.event_announcement
                    .as_ref()
                    .and_then(|event| event.expiry)
                    .map(i64::from)
                    .unwrap_or(0),
            )
            .max(now.unix_timestamp())
            .checked_add(24 * 60 * 60)
            .ok_or_else(|| anyhow!("Funding reservation deadline overflow"))?;
        u64::try_from(deadline)
            .map_err(|error| anyhow!("Invalid funding reservation deadline: {error}"))
    }
}

/// Response for ticket request containing both payment info and safety mechanisms
#[derive(Debug, Serialize)]
pub struct TicketResponse {
    pub ticket_id: uuid::Uuid,
    pub payment_request: String, // Lightning HODL invoice to pay for entry
    /// When the invoice stops being payable; the payment dialog counts down to it.
    #[serde(with = "time::serde::rfc3339::option")]
    pub invoice_expires_at: Option<OffsetDateTime>,
    pub payment_hash: String, // Hex-encoded payment hash for verification
    /// What the invoice charges: `ticket_price_sats`.
    pub amount_sats: u64,
    /// The ticket's price line by line; the network fee is fixed on the ticket when it is issued.
    #[serde(flatten)]
    pub price: super::TicketPrice,
    /// The user's keymeld user_id (same as ticket_id) - used for keymeld registration
    pub keymeld_user_id: uuid::Uuid,
    /// Keymeld gateway URL for client registration
    pub keymeld_gateway_url: Option<String>,
    /// Keymeld session ID - users need this to derive their auth_pubkey for server-side registration
    pub keymeld_session_id: Option<String>,
    /// Keymeld enclave public key (hex-encoded) for encrypting the user's ephemeral private key
    /// Users encrypt their ephemeral private key to this key for server-side keymeld registration
    pub keymeld_enclave_public_key: Option<String>,
    pub keymeld_registration: Option<RegistrationAssignment>,
}

pub struct Coordinator {
    oracle_client: Arc<dyn Oracle>,
    pub competition_store: Arc<CompetitionStore>,
    pub bitcoin: Arc<dyn Bitcoin>,
    pub(super) ln: Arc<dyn Ln>,
    pub(super) lnurl: Arc<dyn LnurlPay>,
    pub(super) keymeld: Arc<dyn Keymeld>,
    keymeld_gateway_url: Option<String>,
    private_key: Scalar,
    public_key: Point,
    relative_locktime_block_delta: u32,
    required_confirmations: u32,
    name: String,
    escrow_enabled: bool,
    invoice_settlement_confirmations: u32,
    automatic_payouts: bool,
    automatic_payout_max_fee_rate: FeeRate,
    /// How each ticket's network fee is priced; off until `with_network_fee`.
    network_fee: crate::config::NetworkFeeSettings,
    /// The last quote pages showed, and when it was made (`shown_network_fee_quote`).
    shown_network_fee: std::sync::Mutex<Option<(std::time::Instant, NetworkFeeQuote)>>,
    /// The check an Arkade pool passes before its contract is built; off until
    /// `with_kickoff_check`.
    kickoff_check: crate::config::KickoffCheckSettings,
    /// Fee-bumps of stuck anchored settlement transactions; off until `with_cpfp`.
    anchor_bumps: anchor_bump::AnchorBumps,
    ark: Option<Arc<super::Arkade>>,
    /// Whether the Arkade server is failing batch steps, which pauses entries to Arkade
    /// competitions.
    pub(super) arkade_health: Arc<super::ArkadeHealth>,
    wakes: super::CompetitionWakes,
    worker_leases: Arc<super::WorkerLeases>,
    /// Lasting conditions already logged, so each is warned about once rather than every step.
    pub(super) reported: super::Reported,
    /// The pending swaps' escrows the Arkade subscription watches, and when they were last
    /// listed.
    pub(super) escrow_watch: escrow_watch::EscrowWatch,
    /// The escrow refunds that could not go on, and when Arkade is asked about each again.
    pub(super) refund_backoff: super::ark_refund::RefundBackoff,
    /// One ticket request at a time per competition and player (`lock_ticket_request`).
    ticket_requests: TicketRequestLocks,
    /// Settle what is owed and take no new money; off until `with_settle_only`.
    settle_only: SettleOnly,
    /// Whether the reconciliation at start has run, which payouts wait for.
    reconciled: Reconciled,
    /// The most winning places a new competition may pay; 1 until `with_max_winning_places`.
    max_winning_places: usize,
    /// When the Keymeld signing state of paid-out competitions is deleted; kept until
    /// `with_signing_state`.
    signing_state: crate::config::SigningStateSettings,
}

type TicketRequestLocks =
    std::sync::Mutex<HashMap<(Uuid, String), std::sync::Weak<tokio::sync::Mutex<()>>>>;

impl Coordinator {
    #[expect(
        clippy::too_many_arguments,
        reason = "wires every runtime dependency once at startup"
    )]
    pub async fn new(
        oracle_client: Arc<dyn Oracle>,
        competition_store: CompetitionStore,
        bitcoin: Arc<dyn Bitcoin>,
        ln: Arc<dyn Ln>,
        lnurl: Arc<dyn LnurlPay>,
        keymeld: Arc<dyn Keymeld>,
        keymeld_gateway_url: Option<String>,
        relative_locktime_block_delta: u32,
        required_confirmations: u32,
        name: String,
        escrow_enabled: bool,
        invoice_settlement_confirmations: u32,
    ) -> Result<Self, anyhow::Error> {
        let private_key = bitcoin.get_derived_private_key().await?;
        let public_key = private_key.base_point_mul();

        // Ticket preimages are sealed under a key derived from this one; see `ticket_preimage.rs`.
        let ticket_cipher = super::TicketCipher::from_coordinator_key(&private_key.serialize());
        let competition_store =
            Arc::new(competition_store.with_ticket_cipher(Arc::new(ticket_cipher)));
        let worker_leases = Arc::new(super::WorkerLeases::new(
            competition_store.clone(),
            format!("{name}-{}", Uuid::now_v7()),
            std::time::Duration::from_secs(30),
        ));
        let coordinator = Self {
            oracle_client,
            competition_store,
            bitcoin,
            ln,
            lnurl,
            keymeld,
            keymeld_gateway_url,
            private_key,
            public_key,
            relative_locktime_block_delta,
            required_confirmations,
            name,
            escrow_enabled,
            invoice_settlement_confirmations,
            automatic_payouts: false,
            automatic_payout_max_fee_rate: FeeRate::from_sat_per_vb_u32(100),
            network_fee: crate::config::NetworkFeeSettings {
                enabled: false,
                ..Default::default()
            },
            shown_network_fee: std::sync::Mutex::new(None),
            kickoff_check: crate::config::KickoffCheckSettings {
                enabled: false,
                ..Default::default()
            },
            anchor_bumps: anchor_bump::AnchorBumps::default(),
            ark: None,
            arkade_health: Arc::default(),
            wakes: super::CompetitionWakes::default(),
            worker_leases,
            reported: super::Reported::default(),
            escrow_watch: Default::default(),
            refund_backoff: Default::default(),
            ticket_requests: TicketRequestLocks::default(),
            settle_only: SettleOnly::default(),
            reconciled: Reconciled::default(),
            max_winning_places: 1,
            signing_state: crate::config::SigningStateSettings {
                delete_paid_out: false,
                ..Default::default()
            },
        };
        coordinator.validate_coordinator_metadata().await?;
        Ok(coordinator)
    }

    /// Let new competitions pay up to `places` winning places (1 or 2).
    pub fn with_max_winning_places(mut self, places: usize) -> Self {
        self.max_winning_places = places;
        self
    }

    /// The most winning places a new competition may pay.
    pub fn max_winning_places(&self) -> usize {
        self.max_winning_places
    }

    /// Refuse a new competition that pays more winning places than this coordinator offers.
    pub(super) fn require_winning_places_allowed(&self, places: usize) -> Result<(), Error> {
        if places > self.max_winning_places {
            return Err(Error::BadRequest(match self.max_winning_places {
                1 => "new competitions pay one winning place".to_string(),
                most => format!("new competitions pay at most {most} winning places"),
            }));
        }
        Ok(())
    }

    /// Check if escrow transactions are enabled
    pub fn is_escrow_enabled(&self) -> bool {
        self.escrow_enabled
    }

    /// Check if Keymeld signing is enabled
    pub fn is_keymeld_enabled(&self) -> bool {
        self.keymeld.is_enabled()
    }

    /// Settle all hold invoices for a competition.
    /// This releases the held funds to the coordinator.
    pub async fn settle_competition_invoices(
        &self,
        competition_id: Uuid,
    ) -> Result<(), anyhow::Error> {
        if self.is_keymeld_enabled() {
            let competition = self
                .competition_store
                .get_competition(competition_id)
                .await?;
            let stored = self
                .competition_store
                .get_keymeld_session(competition_id)
                .await?
                .ok_or_else(|| anyhow!("Competition has no authorized Keymeld session"))?;
            let session = self.restore_keymeld_session(&stored)?;
            self.verify_keymeld_competition(&competition, &session)
                .await?;
        }
        let tickets = self.competition_store.get_tickets(competition_id).await?;
        for ticket in tickets.values() {
            if ticket.paid_at.is_none() || ticket.settled_at.is_some() {
                continue;
            }
            let preimage = self.competition_store.ticket_preimage(ticket)?;
            self.ln.settle_hold_invoice(hex::encode(preimage)).await?;
            self.competition_store
                .mark_ticket_settled(ticket.id)
                .await?;
        }
        Ok(())
    }

    /// Check if all participants have registered with keymeld for a competition
    /// Returns true if all expected participants have registered, false otherwise
    pub async fn check_keymeld_registrations(&self, competition_id: Uuid) -> Result<bool, Error> {
        let stored_session = self
            .competition_store
            .get_keymeld_session(competition_id)
            .await
            .map_err(Error::from)?
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "Keymeld session not found for competition {}",
                    competition_id
                ))
            })?;

        let session = self.restore_keymeld_session(&stored_session)?;

        let status = self
            .keymeld
            .get_keygen_status(&session)
            .await
            .map_err(|e| Error::BadRequest(format!("Failed to get keymeld status: {}", e)))?;

        info!(
            "Keymeld session {} status: {}",
            status.session_id, status.status
        );

        Ok(status.is_completed)
    }

    /// Complete keymeld keygen after all participants have registered
    /// Waits for keygen to complete and updates the stored session with aggregate key
    pub async fn complete_keymeld_keygen(
        &self,
        competition: &mut Competition,
    ) -> Result<(), Error> {
        let stored_session = self
            .competition_store
            .get_keymeld_session(competition.id)
            .await
            .map_err(Error::from)?
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "Keymeld session not found for competition {}",
                    competition.id
                ))
            })?;

        let session = self.restore_keymeld_session(&stored_session)?;

        let roster = self
            .verify_keymeld_competition(competition, &session)
            .await?;
        let aggregate_key = roster.roster.aggregate_public_key;

        info!(
            "Keymeld keygen session {} completed for competition {}",
            session.session_id, competition.id
        );

        // Update stored session with aggregate key
        // The session erases its secret on drop, so fields cannot be moved out.
        let mut updated_session = session.clone();
        updated_session.aggregate_key = aggregate_key;

        self.store_keymeld_session(competition.id, updated_session)
            .await?;

        // Mark keygen as completed on the competition
        competition.keymeld_keygen_completed_at = Some(time::OffsetDateTime::now_utc());

        Ok(())
    }

    /// Encrypt shared and independent authority credentials before persisting the pinned session.
    pub async fn store_keymeld_session(
        &self,
        competition_id: Uuid,
        session: DlcKeygenSession,
    ) -> Result<(), Error> {
        let keys = self.keymeld_storage_keys()?;
        let stored_session = StoredDlcKeygenSession::from_session(&session, &keys)
            .map_err(|error| Error::Bitcoin(anyhow!(error)))?;
        self.competition_store
            .store_keymeld_session(competition_id, &stored_session)
            .await
            .map_err(Error::from)?;
        Ok(())
    }

    /// The coordinator's key, for the Arkade escrow proofs it co-signs outside this module.
    pub(super) fn escrow_keypair(&self) -> Result<bitcoin::key::Keypair, Error> {
        let secret = bitcoin::secp256k1::SecretKey::from_slice(&self.private_key.serialize())
            .map_err(|e| Error::Bitcoin(anyhow!("The coordinator key is invalid: {e}")))?;
        Ok(bitcoin::key::Keypair::from_secret_key(
            &bitcoin::secp256k1::Secp256k1::new(),
            &secret,
        ))
    }

    fn keymeld_storage_keys(&self) -> Result<Keys, Error> {
        SecretKey::from_slice(&self.private_key.serialize())
            .map(Keys::new)
            .map_err(|error| Error::Bitcoin(anyhow!(error)))
    }

    pub(super) fn restore_keymeld_session(
        &self,
        stored: &StoredDlcKeygenSession,
    ) -> Result<DlcKeygenSession, Error> {
        stored
            .to_session(&self.keymeld_storage_keys()?)
            .map_err(|error| Error::Bitcoin(anyhow!(error)))
    }

    /// What Keymeld needs to register an entry's player: the envelope their browser sealed to
    /// the enclave with the entry, and the payout policy they accepted before paying.
    pub(super) async fn keymeld_registration(
        &self,
        entry: &UserEntry,
    ) -> Result<ParticipantRegistrationData, anyhow::Error> {
        let payout_policy = self
            .competition_store
            .entry_payout_policy(entry.id)
            .await?
            .map(|json| serde_json::from_str(&json))
            .transpose()?;
        Ok(ParticipantRegistrationData {
            encrypted_private_key: entry.encrypted_keymeld_private_key.clone().ok_or_else(
                || {
                    anyhow!(
                        "Entry {} is missing its authorized registration envelope",
                        entry.id
                    )
                },
            )?,
            public_key: entry.ephemeral_pubkey.clone(),
            auth_pubkey: entry
                .keymeld_auth_pubkey
                .clone()
                .ok_or_else(|| anyhow!("Entry {} is missing its authentication key", entry.id))?,
            context: entry
                .keymeld_registration_context
                .clone()
                .ok_or_else(|| anyhow!("Entry {} is missing its registration context", entry.id))?,
            payout_policy,
            escrow_policy: entry.keymeld_escrow_policy.clone(),
        })
    }

    /// Verify the complete accepted roster before signatures, funding, or invoice settlement.
    async fn verify_keymeld_competition(
        &self,
        competition: &Competition,
        session: &DlcKeygenSession,
    ) -> Result<SignedRoster, Error> {
        let mut entries = self
            .competition_store
            .get_competition_entries(competition.id, vec![EntryStatus::Paid])
            .await
            .map_err(Error::from)?;
        entries.sort_by_key(|entry| entry.ticket_id);
        let roster = self
            .keymeld
            .wait_for_keygen_completion(session)
            .await
            .map_err(|error| Error::Bitcoin(anyhow!(error)))?;
        let coordinator_id = session
            .authorization_manifest
            .manifest
            .coordinator_user_id
            .clone();
        let mut expected_keys = BTreeMap::new();
        let mut expected_contexts = BTreeMap::new();
        expected_keys.insert(coordinator_id.clone(), self.public_key.serialize().to_vec());
        for entry in &entries {
            let user = UserId::from(entry.ticket_id);
            expected_keys.insert(
                user.clone(),
                hex::decode(&entry.ephemeral_pubkey)
                    .map_err(|error| Error::Bitcoin(anyhow!(error)))?,
            );
            expected_contexts.insert(
                user,
                entry.keymeld_registration_context.clone().ok_or_else(|| {
                    Error::BadRequest(
                        "Accepted entry is missing authorized registration context".into(),
                    )
                })?,
            );
        }
        verify_accepted_keymeld_roster(
            session,
            &roster,
            &expected_keys,
            &expected_contexts,
            coordinator_id,
            competition.event_submission.number_of_places_win,
        )
        .map_err(Error::Bitcoin)?;
        Ok(roster)
    }

    pub fn public_key(&self) -> String {
        let (xonly, _) = self.public_key.into();
        hex::encode(xonly.serialize())
    }

    pub async fn ping(&self) -> Result<(), Error> {
        self.competition_store.ping().await.map_err(Error::from)
    }

    pub async fn quick_check(&self) -> Result<(), Error> {
        self.competition_store
            .quick_check()
            .await
            .map_err(Error::from)
    }

    /// Sweep the escrow outputs of a dead competition back to the wallet once
    /// the reclaim delay has passed. A user who paid can take the escrow with
    /// the preimage from `USER_REFUND_DELAY_BLOCKS` on; the reclaim runs well
    /// after that, so they always get first call. Retried every tick until
    /// each ticket is marked reclaimed.
    async fn reclaim_escrows(&self, competition_id: Uuid) {
        if !self.escrow_enabled {
            return;
        }
        let tickets = match self
            .competition_store
            .get_escrowed_tickets_for_competition(competition_id)
            .await
        {
            Ok(tickets) => tickets,
            Err(e) => {
                error!(
                    "Failed to list escrows of competition {}: {}",
                    competition_id, e
                );
                return;
            }
        };
        if tickets.is_empty() {
            return;
        }
        let fee_rate = match self.bitcoin.get_estimated_fee_rates().await {
            Ok(rates) => fee_rate_for_target(&rates, 6)
                .or_else(|_| fee_rate_for_target(&rates, 1))
                .unwrap_or(FeeRate::from_sat_per_vb_u32(1)),
            Err(e) => {
                warn!("Cannot estimate the escrow reclaim fee: {}", e);
                return;
            }
        };
        for ticket in tickets {
            if let Err(e) = self.reclaim_escrow(&ticket, fee_rate).await {
                warn!(
                    "Escrow of ticket {} (competition {}) not reclaimed yet: {}",
                    ticket.id, competition_id, e
                );
            }
        }
    }

    async fn reclaim_escrow(
        &self,
        ticket: &Ticket,
        fee_rate: FeeRate,
    ) -> Result<(), anyhow::Error> {
        let escrow_hex = ticket
            .escrow_transaction
            .as_ref()
            .ok_or_else(|| anyhow!("no escrow transaction"))?;
        let escrow_tx: Transaction = deserialize(&hex::decode(escrow_hex)?)?;
        let txid = escrow_tx.compute_txid();
        let confirmations = self
            .transaction_confirmations(&txid)
            .await?
            .ok_or_else(|| anyhow!("escrow {txid} is not confirmed"))?;
        if confirmations < u32::from(ESCROW_RECLAIM_DELAY_BLOCKS) {
            return Err(anyhow!(
                "escrow {txid} has {confirmations} of {ESCROW_RECLAIM_DELAY_BLOCKS} confirmations"
            ));
        }
        let user_pubkey = ticket
            .ephemeral_pubkey
            .as_deref()
            .map(BitcoinPublicKey::from_str)
            .transpose()?
            .ok_or_else(|| anyhow!("ticket has no escrow key"))?;
        let preimage = self.competition_store.ticket_preimage(ticket)?;
        let payment_hash = sha256::Hash::hash(&preimage).to_byte_array();

        let reclaim_tx = reclaim_escrow_tx(
            self.bitcoin.clone(),
            &escrow_tx,
            user_pubkey,
            payment_hash,
            fee_rate,
        )
        .await?;
        match self.bitcoin.broadcast(&reclaim_tx).await {
            Ok(()) => info!(
                "Reclaimed escrow {} of ticket {}: txid={}",
                txid,
                ticket.id,
                reclaim_tx.compute_txid()
            ),
            Err(error) => {
                // A transport error or a word in an RPC message is not evidence
                // that this escrow was spent. Check the exact confirmed output.
                let outpoint = reclaim_tx.input[0].previous_output;
                let status = self
                    .bitcoin
                    .payout_output_status(
                        outpoint,
                        escrow_tx.output[outpoint.vout as usize].clone(),
                    )
                    .await?;
                if status.confirmation_height.is_none() || status.unspent {
                    return Err(error);
                }
                info!(
                    "Escrow {} of ticket {} is confirmed and already spent",
                    txid, ticket.id
                );
            }
        }
        self.competition_store
            .mark_ticket_escrow_reclaimed(ticket.id)
            .await?;
        Ok(())
    }

    /// Cancel every accepted-but-unsettled HODL invoice of a competition
    /// that failed or was cancelled, releasing the payers' funds. Each
    /// ticket is marked once LND confirms the cancellation, so a failure
    /// here is retried on the next tick and never repeated afterwards.
    /// Settled tickets are not touched: their payment is complete and any
    /// refund goes through the escrow refund path.
    async fn release_held_invoices(&self, competition_id: Uuid) {
        let held = match self
            .competition_store
            .get_held_tickets_for_competition(competition_id)
            .await
        {
            Ok(tickets) => tickets,
            Err(e) => {
                error!(
                    "Failed to list held invoices for competition {}: {}",
                    competition_id, e
                );
                return;
            }
        };
        for ticket in held {
            if let Err(e) = self.ln.cancel_hold_invoice(ticket.hash.clone()).await {
                warn!(
                    "Failed to cancel held invoice of ticket {} (competition {}): {}",
                    ticket.id, competition_id, e
                );
                continue;
            }
            match self
                .competition_store
                .mark_ticket_invoice_cancelled(ticket.id)
                .await
            {
                Ok(_) => info!(
                    "Released held invoice of ticket {} for dead competition {}",
                    ticket.id, competition_id
                ),
                Err(e) => error!(
                    "Cancelled the invoice of ticket {} but failed to record it: {}",
                    ticket.id, e
                ),
            }
        }
    }

    pub async fn process_status(&self, status: CompetitionStatus) -> CompetitionStatus {
        use super::states::*;

        let competition_id = status.competition_id();
        let state_name = status.state_name();
        info!(
            "Processing competition {} in state {}",
            competition_id, state_name
        );

        match status {
            // A competition with any entry loads as CollectingEntries (see
            // `CompetitionStatus::from`), so one that is Created has none yet.
            CompetitionStatus::Created(state) => {
                debug!(
                    "Competition {} is waiting for its first entry",
                    state.competition_id
                );
                CompetitionStatus::Created(state)
            }

            CompetitionStatus::CollectingEntries(state) => {
                if state.has_all_entries() {
                    if self.escrow_enabled {
                        state.into_awaiting_escrow()
                    } else {
                        // Skip escrow - go directly to EscrowConfirmed
                        state.into_escrow_confirmed()
                    }
                } else {
                    CompetitionStatus::CollectingEntries(state)
                }
            }

            CompetitionStatus::AwaitingEscrow(mut state) => {
                match self
                    .check_escrow_confirmations(state.competition_mut())
                    .await
                {
                    Ok(_) => {
                        if state.competition().escrow_funds_confirmed_at.is_some() {
                            state.escrow_confirmed()
                        } else {
                            CompetitionStatus::AwaitingEscrow(state)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Competition {} failed to check escrow: {}",
                            competition_id, e
                        );
                        state
                            .competition_mut()
                            .errors
                            .push(CompetitionError::FailedEscrowConfirmation(e.to_string()));
                        if state.competition().should_abort() {
                            CompetitionStatus::AwaitingEscrow(state)
                                .fail(CompetitionError::FailedEscrowConfirmation(e.to_string()))
                        } else {
                            CompetitionStatus::AwaitingEscrow(state)
                        }
                    }
                }
            }

            CompetitionStatus::EscrowConfirmed(mut state) => {
                // A pool is checked before its oracle event exists.
                match self.kickoff_gate(state.competition()).await {
                    kickoff_check::KickoffGate::Proceed => {}
                    kickoff_check::KickoffGate::Wait => {
                        return CompetitionStatus::EscrowConfirmed(state)
                    }
                    kickoff_check::KickoffGate::Fail(failure) => {
                        return CompetitionStatus::EscrowConfirmed(state).fail(failure)
                    }
                }
                match self.submit_event_to_oracle(state.competition_mut()).await {
                    Ok(_) => {
                        if state.competition().event_created_at.is_some() {
                            CompetitionStatus::EventCreated(
                                super::states::EventCreated::from_competition(
                                    state.into_competition(),
                                ),
                            )
                        } else {
                            CompetitionStatus::EscrowConfirmed(state)
                        }
                    }
                    Err(e) => {
                        let deadline = oracle_step_deadline(state.competition());
                        oracle_step_failed(
                            CompetitionStatus::EscrowConfirmed(state),
                            CompetitionError::FailedCreateEvent(format!("{e:#}")),
                            deadline,
                            OffsetDateTime::now_utc(),
                        )
                    }
                }
            }

            CompetitionStatus::EventCreated(mut state) => {
                match self.submit_entries_to_oracle(state.competition_mut()).await {
                    Ok(_) => state.entries_submitted(),
                    Err(e) => {
                        let deadline = oracle_step_deadline(state.competition());
                        oracle_step_failed(
                            CompetitionStatus::EventCreated(state),
                            CompetitionError::FailedSubmitEntries(format!("{e:#}")),
                            deadline,
                            OffsetDateTime::now_utc(),
                        )
                    }
                }
            }

            CompetitionStatus::EntriesSubmitted(mut state) => {
                // Every Arkade competition is checked again just before its contract is built,
                // at the rate the contract is built at.
                match self.kickoff_gate(state.competition()).await {
                    kickoff_check::KickoffGate::Proceed => {}
                    kickoff_check::KickoffGate::Wait => {
                        return CompetitionStatus::EntriesSubmitted(state)
                    }
                    kickoff_check::KickoffGate::Fail(failure) => {
                        return CompetitionStatus::EntriesSubmitted(state).fail(failure)
                    }
                }
                match self.create_funding_psbt(state.competition_mut()).await {
                    Ok(_) => {
                        let comp = state.competition();
                        if let (Some(params), Some(outpoint), Some(psbt)) = (
                            comp.contract_parameters.clone(),
                            comp.funding_outpoint,
                            comp.funding_psbt_base64.clone(),
                        ) {
                            state.contract_created(params, outpoint, psbt)
                        } else if let (Some(params), None) = (
                            comp.contract_parameters.clone(),
                            comp.funding_psbt_base64.as_ref(),
                        ) {
                            // Arkade: the kickoff batch will fix the funding outpoint.
                            state.ark_contract_created(params)
                        } else {
                            CompetitionStatus::EntriesSubmitted(state)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Competition {} failed to create contract: {}",
                            competition_id, e
                        );
                        CompetitionStatus::EntriesSubmitted(state)
                            .fail(CompetitionError::FailedCreateTransaction(e.to_string()))
                    }
                }
            }

            CompetitionStatus::ContractCreated(mut state) => {
                if self.is_keymeld_enabled() {
                    // Keymeld flow: Poll for registrations, then wait for completion
                    match self
                        .check_keymeld_registrations(state.competition().id)
                        .await
                    {
                        Ok(true) => {
                            // All participants registered, wait for keygen to complete
                            info!(
                                "All keymeld registrations complete for competition {}, waiting for keygen completion",
                                state.competition().id
                            );
                            match self.complete_keymeld_keygen(state.competition_mut()).await {
                                Ok(_) => {
                                    // The outer lifecycle loop commits this state before
                                    // another tick can start unattended signing.
                                    CompetitionStatus::AwaitingSignatures(
                                        AwaitingSignatures::from_competition(
                                            state.into_competition(),
                                        ),
                                    )
                                }
                                Err(e) => {
                                    error!(
                                        "Competition {} keymeld keygen completion failed: {}",
                                        competition_id, e
                                    );
                                    CompetitionStatus::ContractCreated(state)
                                        .fail(CompetitionError::FailedBroadcast(e.to_string()))
                                }
                            }
                        }
                        Ok(false) => {
                            // Still waiting for registrations
                            debug!(
                                "Competition {} waiting for keymeld registrations",
                                state.competition().id
                            );
                            CompetitionStatus::ContractCreated(state)
                        }
                        Err(e) => {
                            error!(
                                "Competition {} failed to check keymeld registrations: {}",
                                competition_id, e
                            );
                            CompetitionStatus::ContractCreated(state)
                        }
                    }
                } else if state.has_nonces() {
                    // Legacy flow. No stored field marks AwaitingSignatures here (`get_state`
                    // derives it from Keymeld's keygen), so a move to it would be lost on reload
                    // and its work would never run. Do that work from this state instead, until
                    // it signs the contract.
                    let waiting = AwaitingSignatures::from_competition(state.into_competition());
                    match Box::pin(
                        self.process_status(CompetitionStatus::AwaitingSignatures(waiting)),
                    )
                    .await
                    {
                        CompetitionStatus::AwaitingSignatures(waiting) => {
                            CompetitionStatus::ContractCreated(ContractCreated::from_competition(
                                waiting.into_competition(),
                            ))
                        }
                        next => next,
                    }
                } else {
                    CompetitionStatus::ContractCreated(state)
                }
            }

            CompetitionStatus::AwaitingSignatures(mut state) => {
                let ark_funded = match self.competition_store.is_ark_funded(competition_id).await {
                    Ok(ark_funded) => ark_funded,
                    Err(e) => {
                        error!("Competition {competition_id}: {e}");
                        return CompetitionStatus::AwaitingSignatures(state);
                    }
                };
                if ark_funded {
                    // One Arkade batch signs the contract and funds it, so the pool skips
                    // SigningComplete's broadcast. A failed batch spends nothing and is retried.
                    return match self.ark_kickoff(state.competition_mut()).await {
                        Ok(()) => {
                            let competition = state.competition();
                            match (
                                competition.signed_contract.clone(),
                                competition.funding_transaction.clone(),
                            ) {
                                (Some(signed), Some(commitment)) => {
                                    match state.signing_complete(signed) {
                                        CompetitionStatus::SigningComplete(signing) => {
                                            signing.funding_broadcasted(commitment)
                                        }
                                        other => other,
                                    }
                                }
                                _ => CompetitionStatus::AwaitingSignatures(state),
                            }
                        }
                        Err(e) => {
                            let deadline =
                                state
                                    .competition()
                                    .kickoff_deadline(time::Duration::seconds(
                                        self.kickoff_check.fee_wait_secs as i64,
                                    ));
                            kickoff_failed(
                                CompetitionStatus::AwaitingSignatures(state),
                                &e,
                                deadline,
                                OffsetDateTime::now_utc(),
                            )
                        }
                    };
                }
                if self.is_keymeld_enabled() {
                    match self.sign_dlc_contract(state.competition_mut()).await {
                        Ok(_) => {
                            if let Some(signed) = state.competition().signed_contract.clone() {
                                state.signing_complete(signed)
                            } else {
                                CompetitionStatus::AwaitingSignatures(state)
                            }
                        }
                        Err(e) => {
                            error!(
                                "Competition {} keymeld signing failed: {}",
                                competition_id, e
                            );
                            CompetitionStatus::AwaitingSignatures(state)
                                .fail(CompetitionError::FailedBroadcast(e.to_string()))
                        }
                    }
                } else {
                    // Legacy MuSig2 flow
                    if !state.has_all_nonces() {
                        return CompetitionStatus::AwaitingSignatures(state);
                    }

                    match self
                        .generate_aggregate_nonces_and_coord_partial_signatures(
                            state.competition_mut(),
                        )
                        .await
                    {
                        Ok(_) => {}
                        Err(e) => {
                            error!(
                                "Competition {} nonce aggregation failed: {}",
                                competition_id, e
                            );
                            return CompetitionStatus::AwaitingSignatures(state)
                                .fail(CompetitionError::FailedNonceAggregation(e.to_string()));
                        }
                    }

                    if !state.has_all_signatures() {
                        return CompetitionStatus::AwaitingSignatures(state);
                    }

                    match self.sign_dlc_contract(state.competition_mut()).await {
                        Ok(_) => {
                            if let Some(signed) = state.competition().signed_contract.clone() {
                                state.signing_complete(signed)
                            } else {
                                CompetitionStatus::AwaitingSignatures(state)
                            }
                        }
                        Err(e) => {
                            error!("Competition {} signing failed: {}", competition_id, e);
                            CompetitionStatus::AwaitingSignatures(state)
                                .fail(CompetitionError::FailedBroadcast(e.to_string()))
                        }
                    }
                }
            }

            CompetitionStatus::SigningComplete(mut state) => {
                match self
                    .sign_and_broadcast_funding_tx(state.competition_mut())
                    .await
                {
                    Ok(_) => {
                        if let Some(tx) = state.competition().funding_transaction.clone() {
                            state.funding_broadcasted(tx)
                        } else {
                            CompetitionStatus::SigningComplete(state)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Competition {} funding broadcast failed: {}",
                            competition_id, e
                        );
                        CompetitionStatus::SigningComplete(state)
                            .fail(CompetitionError::FailedBroadcast(e.to_string()))
                    }
                }
            }

            CompetitionStatus::FundingBroadcasted(mut state) => {
                // Settle hold invoices based on configured confirmation requirement
                // If invoice_settlement_confirmations is 0, settle immediately at broadcast
                // Otherwise, wait for the required confirmations before settling
                let should_settle = if self.invoice_settlement_confirmations == 0 {
                    // Settle immediately at broadcast time
                    state.competition().invoices_settled_at.is_none()
                } else {
                    // Check if we have enough confirmations to settle
                    if let Some(funding_tx) = &state.competition().funding_transaction {
                        let txid = funding_tx.compute_txid();
                        match self.transaction_confirmations(&txid).await {
                            Ok(Some(confirmations)) => {
                                confirmations >= self.invoice_settlement_confirmations
                                    && state.competition().invoices_settled_at.is_none()
                            }
                            _ => false,
                        }
                    } else {
                        false
                    }
                };

                if should_settle {
                    info!(
                        "Settling hold invoices for competition {} (required confirmations: {})",
                        competition_id, self.invoice_settlement_confirmations
                    );
                    if let Err(e) = self.settle_competition_invoices(competition_id).await {
                        error!(
                            "Competition {} failed to settle invoices: {}",
                            competition_id, e
                        );
                    } else {
                        state.competition_mut().invoices_settled_at =
                            Some(OffsetDateTime::now_utc());
                    }
                }

                // Continue checking for funding confirmation
                match self
                    .check_funding_confirmation(state.competition_mut())
                    .await
                {
                    Ok(_) => {
                        if state.competition().funding_confirmed_at.is_some() {
                            state.funding_confirmed()
                        } else {
                            CompetitionStatus::FundingBroadcasted(state)
                        }
                    }
                    // A chain read that fails while the funding confirms is an outage of the chain
                    // backends, not a fault of the competition, and its funding may already have
                    // spent the escrows: an Arkade batch's always has. So it is tried again,
                    // backing off (`CompetitionStatus::next_check`), as after confirmation, and
                    // never fails the competition. Six failures in a row used to fail it for good,
                    // and nothing resumed it while the pot sat in the contract.
                    Err(e) => {
                        warn!(
                            "Competition {competition_id} cannot check its funding confirmation, \
                             and tries again: {e:#}"
                        );
                        retry_settlement(
                            CompetitionStatus::FundingBroadcasted(state),
                            CompetitionError::FailedFundingConfirmation(format!("{e:#}")),
                        )
                    }
                }
            }

            CompetitionStatus::FundingConfirmed(mut state) => {
                state.competition_mut().funding_settled_at = Some(OffsetDateTime::now_utc());
                info!(
                    "Competition {} funding confirmed, invoices settled",
                    competition_id
                );
                state.funding_settled()
            }

            CompetitionStatus::FundingSettled(state) => state.await_attestation(),

            CompetitionStatus::AwaitingAttestation(mut state) => {
                match self.check_oracle_attestation(state.competition_mut()).await {
                    Ok(_) => {
                        if let Some(attestation) = state.competition().attestation {
                            state.attested(attestation)
                        } else if state.competition().expiry_broadcasted_at.is_some() {
                            // The expiry transaction went out as the outcome transaction, so
                            // the competition settles from there, as its stored fields say.
                            CompetitionStatus::from(state.into_competition())
                        } else {
                            CompetitionStatus::AwaitingAttestation(state)
                        }
                    }
                    Err(e) => {
                        if e.downcast_ref::<OracleError>()
                            .is_some_and(|oe| oe.is_transient())
                        {
                            warn!(
                                "Competition {} attestation check hit transient error, will retry: {}",
                                competition_id, e
                            );
                        } else {
                            error!(
                                "Competition {} attestation check failed, will retry: {}",
                                competition_id, e
                            );
                            return retry_settlement(
                                CompetitionStatus::AwaitingAttestation(state),
                                CompetitionError::FailedCheckingAttestation(e.to_string()),
                            );
                        }
                        CompetitionStatus::AwaitingAttestation(state)
                    }
                }
            }

            CompetitionStatus::Attested(mut state) => {
                match self
                    .publish_outcome_transaction(state.competition_mut())
                    .await
                {
                    Ok(_) => {
                        if let Some(tx) = state.competition().outcome_transaction.clone() {
                            state.outcome_broadcasted(tx)
                        } else {
                            CompetitionStatus::Attested(state)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Competition {} outcome broadcast failed, will retry: {}",
                            competition_id, e
                        );
                        retry_settlement(
                            CompetitionStatus::Attested(state),
                            CompetitionError::FailedBroadcast(e.to_string()),
                        )
                    }
                }
            }

            // Only rows from before the expiry transaction was recorded as the outcome
            // transaction load in this state; settle them the same way.
            CompetitionStatus::ExpiryBroadcasted(state) => {
                let mut competition = state.into_competition();
                match competition
                    .signed_contract
                    .as_ref()
                    .and_then(|contract| contract.expiry_tx())
                {
                    Some(expiry_tx) if competition.settled_by_expiry() => {
                        competition.outcome_transaction = Some(expiry_tx);
                        competition.outcome_broadcasted_at = competition.expiry_broadcasted_at;
                        CompetitionStatus::OutcomeBroadcasted(OutcomeBroadcasted::from_competition(
                            competition,
                        ))
                    }
                    _ => CompetitionStatus::ExpiryBroadcasted(ExpiryBroadcasted::from_competition(
                        competition,
                    )),
                }
            }

            CompetitionStatus::OutcomeBroadcasted(mut state) => {
                self.bump_stuck_settlement_tx(state.competition()).await;
                match self
                    .publish_delta_transactions(state.competition_mut())
                    .await
                {
                    Ok(_) => {
                        if state.competition().delta_broadcasted_at.is_some() {
                            state.delta_broadcasted()
                        } else {
                            CompetitionStatus::OutcomeBroadcasted(state)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Competition {} delta broadcast failed, will retry: {}",
                            competition_id, e
                        );
                        retry_settlement(
                            CompetitionStatus::OutcomeBroadcasted(state),
                            CompetitionError::FailedBroadcast(e.to_string()),
                        )
                    }
                }
            }

            CompetitionStatus::DeltaBroadcasted(mut state) => {
                self.bump_stuck_settlement_tx(state.competition()).await;
                match self
                    .publish_delta2_transactions(state.competition_mut())
                    .await
                {
                    Ok(_) => {
                        if state.competition().completed_at.is_some() {
                            state.completed()
                        } else {
                            CompetitionStatus::DeltaBroadcasted(state)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Competition {} delta2 broadcast failed, will retry: {}",
                            competition_id, e
                        );
                        retry_settlement(
                            CompetitionStatus::DeltaBroadcasted(state),
                            CompetitionError::FailedBroadcast(e.to_string()),
                        )
                    }
                }
            }

            CompetitionStatus::Completed(_)
            | CompetitionStatus::Failed(_)
            | CompetitionStatus::Cancelled(_) => status,
        }
    }

    async fn transaction_confirmations(&self, txid: &Txid) -> Result<Option<u32>, anyhow::Error> {
        let Some(height) = self.bitcoin.get_tx_confirmation_height(txid).await? else {
            return Ok(None);
        };
        let tip = self.bitcoin.get_current_height().await?;
        Ok(Some(confirmation_depth(tip, height)))
    }

    async fn renew_funding_reservation(
        &self,
        competition: &Competition,
    ) -> Result<(), anyhow::Error> {
        if competition.funding_broadcasted_at.is_none() {
            if let Some(encoded) = &competition.funding_psbt_base64 {
                let psbt = Psbt::from_str(encoded)?;
                self.bitcoin
                    .reserve_psbt_inputs_until(
                        &psbt,
                        competition.funding_reservation_deadline(OffsetDateTime::now_utc())?,
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn check_escrow_confirmations<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        let tickets = self.competition_store.get_tickets(competition.id).await?;
        debug!("Checking escrow confirmations: {:?}", tickets);

        let mut all_confirmed = true;
        let mut pending_txids = Vec::new();

        for (_, ticket) in tickets {
            if let Some(escrow_tx_hex) = &ticket.escrow_transaction {
                let bytes = hex::decode(escrow_tx_hex)
                    .map_err(|e| anyhow!("Failed to decode escrow transaction: {}", e))?;
                let escrow_tx: Transaction = deserialize(&bytes)
                    .map_err(|e| anyhow!("Failed to deserialize escrow transaction: {}", e))?;

                let txid = escrow_tx.compute_txid();

                // Check if transaction has required confirmations
                match self.transaction_confirmations(&txid).await? {
                    Some(confirmations) if confirmations >= self.required_confirmations => {
                        debug!(
                            "Escrow transaction {} has {} confirmations for ticket {}",
                            txid, confirmations, ticket.id
                        );
                    }
                    Some(confirmations) => {
                        debug!(
                                "Escrow transaction {} has {} of {} required confirmations for ticket {}",
                                txid, confirmations, self.required_confirmations, ticket.id
                            );
                        all_confirmed = false;
                        pending_txids.push(txid);
                    }
                    None => {
                        debug!(
                            "Escrow transaction {} not found on-chain for ticket {}",
                            txid, ticket.id
                        );
                        all_confirmed = false;
                        pending_txids.push(txid);
                    }
                }
            }
        }

        if all_confirmed {
            competition.escrow_funds_confirmed_at = Some(OffsetDateTime::now_utc());
            debug!("All escrow funds confirmed");
        } else {
            debug!(
                "Competition {} waiting for {} escrow transactions to confirm",
                competition.id,
                pending_txids.len()
            );
        }
        competition.errors = vec![];

        Ok(competition)
    }

    async fn submit_event_to_oracle<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        if competition.event_created_at.is_none() {
            if competition.event_announcement.is_none() {
                let pool = self.pool_of(competition).await?;
                let event: Event = if let Some((settings, _)) = &pool {
                    // A pool's event copies its queued competition's lines, and is checked
                    // against the terms its players consented to.
                    self.create_pool_event(competition, settings).await?
                } else {
                    match self
                        .oracle_client
                        .create_event(competition.event_submission.clone())
                        .await
                    {
                        Ok(event) => Ok(event),
                        Err(OracleError::NotFound(e)) => Err(Error::NotFound(e)),
                        Err(OracleError::BadRequest(e)) => Err(Error::BadRequest(e)),
                        Err(e) => Err(Error::OracleFailed(e)),
                    }?
                };
                debug!(
                    "Created competition's {} oracle event: {:?}",
                    competition.id, event
                );

                competition.event_announcement = Some(event.event_announcement);
            }
            competition.event_created_at = Some(OffsetDateTime::now_utc());
            competition.errors = vec![];
        }
        Ok(competition)
    }

    pub(super) async fn submit_entries_to_oracle<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        let entries = self
            .competition_store
            .get_competition_entries(competition.id, vec![EntryStatus::Paid])
            .await
            .map_err(|e| {
                anyhow!(
                    "Failed to get entries for competition {}: {}",
                    competition.id,
                    e
                )
            })?;

        if entries.is_empty() {
            return Err(anyhow!(
                "No paid entries found for competition {}",
                competition.id
            ));
        }

        let mut oracle_entries: Vec<AddEventEntry> = Vec::new();
        for entry in entries {
            oracle_entries.push(entry.entry_submission);
        }

        if oracle_entries.is_empty() {
            return Err(anyhow!(
                "No valid entry submissions found for competition {}",
                competition.id,
            ));
        }

        if oracle_entries.len() != competition.event_submission.total_allowed_entries {
            return Err(anyhow!(
                "Entry submissions {} do not match the total allowed entries {} for competition {}",
                oracle_entries.len(),
                competition.event_submission.total_allowed_entries,
                competition.id,
            ));
        }

        info!(
            "Submitting {} entries to oracle for competition {}",
            oracle_entries.len(),
            competition.id,
        );

        let event_entries = AddEventEntries {
            event_id: competition.id,
            entries: oracle_entries,
        };

        if competition.entries_submitted_at.is_none() {
            self.oracle_client
                .submit_entries(event_entries)
                .await
                .map_err(|e| anyhow!("Failed to submit entries to oracle: {:?}", e))?;

            competition.entries_submitted_at = Some(OffsetDateTime::now_utc());
        }
        info!(
            "Successfully submitted entries to oracle for competition {}",
            competition.id
        );
        competition.errors = vec![];

        Ok(competition)
    }

    pub async fn create_funding_psbt<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        debug!("Creating transactions for competition: {}", competition.id);

        let Some(event_announcement) = competition.event_announcement.clone() else {
            return Err(anyhow!(
                "Event announcement not found for competition {}",
                competition.id
            ));
        };
        if competition.public_nonces.is_some() {
            return Ok(competition);
        }
        let mut entries = self
            .competition_store
            .get_competition_entries(competition.id, vec![EntryStatus::Paid])
            .await?;
        // Sort entries by ticket_id to ensure player indices match the ticket order
        // used when creating keymeld subset definitions at competition creation time
        entries.sort_by_key(|entry| entry.ticket_id);
        debug!("Competition entries {:?}", entries);
        let tickets = self.competition_store.get_tickets(competition.id).await?;

        let players = generate_players(&entries, &tickets)?;

        debug!("Generated players:");
        for (i, player) in players.iter().enumerate() {
            debug!(
                "Player {}: pubkey={:?}, ticket_hash={:?}, payout_hash={:?}",
                i, player.pubkey, player.ticket_hash, player.payout_hash
            );
        }

        let outcome_payouts = if let Some(params) = &competition.contract_parameters {
            params.outcome_payouts.clone()
        } else if let Some((settings, record)) = self.pool_of(competition).await? {
            // A pool's players consented to one pool payout table, whatever pool they are in.
            self.accepted_pool_payouts(competition, &settings, &record.members, &entries)
                .await?
        } else if let Some(accepted) = self
            .accepted_outcome_payouts(competition.id, &entries)
            .await?
        {
            accepted
        } else {
            generate_payouts(competition, &entries, &players)?
        };
        debug!("Generated outcome payouts:");
        for (outcome, weights) in &outcome_payouts {
            debug!("Outcome {:?}: weights={:?}", outcome, weights);
        }

        let contract_amount_sats = competition.event_submission.total_competition_pool;

        // A contract is built once, with the options its competition was created with, and
        // stored: it is never rebuilt with other options, which would change its transactions.
        let contract_params = match competition.contract_parameters.clone() {
            Some(params) => params,
            None => {
                let mut params = ContractParameters {
                    market_maker: dlctix::MarketMaker {
                        pubkey: self.public_key,
                    },
                    players,
                    event: event_announcement.clone(),
                    outcome_payouts,
                    // An Arkade competition's is the rate its kickoff check passed at.
                    fee_rate: self.checked_contract_fee_rate(competition).await?,
                    funding_value: Amount::from_sat(contract_amount_sats as u64),
                    relative_locktime_block_delta: self.contract_locktime(competition).await?,
                    anchor: None,
                    outcome_bound_splits: false,
                };
                competition
                    .event_submission
                    .contract_options()
                    .apply(&mut params);
                // A competition created before the options that pays more than one place still
                // needs its splits bound to their outcome: nothing is signed yet.
                if !params.outcome_bound_splits
                    && coordinator_escrow::contract_options::outcomes_share_winners(&params)
                {
                    params.outcome_bound_splits = true;
                }
                params
            }
        };
        competition.contract_parameters = Some(contract_params.clone());

        let funding_output = contract_params.funding_output()?;

        let funding_script = funding_output.script_pubkey.clone();
        debug!("Contract params have been built");
        let coordinator_pubkey = self.bitcoin.get_public_key().await?;
        let entries_lookup = entries
            .iter()
            .map(|user_entry| (user_entry.id, user_entry))
            .collect::<HashMap<_, _>>();

        // An Arkade competition is funded in an Arkade batch at kickoff, not from a wallet PSBT.
        let ark_funded = self.competition_store.is_ark_funded(competition.id).await?;
        let legacy_funding = if ark_funded {
            None
        } else {
            // When escrow is disabled, the coordinator funds the contract directly from its wallet
            // When escrow is enabled, we use the escrow transactions from each ticket
            let escrow_inputs: Vec<ForeignUtxo> = if self.escrow_enabled {
                tickets
                    .values()
                    .map(|ticket| {
                        let hex_data = ticket
                            .escrow_transaction
                            .clone()
                            .ok_or_else(|| anyhow!("Missing escrow transaction"))?;

                        let bytes = hex::decode(&hex_data)
                            .map_err(|e| anyhow!("Failed to decode escrow transaction: {}", e))?;

                        let transaction: Transaction = deserialize(&bytes).map_err(|e| {
                            anyhow!("Failed to deserialize escrow transaction: {}", e)
                        })?;
                        debug!("Escrow transaction: {:?}", transaction);
                        let outpoint = get_escrow_outpoint(
                            &transaction,
                            Amount::from_sat(competition.event_submission.entry_fee as u64),
                        )?;

                        let escrow_output = transaction
                            .output
                            .get(outpoint.vout as usize)
                            .ok_or_else(|| {
                                anyhow!("Escrow output not found at index {}", outpoint.vout)
                            })?
                            .clone();

                        let user_pubkey = &entries_lookup
                            .get(&ticket.entry_id.unwrap())
                            .ok_or_else(|| anyhow!("Missing entry for ticket {}", ticket.id))?
                            .ephemeral_pubkey;

                        let btc_pubkey = ticket.ephemeral_pubkey.as_ref().ok_or_else(|| {
                            anyhow!("Missing btc_pubkey for ticket {}", ticket.id)
                        })?;

                        if btc_pubkey != user_pubkey {
                            return Err(anyhow!(
                                "Entry public key {} must match ticket escrow public key {}",
                                user_pubkey,
                                btc_pubkey
                            ));
                        }

                        let user_pubkey = BdkPublicKey::from_str(user_pubkey)
                            .map_err(|e| anyhow!("Failed to parse user public key: {}", e))?;
                        let payment_hash_from_ticket = parse_hash32(&ticket.hash)?;
                        let preimage = self
                            .competition_store
                            .ticket_preimage(ticket)
                            .map_err(|e| anyhow!("Failed to read ticket preimage: {}", e))?;
                        let payment_hash_from_preimage =
                            sha256::Hash::hash(&preimage).to_byte_array();

                        debug!(
                            "Payment hash from ticket.hash: {}",
                            hex::encode(payment_hash_from_ticket)
                        );
                        debug!(
                            "Payment hash from preimage: {}",
                            hex::encode(payment_hash_from_preimage)
                        );

                        if payment_hash_from_ticket != payment_hash_from_preimage {
                            return Err(anyhow!("Payment hash mismatch for ticket {}", ticket.id));
                        }

                        // Use the hash that was used when creating the escrow
                        let payment_hash = payment_hash_from_preimage;

                        let escrow_descriptor = escrow_descriptor_for_output(
                            &coordinator_pubkey,
                            &user_pubkey,
                            &payment_hash,
                            &escrow_output,
                        )?;

                        let witness_script = escrow_descriptor.explicit_script().map_err(|e| {
                            anyhow!("Failed to extract witness script from descriptor: {}", e)
                        })?;

                        Ok(ForeignUtxo {
                            outpoint,
                            psbt: Input {
                                witness_utxo: Some(escrow_output.clone()),
                                non_witness_utxo: Some(transaction),
                                witness_script: Some(witness_script),
                                ..Default::default()
                            },
                            satisfaction_weight: escrow_descriptor
                                .max_weight_to_satisfy()
                                .map_err(|e| anyhow!("Failed to get satisfactory weight: {}", e))?,
                        })
                    })
                    .collect::<Result<Vec<_>, anyhow::Error>>()?
            } else {
                // Escrow disabled - coordinator wallet funds the contract directly
                debug!("Escrow disabled - using coordinator wallet UTXOs for funding");
                vec![]
            };

            debug!("Contract amount: {}", contract_amount_sats);
            debug!(
                "Escrow inputs: {} (escrow_enabled={})",
                escrow_inputs.len(),
                self.escrow_enabled
            );

            let psbt = match &competition.funding_psbt_base64 {
                Some(encoded) => Psbt::from_str(encoded)?,
                None => {
                    self.bitcoin
                        .build_psbt(
                            funding_script.clone(),
                            Amount::from_sat(contract_amount_sats as u64),
                            contract_params.fee_rate,
                            vec![],
                            escrow_inputs,
                        )
                        .await?
                }
            };
            if let Err(error) = self
                .bitcoin
                .reserve_psbt_inputs_until(
                    &psbt,
                    competition.funding_reservation_deadline(OffsetDateTime::now_utc())?,
                )
                .await
            {
                if competition.funding_psbt_base64.is_none() {
                    if let Err(release_error) = self.bitcoin.release_psbt_inputs(&psbt).await {
                        warn!("Failed to release new funding inputs: {}", release_error);
                    }
                }
                return Err(error);
            }

            let funding_txid = psbt.unsigned_tx.compute_txid();
            debug!("unsigned funding txid: {:?}", funding_txid);

            let funding_output_index = psbt
                .unsigned_tx
                .output
                .iter()
                .position(|output| {
                    output.script_pubkey == funding_script
                        && output.value == Amount::from_sat(contract_amount_sats as u64)
                })
                .ok_or_else(|| anyhow!("Funding output not found in PSBT"))?;

            let funding_outpoint = OutPoint {
                txid: funding_txid,
                vout: funding_output_index as u32,
            };

            if competition.funding_psbt_base64.is_none() {
                competition.funding_psbt_base64 = Some(psbt.to_string());
                competition.funding_outpoint = Some(funding_outpoint);
            }

            // Note: word of warning, the ticketed_dlc may be very large in memory depending on the contract params
            let ticketed_dlc = TicketedDLC::new(contract_params.clone(), funding_outpoint)?;
            debug!("Built ticketed dlc");
            Some((ticketed_dlc, funding_outpoint))
        };

        if self.is_keymeld_enabled() {
            // Keymeld flow: Retrieve keygen session (created at competition creation) and register participants
            info!(
                "Using Keymeld for MuSig2 signing for competition {}",
                competition.id
            );

            // Retrieve the keygen session created at competition creation time
            let stored_session = self
                .competition_store
                .get_keymeld_session(competition.id)
                .await
                .map_err(|e| anyhow!("Failed to get keymeld session: {}", e))?
                .ok_or_else(|| {
                    anyhow!(
                        "No keymeld session found for competition {} - was keymeld enabled at competition creation?",
                        competition.id
                    )
                })?;

            let keygen_session = self.restore_keymeld_session(&stored_session)?;

            info!(
                "Retrieved keymeld keygen session {} for competition {}, registering participants",
                keygen_session.session_id, competition.id
            );

            // Use ticket_id as keymeld user_id for each player
            let player_user_ids: Vec<UserId> = entries
                .iter()
                .map(|entry| UserId::from(entry.ticket_id))
                .collect();

            let automatic_payouts = self
                .competition_store
                .has_automatic_payouts(competition.id)
                .await?;
            for (entry, user_id) in entries.iter().zip(player_user_ids.iter()) {
                let registration_data = self.keymeld_registration(entry).await?;
                if automatic_payouts && registration_data.payout_policy.is_none() {
                    return Err(anyhow!(
                        "Entry {} is missing its accepted payout policy",
                        entry.id
                    ));
                }
                self.keymeld
                    .register_participant(&keygen_session, user_id.clone(), &registration_data)
                    .await
                    .map_err(|error| {
                        anyhow!("Participant {user_id} registration failed: {error}")
                    })?;
            }

            // For keymeld, we don't use local nonces - set a placeholder to indicate keymeld mode
            // The actual aggregate key is stored in the keygen session after completion
            if competition.public_nonces.is_none() {
                // Create empty SigMap to indicate keymeld mode (no local nonces)
                competition.public_nonces = Some(SigMap {
                    by_outcome: BTreeMap::new(),
                    by_win_condition: BTreeMap::new(),
                });
            }
        } else {
            // Traditional MuSig2 flow: Generate local nonces
            let (ticketed_dlc, funding_outpoint) = legacy_funding
                .ok_or_else(|| anyhow!("An Arkade competition needs Keymeld to sign"))?;
            let signing_session =
                self.create_signing_session(ticketed_dlc, &funding_outpoint, &contract_params)?;
            debug!("Started musig nonce sharing round");
            if competition.public_nonces.is_none() {
                competition.public_nonces = Some(signing_session.our_public_nonces().to_owned());
            }
        }

        competition.contracted_at = Some(OffsetDateTime::now_utc());
        competition.errors = vec![];

        Ok(competition)
    }

    fn create_signing_session(
        &self,
        dlc: TicketedDLC,
        funding_outpoint: &OutPoint,
        parameters: &ContractParameters,
    ) -> Result<SigningSession<NonceSharingRound>, anyhow::Error> {
        let mut rng = create_deterministic_rng(funding_outpoint, self.private_key, parameters)?;
        Ok(SigningSession::new(dlc, &mut rng, self.private_key)?)
    }

    /// Aggregate nonces from all participants and generate coordinator's partial signatures
    ///
    /// When keymeld is enabled, this step is skipped - keymeld handles nonce aggregation
    /// and partial signature generation internally during the signing session.
    pub async fn generate_aggregate_nonces_and_coord_partial_signatures<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        // When keymeld is enabled, skip this step - keymeld handles nonce aggregation internally
        if self.is_keymeld_enabled() {
            info!(
                "Keymeld mode: skipping nonce aggregation for competition {} (handled by keymeld)",
                competition.id
            );
            // Set placeholder values to allow state transition
            if competition.aggregated_nonces.is_none() {
                competition.aggregated_nonces = Some(SigMap {
                    by_outcome: BTreeMap::new(),
                    by_win_condition: BTreeMap::new(),
                });
            }
            if competition.partial_signatures.is_none() {
                competition.partial_signatures = Some(SigMap {
                    by_outcome: BTreeMap::new(),
                    by_win_condition: BTreeMap::new(),
                });
            }
            competition.errors = vec![];
            return Ok(competition);
        }

        // Traditional MuSig2 flow
        let Some(contract_parameters) = &competition.contract_parameters else {
            return Err(anyhow!("contract parameters don't exists, failed publishing competition {} funding transaction", competition.id));
        };
        let Some(funding_outpoint) = &competition.funding_outpoint else {
            return Err(anyhow!("funding outpoint doesn't exists, failed publishing competition {} funding transaction", competition.id));
        };
        let Some(our_nonces) = competition.public_nonces.as_ref() else {
            return Err(anyhow!("coordinator nonces missing"));
        };

        let ticketed_dlc =
            TicketedDLC::new(contract_parameters.to_owned(), funding_outpoint.to_owned())?;

        let signing_session =
            self.create_signing_session(ticketed_dlc, funding_outpoint, contract_parameters)?;

        // Verify our stored nonces match what would be generated
        if signing_session.our_public_nonces() != our_nonces {
            return Err(anyhow!("coordinator nonce mismatch"));
        }
        debug!("our_nonces: {:?}", our_nonces);

        let received_nonces = self.get_received_nonces(competition.id).await?;
        debug!("received_nonces: {:?}", received_nonces);
        let coordinator_sessions =
            signing_session.aggregate_nonces_and_compute_partial_signatures(received_nonces)?;
        debug!(
            "Received_nonces aggregated nonces 1: {:?}",
            coordinator_sessions.aggregated_nonces()
        );
        if competition.aggregated_nonces.is_none() {
            competition.aggregated_nonces =
                Some(coordinator_sessions.aggregated_nonces().to_owned());
        }
        if competition.partial_signatures.is_none() {
            competition.partial_signatures =
                Some(coordinator_sessions.our_partial_signatures().to_owned());
        }
        competition.errors = vec![];

        Ok(competition)
    }

    /// Have Keymeld sign every transaction of `ticketed_dlc` for `competition`.
    ///
    /// This verifies the accepted roster, binds any automatic payout contract to the DLC's funding outpoint, and signs.
    /// The caller must still verify the signatures as the market maker.
    /// An Arkade kickoff calls this inside the batch, once the funding outpoint is known.
    pub async fn keymeld_contract_signatures(
        &self,
        competition: &Competition,
        ticketed_dlc: &TicketedDLC,
    ) -> Result<ContractSignatures, anyhow::Error> {
        info!(
            "Using Keymeld for DLC signing for competition {}",
            competition.id
        );

        // Retrieve stored keygen session and decrypt the session secret
        let stored_session = self
            .competition_store
            .get_keymeld_session(competition.id)
            .await
            .map_err(|e| anyhow!("Failed to get keymeld session: {}", e))?
            .ok_or_else(|| {
                anyhow!(
                    "No keymeld session found for competition {}",
                    competition.id
                )
            })?;

        let keygen_session = self.restore_keymeld_session(&stored_session)?;

        // Get signing data from ticketed DLC
        let signing_data = ticketed_dlc.signing_data()?;

        // Get entries to build player_user_ids for subset definitions
        // Sort by ticket_id to match the order used in keymeld subset definitions
        let mut entries = self
            .competition_store
            .get_competition_entries(competition.id, vec![EntryStatus::Paid])
            .await?;
        entries.sort_by_key(|entry| entry.ticket_id);
        let player_user_ids: Vec<UserId> = entries
            .iter()
            .map(|entry| UserId::from(entry.ticket_id))
            .collect();

        self.verify_keymeld_competition(competition, &keygen_session)
            .await?;

        self.bind_automatic_contract(
            competition,
            &keygen_session,
            &entries,
            ticketed_dlc.params(),
            ticketed_dlc.funding_outpoint(),
        )
        .await?;

        // Call keymeld to perform batch signing
        let dlc_signatures = self
            .keymeld
            .sign_dlc_batch(
                &keygen_session,
                &signing_data,
                ticketed_dlc.params(),
                player_user_ids,
            )
            .await
            .map_err(|e| anyhow!("Keymeld signing failed: {}", e))?;

        info!(
            "Keymeld signing completed for competition {} with {} outcome signatures and {} split signatures",
            competition.id,
            dlc_signatures.outcome_signatures.len(),
            dlc_signatures.split_signatures.len()
        );

        Ok(ContractSignatures {
            expiry_tx_signature: dlc_signatures.expiry_signature,
            outcome_tx_signatures: dlc_signatures.outcome_signatures,
            split_tx_signatures: dlc_signatures.split_signatures,
        })
    }

    /// Sign the DLC contract by aggregating all partial signatures
    ///
    /// When keymeld is enabled, signing is coordinated via the keymeld service which
    /// handles nonce aggregation and signature generation internally.
    pub async fn sign_dlc_contract<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        let Some(contract_parameters) = &competition.contract_parameters else {
            return Err(anyhow!(
                "contract parameters don't exists, failed signing competition dlc contract {}",
                competition.id
            ));
        };
        let Some(funding_outpoint) = &competition.funding_outpoint else {
            return Err(anyhow!(
                "funding outpoint doesn't exists, failed signing competition dlc contract {}",
                competition.id
            ));
        };

        let ticketed_dlc =
            TicketedDLC::new(contract_parameters.to_owned(), funding_outpoint.to_owned())?;

        if self.is_keymeld_enabled() {
            let contract_signatures = self
                .keymeld_contract_signatures(competition, &ticketed_dlc)
                .await?;

            // The market maker's verification covers every signature in the
            // contract; a bad set would lock the funding output until every
            // player cooperates, so the contract is only accepted once verified.
            let market_maker = ticketed_dlc.params().market_maker.pubkey;
            let signed_contract = ticketed_dlc
                .into_signed_contract(market_maker, contract_signatures)
                .map_err(|e| anyhow!("keymeld produced an invalid contract signature set: {e}"))?;

            if competition.signed_contract.is_none() {
                competition.signed_contract = Some(signed_contract);
                competition.signed_at = Some(OffsetDateTime::now_utc());
            }
        } else {
            // Traditional MuSig2 flow
            let Some(coordinator_partial_sigantures) = competition.partial_signatures.clone()
            else {
                return Err(anyhow!(
                    "coordinator partial signatures do not exist, failed signing competition dlc contract {}",
                    competition.id
                ));
            };

            let Some(coordinator_nonces) = competition.public_nonces.as_ref() else {
                return Err(anyhow!("coordinator nonces missing"));
            };

            let signing_session =
                self.create_signing_session(ticketed_dlc, funding_outpoint, contract_parameters)?;

            if signing_session.our_public_nonces() != coordinator_nonces {
                return Err(anyhow!("coordinator nonce mismatch"));
            }

            let received_nonces = self.get_received_nonces(competition.id).await?;
            debug!("Received all aggregate nonces from entries");

            let coordinator_session =
                signing_session.aggregate_nonces_and_compute_partial_signatures(received_nonces)?;
            debug!("Built coordinator session before publishing");

            if *coordinator_session.our_partial_signatures() != coordinator_partial_sigantures {
                return Err(anyhow!("coordinator partial signatures mismatch"));
            }

            let final_signatures_by_sender: BTreeMap<Point, FinalSignatures> =
                self.get_final_sigs_by_sender(competition.id).await?;
            let mut partial_sigs_by_sender: BTreeMap<Point, SigMap<PartialSignature>> =
                BTreeMap::new();

            for (sender_pubkey, final_signature) in &final_signatures_by_sender {
                match coordinator_session
                    .verify_partial_signatures(*sender_pubkey, &final_signature.partial_signatures)
                {
                    Ok(_) => {
                        partial_sigs_by_sender
                            .insert(*sender_pubkey, final_signature.partial_signatures.clone());

                        debug!(
                            "✓ Signature verification succeeded for player {}",
                            sender_pubkey
                        )
                    }
                    Err(e) => {
                        error!(
                            "✗ Signature verification failed for player {}: {}",
                            sender_pubkey, e
                        );
                        return Err(anyhow!(
                            "Signature verification failed for {:?}: {}",
                            sender_pubkey,
                            e
                        ));
                    }
                }
            }

            debug!("Verified all partial signatures");

            let signed_contract =
                coordinator_session.aggregate_all_signatures(partial_sigs_by_sender)?;

            debug!("Signed dlc contract");
            if competition.signed_contract.is_none() {
                competition.signed_contract = Some(signed_contract);
                competition.signed_at = Some(OffsetDateTime::now_utc());
            }
        }

        competition.errors = vec![];
        Ok(competition)
    }

    async fn sign_and_broadcast_funding_tx<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        if self.is_keymeld_enabled() {
            let stored = self
                .competition_store
                .get_keymeld_session(competition.id)
                .await?
                .ok_or_else(|| anyhow!("Competition has no authorized Keymeld session"))?;
            let session = self.restore_keymeld_session(&stored)?;
            self.verify_keymeld_competition(competition, &session)
                .await?;
        }
        let Some(funding_psbt_base64) = competition.funding_psbt_base64.clone() else {
            return Err(anyhow!(
                        "Unsigned funding psbt doesn't exists, failed publishing competition {} funding transaction",
                        competition.id
                    ));
        };

        self.renew_funding_reservation(competition).await?;
        let mut funding_psbt = Psbt::from_str(&funding_psbt_base64)?;

        // When escrow is enabled, users sign their own funding PSBTs which need to be merged.
        // When escrow is disabled (hold invoice flow), the coordinator funds the DLC directly.
        if self.is_escrow_enabled() {
            let final_signatures_by_sender: BTreeMap<Point, FinalSignatures> =
                self.get_final_sigs_by_sender(competition.id).await?;

            if (final_signatures_by_sender.len() as u64) < competition.total_entries {
                return Err(anyhow!(
                    "Not enough final signatures for competition {}",
                    competition.id
                ));
            }

            for (sender_pubkey, final_signature) in &final_signatures_by_sender {
                let sender_key = BitcoinPublicKey::from_slice(&sender_pubkey.serialize())?;
                let sender_funding_psbt = Psbt::from_str(&final_signature.funding_psbt_base64)?;
                let copied =
                    merge_sender_signatures(&mut funding_psbt, &sender_funding_psbt, &sender_key)
                        .map_err(|e| anyhow!("Player {sender_pubkey}: {e}"))?;
                if copied == 0 {
                    return Err(anyhow!(
                        "Player {sender_pubkey} signed none of their escrow inputs"
                    ));
                }
                debug!(
                    "Copied {} escrow signatures from player {}",
                    copied, sender_pubkey
                );
            }
        } else {
            debug!(
                "Escrow disabled: coordinator signs funding PSBT directly (no user PSBTs to merge)"
            );
        }

        let funding_transaction = signed_funding_tx(self.bitcoin.clone(), funding_psbt).await?;

        debug!(
            "Broadcasting funding transaction: {:?}",
            funding_transaction
        );

        self.broadcast_or_known(&funding_transaction).await?;
        info!(
            "Competition {} funding tx broadcast: txid={}",
            competition.id,
            funding_transaction.compute_txid()
        );

        if competition.funding_broadcasted_at.is_none() {
            competition.funding_broadcasted_at = Some(OffsetDateTime::now_utc());
            competition.funding_transaction = Some(funding_transaction);
        }

        Ok(competition)
    }

    async fn check_funding_confirmation<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        let funding_tx = competition.funding_transaction.as_ref().ok_or_else(|| {
            anyhow!(
                "No funding transaction found for competition {}",
                competition.id
            )
        })?;

        let txid = funding_tx.compute_txid();
        match self.transaction_confirmations(&txid).await? {
            Some(confirmations) if confirmations >= self.required_confirmations => {
                info!(
                    "Funding transaction {} confirmed with {} confirmations for competition {}",
                    txid, confirmations, competition.id
                );
                if competition.funding_confirmed_at.is_none() {
                    competition.funding_confirmed_at = Some(OffsetDateTime::now_utc());
                }
            }
            Some(confirmations) => {
                debug!(
                    "Funding transaction {} has {} of {} required confirmations for competition {}",
                    txid, confirmations, self.required_confirmations, competition.id
                );
            }
            None => {
                debug!(
                    "Funding transaction {} not yet confirmed for competition {}",
                    txid, competition.id
                );
            }
        }
        competition.errors = vec![];

        Ok(competition)
    }

    pub async fn check_oracle_attestation<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        // A saved outcome is final even if the oracle later recovers or attests.
        if competition.attestation.is_some() || competition.expiry_broadcasted_at.is_some() {
            return Ok(competition);
        }
        if competition.signed_contract.is_none() {
            return Err(anyhow!(
                "No signed contract found for competition {}",
                competition.id
            ));
        }

        let oracle_result = self.record_oracle_attestation(competition).await;
        if matches!(&oracle_result, Ok(true)) {
            competition.errors.clear();
            return Ok(competition);
        }
        // Oracle transport, decoding and signature failures must not disable the
        // independently signed expiry transaction. Preserve the oracle error if
        // the chain has not yet admitted that fallback.
        if self.broadcast_expiry_if_due(competition).await? {
            if let Err(error) = oracle_result {
                warn!(
                    "Competition {} refunded despite oracle failure: {error}",
                    competition.id
                );
            }
            competition.errors.clear();
            return Ok(competition);
        }
        oracle_result?;
        Ok(competition)
    }

    async fn record_oracle_attestation(
        &self,
        competition: &mut Competition,
    ) -> Result<bool, anyhow::Error> {
        let event = self.oracle_client.get_event(&competition.id).await?;
        let Some(attestation) = event.attestation else {
            return Ok(false);
        };
        let outcome = competition
            .verify_event_attestation(&attestation)
            .map_err(|error| anyhow!("Oracle attestation verification failed: {error}"))?;
        info!(
            "Oracle attestation verified for competition {}: {}",
            competition.id, outcome
        );
        competition.attestation = Some(attestation);
        Ok(true)
    }

    async fn broadcast_expiry_if_due(
        &self,
        competition: &mut Competition,
    ) -> Result<bool, anyhow::Error> {
        if competition.expiry_broadcasted_at.is_some() {
            return Ok(true);
        }
        if competition.attestation.is_some() || competition.outcome_broadcasted_at.is_some() {
            return Ok(false);
        }
        let signed_contract = competition.signed_contract.as_ref().ok_or_else(|| {
            anyhow!(
                "No signed contract found for competition {}",
                competition.id
            )
        })?;
        let Some(expiry) = signed_contract.dlc().params().event.expiry else {
            return Ok(false);
        };
        let current_time = self
            .bitcoin
            .get_confirmed_blockchain_time(REQUIRED_CONFIRMATIONS_FOR_TIME)
            .await?;
        if current_time <= u64::from(expiry) {
            return Ok(false);
        }
        let expiry_tx = signed_contract.expiry_tx().ok_or_else(|| {
            anyhow!(
                "No expiry transaction found for competition {}",
                competition.id
            )
        })?;
        // Repeating this exact transaction after an uncertain response is safe;
        // only a successful broadcast selects and persists the expiry outcome.
        self.broadcast_or_known(&expiry_tx).await?;
        let now = OffsetDateTime::now_utc();
        info!(
            "Competition {} expired unattested; expiry tx broadcast: txid={}",
            competition.id,
            expiry_tx.compute_txid()
        );
        competition.expiry_broadcasted_at = Some(now);
        competition.outcome_transaction = Some(expiry_tx);
        competition.outcome_broadcasted_at = Some(now);
        Ok(true)
    }

    pub async fn publish_outcome_transaction<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        if competition.outcome_broadcasted_at.is_some() && competition.outcome_transaction.is_some()
        {
            info!(
                "Outcome transaction already published for competition {}, skipping",
                competition.id
            );
            return Ok(competition);
        }

        let Some(attestation) = competition.attestation else {
            return Err(anyhow!(
                "No attestation found for competition {}",
                competition.id
            ));
        };
        debug!(
            "attestation at publish_outcome_transaction: {:?}",
            attestation
        );
        let Some(signed_contract) = competition.signed_contract.as_ref() else {
            return Err(anyhow!(
                "No signed contract found for competition {}",
                competition.id
            ));
        };

        let Some(event_announcement) = competition.event_announcement.as_ref() else {
            return Err(anyhow!(
                "No event announcement found for competition {}",
                competition.id
            ));
        };

        let outcome = competition.get_current_outcome()?;

        let outcome_index = match outcome {
            Outcome::Attestation(i) => i,
            Outcome::Expiry => return Err(anyhow!("Unexpected expiry outcome")),
        };

        if !event_announcement.is_valid_outcome(&outcome) {
            return Err(anyhow!("Invalid outcome for this contract"));
        }

        let outcome_tx = signed_contract.signed_outcome_tx(outcome_index, attestation)?;

        let tx_hex = consensus::encode::serialize_hex(&outcome_tx);
        debug!("Raw transaction hex: {}", tx_hex);
        debug!("Transaction ID: {}", outcome_tx.compute_txid());
        competition.outcome_transaction = Some(outcome_tx.clone());
        if competition.outcome_broadcasted_at.is_none() {
            if let Err(error) = self.broadcast_or_known(&outcome_tx).await {
                if self.settle_on_confirmed_expiry(competition).await? {
                    return Ok(competition);
                }
                return Err(error);
            }
            info!(
                "Competition {} outcome tx broadcast: txid={}",
                competition.id,
                outcome_tx.compute_txid()
            );
            competition.outcome_broadcasted_at = Some(OffsetDateTime::now_utc());
            competition.errors = vec![];

            return Ok(competition);
        }

        if let Some(expiry) = event_announcement.expiry {
            let current_time = self
                .bitcoin
                .get_confirmed_blockchain_time(REQUIRED_CONFIRMATIONS_FOR_TIME)
                .await?;

            if current_time > expiry as u64 {
                // Get the expiry transaction
                let Some(expiry_tx) = signed_contract.expiry_tx() else {
                    return Err(anyhow!(
                        "No expiry transaction found for competition {}",
                        competition.id
                    ));
                };

                debug!(
                    "Broadcasting expiry transaction: {:?}",
                    expiry_tx.compute_txid()
                );

                if competition.expiry_broadcasted_at.is_none() {
                    debug!("expiry_tx: {:?}", expiry_tx);
                    self.broadcast_or_known(&expiry_tx).await?;
                    info!(
                        "Competition {} expiry tx broadcast: txid={}",
                        competition.id,
                        expiry_tx.compute_txid()
                    );
                    competition.expiry_broadcasted_at = Some(OffsetDateTime::now_utc())
                };

                return Ok(competition);
            }
        }

        competition.errors = vec![];
        Ok(competition)
    }

    /// Settle on the expiry outcome when the contract's expiry transaction confirmed in place of
    /// the outcome transaction the coordinator broadcast, or tried to. Anyone may broadcast the
    /// expiry transaction once the contract has expired, and both spend the funding output, so
    /// the outcome transaction can never confirm: retrying it used to stall the settlement for
    /// good. Payouts prepared for the attested outcome are never sent, since they no longer match
    /// what the expiry outcome owes (`payout_watcher::send_eligibility`). Returns whether the
    /// competition now settles on the expiry outcome.
    async fn settle_on_confirmed_expiry(
        &self,
        competition: &mut Competition,
    ) -> Result<bool, anyhow::Error> {
        if competition.settled_by_expiry() {
            return Ok(false);
        }
        let Some(expiry_tx) = competition
            .signed_contract
            .as_ref()
            .and_then(|contract| contract.expiry_tx())
        else {
            return Ok(false);
        };
        let expiry_txid = expiry_tx.compute_txid();
        let Some(height) = self
            .bitcoin
            .get_tx_confirmation_height(&expiry_txid)
            .await?
        else {
            return Ok(false);
        };
        let tip = self.bitcoin.get_current_height().await?;
        if confirmation_depth(tip, height) < EXPIRY_SWITCH_CONFIRMATIONS {
            info!(
                "Competition {}: its expiry transaction {expiry_txid} confirmed in place of its \
                 outcome transaction; it settles on the expiry outcome at {} confirmations",
                competition.id, EXPIRY_SWITCH_CONFIRMATIONS
            );
            return Ok(false);
        }
        warn!(
            "Competition {}: its expiry transaction {expiry_txid} confirmed in place of its outcome \
             transaction, so it settles on the expiry outcome: every player is owed an equal share",
            competition.id
        );
        let now = OffsetDateTime::now_utc();
        competition.expiry_broadcasted_at = Some(now);
        competition.outcome_transaction = Some(expiry_tx);
        competition.outcome_broadcasted_at = Some(now);
        competition.errors.clear();
        Ok(true)
    }

    /// Settle the contract once its outcome transaction confirmed: close it to the market maker
    /// when every winner was paid over Lightning, or else broadcast the split transaction, which
    /// gives each winner an output of their own.
    ///
    /// Lightning payouts are not cut off here. Each payout's deadline follows the winners'
    /// earliest on-chain claim (`payout_watcher::classify_output`), which is at least `delta`
    /// blocks after the split confirms, so payouts go on while the outcome output is unspent and
    /// after the split. A window an earlier release closed at its fixed cutoff, or one that passed
    /// while the coordinator was down, opens again.
    pub async fn publish_delta_transactions<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        let Some(signed_contract) = competition.signed_contract.as_ref() else {
            return Err(anyhow!(
                "No signed contract found for competition {}",
                competition.id
            ));
        };

        if competition.outcome_broadcasted_at.is_none() {
            return Err(anyhow!(
                "No outcome broadcast timestamp found for competition {}",
                competition.id
            ));
        };
        let Some(outcome_transaction) = competition.outcome_transaction.as_ref() else {
            return Err(anyhow!(
                "No outcome transaction found for competition {}",
                competition.id
            ));
        };
        let current_height = self.bitcoin.get_current_height().await?;
        let Some(outcome_height) = self
            .bitcoin
            .get_tx_confirmation_height(&outcome_transaction.compute_txid())
            .await?
        else {
            if self.settle_on_confirmed_expiry(competition).await? {
                return Ok(competition);
            }
            info!(
                "Outcome transaction not confirmed yet for competition {}",
                competition.id
            );
            return Ok(competition);
        };

        let blocks_since_outcome = current_height
            .checked_sub(outcome_height)
            .ok_or_else(|| anyhow!("LND chain tip is behind the outcome confirmation height"))?;
        let required_delta = signed_contract.params().relative_locktime_block_delta as u32;
        self.reopen_payout_window(competition.id).await?;

        let outcome = competition.get_current_outcome()?;
        let winners = signed_contract
            .params()
            .outcome_payouts
            .get(&outcome)
            .ok_or_else(|| anyhow!("No payout mapping found for outcome"))?;
        let entries = self
            .competition_store
            .get_competition_entries(competition.id, vec![EntryStatus::Paid])
            .await?;
        let paid_out = self
            .competition_store
            .paid_out_entries(competition.id)
            .await?;
        let winner_entries = winner_entries(signed_contract.params(), winners, &entries);
        let paid_winners: Vec<(PlayerIndex, &UserEntry)> = winner_entries
            .iter()
            .copied()
            .filter(|(_, entry)| paid_and_released(entry, &paid_out))
            .filter(|(_, entry)| !winner_output_settled(entry))
            .collect();

        // Any winner may broadcast the split transaction once the outcome is `delta` blocks deep.
        // Once it is on chain the outcome output is spent, so a close of the whole outcome can
        // never confirm: each winner's own output settles instead.
        let split_on_chain = match signed_contract.unsigned_split_tx(&outcome) {
            Some(split) => self
                .bitcoin
                .get_tx_confirmation_height(&split.compute_txid())
                .await?
                .is_some(),
            None => false,
        };

        info!(
            "Competition {} delta check: outcome={:?}, winners={}, paid_winners={}, entries={}, \
             blocks_since_outcome={}, split_on_chain={}",
            competition.id,
            outcome,
            winners.len(),
            paid_winners.len(),
            entries.len(),
            blocks_since_outcome,
            split_on_chain
        );

        if !split_on_chain && competition.delta_broadcasted_at.is_none() {
            if paid_winners.len() == winners.len() {
                // Every winner was paid and released their key: close the whole outcome to the
                // market maker now, long before the split transaction becomes valid.
                if confirmation_depth(current_height, outcome_height) < UNIFIED_CLOSE_CONFIRMATIONS
                {
                    info!(
                        "Competition {} closes its outcome once the outcome transaction has {} \
                         confirmations",
                        competition.id, UNIFIED_CLOSE_CONFIRMATIONS
                    );
                    return Ok(competition);
                }
                let fee_rates = self.bitcoin.get_estimated_fee_rates().await?;
                let fee_rate = fee_rate_for_target(&fee_rates, 1)?;
                let (close_tx_input, close_tx_prevout) =
                    signed_contract.outcome_close_tx_input_and_prevout(&outcome)?;
                // The whole pot: too small to sweep only if the contract itself is dust-sized.
                let (mut close_tx, input_index) = simple_sweep_tx(
                    signed_contract.params().market_maker.pubkey,
                    close_tx_input.clone(),
                    signed_contract.close_tx_input_weight(),
                    close_tx_prevout.value,
                    fee_rate,
                )
                .map_err(|uneconomic| anyhow!("Cannot build the unified close: {uneconomic}"))?;
                let winner_seckeys: BTreeMap<Point, Scalar> = paid_winners
                    .iter()
                    .filter_map(|(_, entry)| {
                        let seckey = Scalar::from_hex(entry.ephemeral_privatekey.as_ref()?).ok()?;
                        let pubkey = Point::from_hex(&entry.ephemeral_pubkey).ok()?;
                        Some((pubkey, seckey))
                    })
                    .collect();
                signed_contract.sign_outcome_close_tx_input(
                    &outcome,
                    &mut close_tx,
                    input_index,
                    &Prevouts::All(&[close_tx_prevout]),
                    self.private_key,
                    &winner_seckeys,
                )?;
                self.broadcast_or_known(&close_tx).await?;
                info!(
                    "Competition {} unified close tx broadcast: txid={}",
                    competition.id,
                    close_tx.compute_txid()
                );
                let now = OffsetDateTime::now_utc();
                competition.delta_broadcasted_at = Some(now);
                for (_, entry) in &paid_winners {
                    self.competition_store
                        .mark_entry_sellback_broadcast(entry.id, now)
                        .await?;
                }
                competition.errors = vec![];
                return Ok(competition);
            }
            // Some winner is unpaid. The split is valid after `delta` blocks; waiting until
            // twice that gives Lightning more time to pay them first, and payouts go on after
            // the split too.
            if blocks_since_outcome < (2 * required_delta) {
                info!(
                    "Competition {} not all winners paid; it splits in {} blocks, and Lightning \
                     payouts continue meanwhile",
                    competition.id,
                    (2 * required_delta) - blocks_since_outcome
                );
                return Ok(competition);
            }
        }

        if competition.delta_broadcasted_at.is_none() {
            if !split_on_chain {
                self.broadcast_split(
                    competition.id,
                    signed_contract,
                    outcome,
                    &winner_entries,
                    &paid_winners,
                )
                .await?;
            } else {
                info!(
                    "Competition {}'s split transaction is already on chain; its winners' \
                     outputs settle one by one",
                    competition.id
                );
            }
            competition.delta_broadcasted_at = Some(OffsetDateTime::now_utc());
        }

        // Close the outputs of winners already paid at once: from the split's confirmation they
        // have `delta` blocks before they could claim them on chain as well.
        if !paid_winners.is_empty() {
            let fee_rates = self.bitcoin.get_estimated_fee_rates().await?;
            let fee_rate = fee_rate_for_target(&fee_rates, 1)?;
            self.close_paid_split_outputs(
                competition.id,
                signed_contract,
                outcome,
                &paid_winners,
                fee_rate,
            )
            .await?;
        }
        competition.errors = vec![];

        Ok(competition)
    }

    /// Broadcast the outcome's split transaction, signed with a winner's ticket preimage: a paid
    /// winner's when there is one, else any winner's. The transaction is the same whichever
    /// preimage signs it, so broadcasting it again is safe.
    async fn broadcast_split(
        &self,
        competition_id: Uuid,
        contract: &SignedContract,
        outcome: Outcome,
        winner_entries: &[(PlayerIndex, &UserEntry)],
        paid_winners: &[(PlayerIndex, &UserEntry)],
    ) -> Result<(), anyhow::Error> {
        let &(player_index, entry) = paid_winners
            .first()
            .or_else(|| winner_entries.first())
            .ok_or_else(|| {
                anyhow!("Competition {competition_id} has no winner entries to build split TX")
            })?;
        let ticket = self
            .competition_store
            .get_ticket(entry.ticket_id)
            .await
            .map_err(|e| anyhow!("Failed to get ticket for split TX: {}", e))?;
        let ticket_preimage = self
            .competition_store
            .ticket_preimage(&ticket)
            .map_err(|e| anyhow!("Failed to read ticket preimage: {}", e))?;
        let win_cond = WinCondition {
            outcome,
            player_index,
        };
        let split_tx = contract
            .signed_split_tx(&win_cond, ticket_preimage)
            .map_err(|e| anyhow!("Failed to build signed split TX: {}", e))?;
        self.broadcast_or_known(&split_tx).await?;
        info!(
            "Competition {} split tx broadcast with the ticket of entry {} (player {}): txid={}",
            competition_id,
            entry.id,
            player_index,
            split_tx.compute_txid()
        );
        Ok(())
    }

    /// Close each paid winner's split output to the market maker, with the entry key their
    /// payout released. Returns whether any close waits for lower fees.
    async fn close_paid_split_outputs(
        &self,
        competition_id: Uuid,
        contract: &SignedContract,
        outcome: Outcome,
        paid_winners: &[(PlayerIndex, &UserEntry)],
        fee_rate: FeeRate,
    ) -> Result<bool, anyhow::Error> {
        let mut waiting_for_fees = false;
        for &(player_index, entry) in paid_winners {
            if winner_output_settled(entry) {
                continue;
            }
            let win_condition = WinCondition {
                outcome,
                player_index,
            };
            let (close_tx_input, close_tx_prevout) =
                contract.split_close_tx_input_and_prevout(&win_condition)?;
            let (mut close_tx, input_index) = match simple_sweep_tx(
                contract.params().market_maker.pubkey,
                close_tx_input.clone(),
                contract.close_tx_input_weight(),
                close_tx_prevout.value,
                fee_rate,
            ) {
                Ok(sweep) => sweep,
                Err(uneconomic) if uneconomic.permanent => {
                    self.leave_uneconomic_output(
                        competition_id,
                        entry,
                        player_index,
                        "split-close",
                        uneconomic,
                    )
                    .await?;
                    continue;
                }
                // Settlement tries again at a later step.
                Err(uneconomic) => {
                    info!(
                        "Competition {competition_id} leaves the split-close of entry {} (player \
                         {player_index}) for later: {uneconomic}",
                        entry.id
                    );
                    waiting_for_fees = true;
                    continue;
                }
            };
            let winner_seckey = Scalar::from_hex(
                entry
                    .ephemeral_privatekey
                    .as_deref()
                    .ok_or_else(|| anyhow!("Entry {} has no released entry key", entry.id))?,
            )
            .map_err(|e| anyhow!("Invalid winner secret key: {}", e))?;
            contract.sign_split_close_tx_input(
                &win_condition,
                &mut close_tx,
                input_index,
                &Prevouts::All(&[close_tx_prevout]),
                self.private_key,
                winner_seckey,
            )?;
            if let Err(error) = self.broadcast_or_known(&close_tx).await {
                if self
                    .resolve_spent_split_output(
                        competition_id,
                        contract,
                        entry,
                        player_index,
                        &close_tx_input,
                        close_tx_prevout,
                        true,
                    )
                    .await?
                {
                    continue;
                }
                return Err(error);
            }
            info!(
                "Competition {} split-close tx broadcast for player {}: txid={}",
                competition_id,
                player_index,
                close_tx.compute_txid()
            );
            self.competition_store
                .mark_entry_sellback_broadcast(entry.id, OffsetDateTime::now_utc())
                .await?;
        }
        Ok(waiting_for_fees)
    }

    /// After a sweep of a winner's split output failed, look whether the output is spent
    /// already. If it is, record it and return true, so settlement moves on instead of retrying
    /// a sweep that can never confirm. A spend that pays the market maker is the coordinator's
    /// own sweep whose record was lost; any other is the winner's own claim.
    #[expect(
        clippy::too_many_arguments,
        reason = "the output, its contract and entry, and whether the winner was paid"
    )]
    async fn resolve_spent_split_output(
        &self,
        competition_id: Uuid,
        contract: &SignedContract,
        entry: &UserEntry,
        player_index: PlayerIndex,
        input: &TxIn,
        prevout: &TxOut,
        paid: bool,
    ) -> Result<bool, anyhow::Error> {
        let status = self
            .bitcoin
            .payout_output_status(input.previous_output, prevout.clone())
            .await?;
        // An output not in a block yet, or still unspent, is not settled: the sweep failed for
        // another reason and is tried again.
        if status.unspent || status.confirmation_height.is_none() {
            return Ok(false);
        }
        let spender = self
            .bitcoin
            .spending_transaction(input.previous_output, prevout.clone())
            .await
            .ok()
            .flatten();
        let ours = p2tr_script_pubkey(contract.params().market_maker.pubkey);
        let now = OffsetDateTime::now_utc();
        match spender {
            Some(spender)
                if is_coordinator_split_sweep(
                    &spender,
                    &input.previous_output,
                    prevout.value,
                    &ours,
                ) =>
            {
                info!(
                    "Competition {competition_id}: the split output of entry {} (player \
                     {player_index}) was already swept to the market maker in {}",
                    entry.id,
                    spender.compute_txid()
                );
                if paid {
                    self.competition_store
                        .mark_entry_sellback_broadcast(entry.id, now)
                        .await?;
                } else {
                    self.competition_store
                        .mark_entry_reclaim_broadcast(entry.id, now)
                        .await?;
                }
            }
            spender => {
                let txid = spender.as_ref().map(Transaction::compute_txid);
                self.competition_store
                    .mark_entry_split_output_spent(entry.id, now)
                    .await?;
                match (paid, txid) {
                    (true, _) => error!(
                        "Competition {competition_id}: the split output of entry {} (player \
                         {player_index}), whose winner was paid over Lightning, was spent by \
                         {txid:?}, not by the coordinator; check it against the payout",
                        entry.id
                    ),
                    (false, Some(txid)) => {
                        self.competition_store
                            .mark_owed_winner_claimed(entry.id, txid.to_string())
                            .await?;
                        warn!(
                            "Competition {competition_id}: the winner of entry {} (player \
                             {player_index}) claimed their split output on chain in {txid}; they \
                             are no longer owed",
                            entry.id
                        );
                    }
                    (false, None) => warn!(
                        "Competition {competition_id}: the split output of entry {} (player \
                         {player_index}) was spent by a transaction that could not be read; an \
                         operator checks whether the winner is still owed",
                        entry.id
                    ),
                }
            }
        }
        Ok(true)
    }

    /// Leave a winner's split output on chain because sweeping it would leave less than the dust
    /// limit at any fee rate, and record that on the entry so settlement counts the output as
    /// handled instead of retrying a sweep the network rejects. Nothing is spent: the output stays
    /// spendable through the winner's win path and the coordinator's reclaim path, which does not
    /// expire.
    async fn leave_uneconomic_output(
        &self,
        competition_id: Uuid,
        entry: &UserEntry,
        player_index: PlayerIndex,
        sweep: &str,
        uneconomic: UneconomicSweep,
    ) -> Result<(), anyhow::Error> {
        if self
            .competition_store
            .mark_entry_sweep_uneconomic(entry.id, OffsetDateTime::now_utc())
            .await?
        {
            warn!(
                "Competition {} left the split output of entry {} (player {}) on chain without \
                 a {}: {}",
                competition_id, entry.id, player_index, sweep, uneconomic
            );
        }
        Ok(())
    }

    /// Settle every winner's split output once the split transaction is out.
    ///
    /// - A winner paid over Lightning has their output closed to the market maker with the key
    ///   the payout released.
    /// - An unpaid winner may still be paid over Lightning until 13 blocks before they could claim
    ///   their output on chain (`delta` blocks after the split confirms). Their output waits.
    /// - After that they are **owed** (`owed_winners.rs`). Their output is swept to the market
    ///   maker only once an operator approves, and the reclaim delay has passed. Until then it
    ///   stays where it is, still claimable by the winner. The competition completes when every
    ///   output is settled.
    pub async fn publish_delta2_transactions<'a>(
        &self,
        competition: &'a mut Competition,
    ) -> Result<&'a mut Competition, anyhow::Error> {
        let Some(signed_contract) = competition.signed_contract.as_ref() else {
            return Err(anyhow!(
                "No signed contract found for competition {}",
                competition.id
            ));
        };

        let Some(outcome_transaction) = competition.outcome_transaction.as_ref() else {
            return Err(anyhow!(
                "No outcome transaction found for competition {}",
                competition.id
            ));
        };

        if competition.outcome_broadcasted_at.is_none() {
            return Err(anyhow!(
                "No outcome broadcast timestamp found for competition {}",
                competition.id
            ));
        };

        let current_height = self.bitcoin.get_current_height().await?;
        if self
            .bitcoin
            .get_tx_confirmation_height(&outcome_transaction.compute_txid())
            .await?
            .is_none()
        {
            info!(
                "Outcome transaction not confirmed yet for competition {}",
                competition.id
            );
            return Ok(competition);
        }

        let outcome = competition.get_current_outcome()?;
        let params = signed_contract.params();
        let winners = params
            .outcome_payouts
            .get(&outcome)
            .ok_or_else(|| anyhow!("No payout mapping found for outcome"))?;
        let entries = self
            .competition_store
            .get_competition_entries(competition.id, vec![EntryStatus::Paid])
            .await?;
        let paid_out = self
            .competition_store
            .paid_out_entries(competition.id)
            .await?;
        let pending: Vec<(PlayerIndex, &UserEntry)> = winner_entries(params, winners, &entries)
            .into_iter()
            .filter(|(_, entry)| !winner_output_settled(entry))
            .collect();
        if !pending.is_empty() {
            // Every winner's output is in the one split transaction.
            let split_txid = signed_contract
                .unsigned_split_tx(&outcome)
                .ok_or_else(|| anyhow!("No split transaction for the outcome"))?
                .compute_txid();
            let Some(split_height) = self.bitcoin.get_tx_confirmation_height(&split_txid).await?
            else {
                // No winner can claim before the split confirms. One dropped from the mempool
                // would never confirm, and sending it again is safe.
                if let Err(error) = self
                    .broadcast_split(competition.id, signed_contract, outcome, &pending, &[])
                    .await
                {
                    warn!(
                        "Competition {} cannot broadcast its split again: {error:#}",
                        competition.id
                    );
                }
                info!(
                    "Competition {} split tx {split_txid} is not confirmed yet; its winners' \
                     outputs wait",
                    competition.id
                );
                return Ok(competition);
            };
            if self
                .settle_split_outputs(
                    competition.id,
                    signed_contract,
                    outcome,
                    &pending,
                    &paid_out,
                    split_height,
                    current_height,
                )
                .await?
            {
                return Ok(competition);
            }
        }
        competition.completed_at = Some(OffsetDateTime::now_utc());
        competition.errors = vec![];

        Ok(competition)
    }

    /// Settle the winners' split outputs once the split confirmed at `split_height`: see
    /// [`Self::publish_delta2_transactions`]. Returns whether any output is left for later.
    #[expect(
        clippy::too_many_arguments,
        reason = "the outputs, their contract and the chain heights that decide them"
    )]
    async fn settle_split_outputs(
        &self,
        competition_id: Uuid,
        contract: &SignedContract,
        outcome: Outcome,
        pending: &[(PlayerIndex, &UserEntry)],
        paid_out: &HashSet<Uuid>,
        split_height: u32,
        current_height: u32,
    ) -> Result<bool, anyhow::Error> {
        let (paid, unpaid): (Vec<_>, Vec<_>) = pending
            .iter()
            .copied()
            .partition(|(_, entry)| paid_and_released(entry, paid_out));
        let mut waiting = false;
        if !paid.is_empty() {
            let fee_rates = self.bitcoin.get_estimated_fee_rates().await?;
            let fee_rate = fee_rate_for_target(&fee_rates, 1)?;
            waiting |= self
                .close_paid_split_outputs(competition_id, contract, outcome, &paid, fee_rate)
                .await?;
        }
        if unpaid.is_empty() {
            return Ok(waiting);
        }

        let params = contract.params();
        // Lightning may pay a winner until 13 blocks before they could claim on chain.
        let lightning_open = crate::infra::lightning::payout_htlc_expiry_height(
            split_height,
            params.relative_locktime_block_delta,
        )
        .is_ok_and(|deadline| current_height < deadline);
        if lightning_open {
            self.reopen_payout_window(competition_id).await?;
            info!(
                "Competition {competition_id}: {} unpaid winners may still be paid over Lightning",
                unpaid.len()
            );
            return Ok(true);
        }
        if self
            .competition_store
            .payout_window_is_open(competition_id)
            .await?
        {
            self.competition_store
                .close_payout_window(competition_id)
                .await?;
        }

        let sweepable_at = split_height.saturating_add(u32::from(params.reclaim_block_delay()));
        let mut economy: Option<FeeRate> = None;
        for (player_index, entry) in unpaid {
            if entry.paid_out_at.is_some() {
                // A Lightning payout is under way, or paid and waiting for its key release.
                waiting = true;
                continue;
            }
            let entry_pubkey = Point::from_hex(&entry.ephemeral_pubkey)
                .map_err(|e| anyhow!("Invalid entry key of entry {}: {e}", entry.id))?;
            let owed = winner_payout_sats(params, &outcome, &entry_pubkey)
                .map_err(|e| anyhow!("Entry {}: {e}", entry.id))?;
            if self
                .competition_store
                .record_owed_winner(entry.id, competition_id, owed, sweepable_at)
                .await?
            {
                warn!(
                    "Competition {competition_id}: the winner of entry {} (player {player_index}) \
                     is owed {owed} sats; their Lightning payout window closed unpaid. Their \
                     split output is swept to the coordinator only once an operator approves \
                     (coordinator admin owed-winners)",
                    entry.id
                );
            }
            match reclaim_readiness(
                Some(split_height),
                current_height,
                u32::from(params.reclaim_block_delay()),
            ) {
                ReclaimReadiness::Ready => {}
                ReclaimReadiness::SplitUnconfirmed | ReclaimReadiness::Wait { .. } => {
                    waiting = true;
                    continue;
                }
            }
            let win_condition = WinCondition {
                outcome,
                player_index,
            };
            let (reclaim_tx_input, reclaim_tx_prevout) =
                contract.split_reclaim_tx_input_and_prevout(&win_condition)?;
            // A split-reclaim has no deadline once its delay has passed: pay for confirmation
            // within about a day, not the next block.
            let fee_rate = match economy {
                Some(rate) => rate,
                None => {
                    let rate = economy_fee_rate(&self.bitcoin.get_estimated_fee_rates().await?)?;
                    economy = Some(rate);
                    rate
                }
            };
            let (mut reclaim_tx, input_index) = match simple_sweep_tx(
                params.market_maker.pubkey,
                reclaim_tx_input.clone(),
                contract.split_reclaim_tx_input_weight(),
                reclaim_tx_prevout.value,
                fee_rate,
            ) {
                Ok(sweep) => sweep,
                Err(uneconomic) if uneconomic.permanent => {
                    self.leave_uneconomic_output(
                        competition_id,
                        entry,
                        player_index,
                        "split-reclaim",
                        uneconomic,
                    )
                    .await?;
                    continue;
                }
                Err(uneconomic) => {
                    info!(
                        "Competition {competition_id} leaves the split-reclaim of entry {} \
                         (player {player_index}) for later: {uneconomic}",
                        entry.id
                    );
                    waiting = true;
                    continue;
                }
            };
            let approved = self
                .competition_store
                .owed_winner(entry.id)
                .await?
                .is_some_and(|owed| owed.sweep_approved_at.is_some());
            if !approved {
                if self
                    .reported
                    .is_new("held sweep", entry.id, "awaiting approval")
                {
                    warn!(
                        "Competition {competition_id}: the split output of owed winner entry {} \
                         (player {player_index}) can be swept, and waits for an operator's \
                         approval",
                        entry.id
                    );
                }
                waiting = true;
                continue;
            }
            contract.sign_split_reclaim_tx_input(
                &win_condition,
                &mut reclaim_tx,
                input_index,
                &Prevouts::All(&[reclaim_tx_prevout]),
                self.private_key,
            )?;
            if let Err(error) = self.broadcast_or_known(&reclaim_tx).await {
                if self
                    .resolve_spent_split_output(
                        competition_id,
                        contract,
                        entry,
                        player_index,
                        &reclaim_tx_input,
                        reclaim_tx_prevout,
                        false,
                    )
                    .await?
                {
                    continue;
                }
                return Err(error);
            }
            self.competition_store
                .mark_entry_reclaim_broadcast(entry.id, OffsetDateTime::now_utc())
                .await?;
            warn!(
                "Competition {} swept the split output of owed winner entry {} (player {}, {} \
                 sats before fees) to the coordinator, as an operator approved: txid={}; the \
                 winner is still owed until an operator records paying them",
                competition_id,
                entry.id,
                player_index,
                reclaim_tx_prevout.value.to_sat(),
                reclaim_tx.compute_txid()
            );
        }
        Ok(waiting)
    }

    /// Open the competition's Lightning payout window again if it was closed. Each payout is
    /// still checked against the winners' earliest on-chain claim before it is sent.
    async fn reopen_payout_window(&self, competition_id: Uuid) -> Result<(), anyhow::Error> {
        if self
            .competition_store
            .reopen_payout_window(competition_id)
            .await?
        {
            info!(
                "Competition {competition_id}: Lightning payouts are open again, since no winner \
                 can claim on chain yet"
            );
        }
        Ok(())
    }

    //Nonces from every entry into competition
    pub async fn get_received_nonces(
        &self,
        competition_id: Uuid,
    ) -> Result<BTreeMap<Point, SigMap<PubNonce>>, anyhow::Error> {
        // Get all entries for this competition
        let entries = self
            .competition_store
            .get_competition_entries(competition_id, vec![EntryStatus::Paid])
            .await?;

        let mut nonces_map: BTreeMap<Point, SigMap<PubNonce>> = BTreeMap::new();
        let entry_count = entries.len();

        for entry in entries {
            // Skip entries that haven't submitted nonces
            let Some(public_nonces) = entry.public_nonces else {
                continue;
            };

            // Convert ephemeral pubkey string to Point
            let pubkey = Point::from_hex(&entry.ephemeral_pubkey)
                .map_err(|e| anyhow!("Invalid ephemeral pubkey for entry {}: {}", entry.id, e))?;

            nonces_map.insert(pubkey, public_nonces);
        }

        // Verify we have nonces from all entries
        if nonces_map.len() != entry_count {
            return Err(anyhow!(
                "Missing nonces from some entries. Expected {}, got {}",
                entry_count,
                nonces_map.len()
            ));
        }

        Ok(nonces_map)
    }

    //Signed transaction from every entry into competition
    pub async fn get_final_sigs_by_sender(
        &self,
        competition_id: Uuid,
    ) -> Result<BTreeMap<Point, FinalSignatures>, anyhow::Error> {
        // Get all entries for this competition
        let entries = self
            .competition_store
            .get_competition_entries(competition_id, vec![EntryStatus::Paid])
            .await?;

        let entry_count = entries.len();
        let mut sigs_map: BTreeMap<Point, FinalSignatures> = BTreeMap::new();

        for entry in entries {
            // Skip entries that haven't submitted partial signatures
            let Some(partial_signatures) = entry.partial_signatures else {
                continue;
            };

            // Skip entries that haven't submitted signed funding psbt
            let Some(funding_psbt_base64) = entry.funding_psbt_base64 else {
                continue;
            };

            // Verify entry has been signed (has a signed_at timestamp)
            if entry.signed_at.is_none() {
                continue;
            }

            // Convert ephemeral pubkey string to Point
            let pubkey = Point::from_hex(&entry.ephemeral_pubkey)
                .map_err(|e| anyhow!("Invalid ephemeral pubkey for entry {}: {}", entry.id, e))?;

            sigs_map.insert(
                pubkey,
                FinalSignatures {
                    partial_signatures,
                    funding_psbt_base64,
                },
            );
        }

        // Verify we have signatures from all entries
        if sigs_map.len() != entry_count {
            return Err(anyhow!(
                "Missing final signatures from some entries. Expected {}, got {}",
                entry_count,
                sigs_map.len()
            ));
        }

        Ok(sigs_map)
    }

    pub async fn validate_coordinator_metadata(&self) -> Result<(), anyhow::Error> {
        let stored_public_key = match self.competition_store.get_stored_public_key().await {
            Ok(key) => key,
            Err(sqlx::Error::RowNotFound) => {
                self.add_metadata().await?;
                return Ok(());
            }
            Err(e) => return Err(anyhow!("error getting stored public key: {}", e)),
        };
        let dlc_pubkey = self.public_key;
        let (xonly, _) = dlc_pubkey.into();
        let bitcoin_key = convert_xonly_key(xonly);

        if stored_public_key != bitcoin_key {
            return Err(anyhow!(
                "stored_pubkey: {:?} pem_pubkey: {:?}",
                stored_public_key,
                self.public_key()
            ));
        }
        Ok(())
    }

    async fn add_metadata(&self) -> Result<(), anyhow::Error> {
        let dlc_pubkey = self.public_key;
        let (xonly, _) = dlc_pubkey.into();
        let bitcoin_key = convert_xonly_key(xonly);

        self.competition_store
            .add_coordinator_metadata(self.name.clone(), bitcoin_key)
            .await
            .map_err(|e| anyhow!("failed to add coordinator metadata: {}", e))
    }

    /// Returns all paid entries in `competition_id` (used for Streak standings display).
    pub async fn get_competition_paid_entries(
        &self,
        competition_id: Uuid,
    ) -> Result<Vec<UserEntry>, Error> {
        self.competition_store
            .get_competition_entries(competition_id, vec![EntryStatus::Paid])
            .await
            .map_err(Into::into)
    }

    /// Returns a player's paid entries in `competition_id` (used for Streak weekly pick views).
    pub async fn get_competition_entries_for_user(
        &self,
        competition_id: Uuid,
        user_pubkey: &str,
    ) -> Result<Vec<UserEntry>, Error> {
        let entries = self
            .competition_store
            .get_competition_entries(competition_id, vec![EntryStatus::Paid])
            .await?;
        Ok(entries
            .into_iter()
            .filter(|e| e.pubkey == user_pubkey)
            .collect())
    }

    /// Fetches the multi-round schedule, frozen lines, picks, readings, and standings for a
    /// Streak competition from the oracle.
    pub async fn get_streak_rounds(
        &self,
        competition_id: Uuid,
    ) -> Result<EventRoundsResponse, Error> {
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;
        if !competition.event_submission.scoring_rules().is_streak() {
            return Err(Error::BadRequest(
                "This competition does not use Streak scoring rules".into(),
            ));
        }
        self.oracle_client
            .get_event_rounds(&competition_id)
            .await
            .map_err(Into::into)
    }

    /// Submits or updates an authenticated player's weekly pick for a Streak competition round.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_streak_pick(
        &self,
        competition_id: Uuid,
        round_number: u32,
        user_pubkey: &str,
        entry_id: Uuid,
        target: String,
        metric: String,
        prediction: StreakPrediction,
    ) -> Result<StreakRoundPick, Error> {
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;
        if !competition.event_submission.scoring_rules().is_streak() {
            return Err(Error::BadRequest(
                "This competition does not use Streak scoring rules".into(),
            ));
        }
        let entries = self
            .competition_store
            .get_competition_entries(competition_id, vec![EntryStatus::Paid])
            .await?;
        let owned = entries
            .iter()
            .find(|e| {
                e.pubkey == user_pubkey && (e.id == entry_id || e.entry_submission.id == entry_id)
            })
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "Entry {} not found for your account in competition {}",
                    entry_id, competition_id
                ))
            })?;
        if competition.entries_submitted_at.is_none() {
            if round_number != 1 {
                return Err(Error::BadRequest(
                    "Only Round 1 is available before kickoff".into(),
                ));
            }
            competition.require_entry_admission(OffsetDateTime::now_utc())?;
            let deadline = competition.event_submission.start_observation_date;
            let mut submission = owned.entry_submission.clone();
            submission.opening_pick = Some(crate::infra::oracle::OpeningPick {
                target: target.clone(),
                metric: metric.clone(),
                prediction,
            });
            validate_entry(submission.clone(), competition).await?;
            let json =
                serde_json::to_string(&submission).map_err(|e| Error::BadRequest(e.to_string()))?;
            let submitted_at = self
                .competition_store
                .update_opening_pick(
                    owned.id,
                    competition_id,
                    user_pubkey.to_owned(),
                    deadline,
                    json,
                )
                .await?
                .ok_or_else(|| {
                    Error::BadRequest(
                        "The pool is forming. Open My entries to refresh your season.".into(),
                    )
                })?;
            return Ok(StreakRoundPick {
                round_number,
                entry_id: submission.id,
                target,
                metric,
                prediction,
                submitted_at,
                outcome: crate::infra::oracle::StreakPickOutcome::Pending,
                margin_tenths: 0,
            });
        }
        let pick = SubmitStreakPick {
            entry_id: owned.entry_submission.id,
            target,
            metric,
            prediction,
        };
        let saved = self
            .oracle_client
            .submit_streak_pick(&competition_id, round_number, pick)
            .await?;
        self.wake_competition(competition_id);
        Ok(saved)
    }

    pub async fn create_competition(
        &self,
        mut create_event: CreateEvent,
    ) -> Result<Competition, Error> {
        self.require_new_money_allowed()?;
        self.require_winning_places_allowed(create_event.number_of_places_win)?;
        // New competitions use Showdown scoring unless they ask for lines or fixed rules.
        create_event
            .scoring_rules
            .get_or_insert(crate::infra::oracle::ScoringRules::Showdown);
        // New competitions bind splits to their outcome and carry anchors unless they ask
        // otherwise. The options are fixed now, so the contract is built with them later.
        create_event
            .contract_options
            .get_or_insert(ContractOptions::NEW)
            .check_for_places(create_event.number_of_places_win)
            .map_err(|reason| Error::BadRequest(reason.to_string()))?;
        // The oracle attests full days and day or night halves; the window sets the metrics.
        create_event
            .fix_window_metrics()
            .map_err(|reason| Error::BadRequest(reason.into()))?;
        create_event
            .validate_oracle_settings()
            .map_err(|reason| Error::BadRequest(reason.into()))?;
        if self.automatic_payouts {
            // Reject a competition the confidential signing path cannot serve
            // before any capability request, oracle event, ticket, or funding.
            // The Oracle admits far more outcomes than Keymeld can sign for.
            let capacity = coordinator_escrow::capacity::validate_competition_capacity(
                create_event.total_allowed_entries,
                create_event.number_of_places_win,
            )
            .map_err(|reason| Error::BadRequest(reason.to_string()))?;
            debug!("confidential competition capacity: {capacity:?}");
            self.require_payout_capabilities(false).await?;
        }
        self.require_small_competitions_allowed(create_event.total_allowed_entries as u64)
            .await?;
        let mut competition = Competition::new(&create_event);
        if self.automatic_payouts {
            // Entrants must authorize the oracle locking points before payment.
            // Keep event_created_at unset until the normal lifecycle reaches
            // EscrowConfirmed, so this early announcement cannot skip entries.
            let event = self
                .oracle_client
                .create_event(competition.event_submission.clone())
                .await?;
            competition.event_announcement = Some(event.event_announcement);
        }

        debug!("created competition");
        let tickets = competition
            .generate_competition_tickets(create_event.total_allowed_entries)
            .await?;
        debug!("tickets: {:?}", tickets);

        // First insert the competition into the database
        let competition = self
            .competition_store
            .add_competition_with_tickets_mode(competition, tickets.clone(), self.automatic_payouts)
            .map_err(|e| {
                error!(
                    "competition added to oracle, but failed to be saved with tickets: competition_id {} {:?}",
                    create_event.id, e
                );
                Error::from(e)
            })
            .await?;
        if self.ark.is_some() {
            // Entries into this competition are held in Arkade escrows.
            self.competition_store
                .mark_ark_funded(competition.id)
                .await?;
        }

        // If keymeld is enabled, create the keygen session now with all ticket_ids
        // This allows users to derive their auth_pubkey before submitting their entry
        // NOTE: This must happen AFTER add_competition_with_tickets since store_keymeld_session
        // does an UPDATE on the competitions table
        if self.is_keymeld_enabled() {
            let player_user_ids: Vec<UserId> = tickets
                .iter()
                .map(|ticket| UserId::from(ticket.id))
                .collect();

            // Pre-compute subset definitions for all possible outcomes
            // This is required because keymeld needs to know all subsets at keygen time
            let subset_info = compute_dlc_subset_definitions(
                self.keymeld.coordinator_user_id(),
                &player_user_ids,
                competition.event_submission.number_of_places_win,
            );

            info!(
                "Creating keymeld keygen session for competition {} with {} potential participants and {} subset definitions",
                competition.id,
                player_user_ids.len(),
                subset_info.definitions.len()
            );

            let keygen_session = self
                .keymeld
                .init_keygen_session(competition.id, player_user_ids, subset_info)
                .await
                .map_err(|error| {
                    Error::Bitcoin(anyhow!("Keymeld session creation failed: {error}"))
                })?;
            self.store_keymeld_session(competition.id, keygen_session)
                .await?;
        }

        self.wake_competition(competition.id);
        Ok(competition)
    }

    /// How far the Arkade escrow refunds of `competition_id`, or of every competition, have got.
    pub async fn refund_progress(
        &self,
        competition_id: Option<Uuid>,
    ) -> Result<std::collections::HashMap<Uuid, super::RefundProgress>, Error> {
        Ok(self
            .competition_store
            .ark_refund_progress(competition_id.as_ref().map(std::slice::from_ref))
            .await?)
    }

    pub async fn get_competitions(&self) -> Result<Vec<Competition>, Error> {
        let mut competitions = self
            .competition_store
            .get_competitions(false)
            .map_err(|e| {
                error!("failed to get competitions: {:?}", e);
                Error::from(e)
            })
            .await?;
        self.attach_queue_details(&mut competitions).await?;
        self.attach_kickoff_checks(&mut competitions).await?;
        Ok(competitions)
    }

    /// The competitions in `ids`, newest first, with their queues and kickoff checks; a `lean`
    /// page as [`CompetitionStore::get_competitions_selected`] reads it.
    pub async fn get_competitions_page(
        &self,
        ids: &[Uuid],
        lean: bool,
    ) -> Result<Vec<Competition>, Error> {
        let mut competitions = self
            .competition_store
            .get_competitions_selected(false, Some(ids), lean)
            .await?;
        self.attach_queue_details(&mut competitions).await?;
        self.attach_kickoff_checks(&mut competitions).await?;
        competitions.sort_by_key(|competition| std::cmp::Reverse(competition.id));
        Ok(competitions)
    }

    /// Every competition as the public lists show it, with its queue: without its contract,
    /// signatures or transactions (see [`CompetitionStore::list_competitions`]).
    pub async fn name_competition(&self, competition_id: Uuid, name: String) -> Result<(), Error> {
        self.competition_store
            .set_competition_name(competition_id, name)
            .await
            .map_err(Error::from)
    }

    pub async fn list_competitions(&self) -> Result<Vec<Competition>, Error> {
        let mut competitions = self
            .competition_store
            .list_competitions()
            .map_err(|e| {
                error!("failed to list competitions: {:?}", e);
                Error::from(e)
            })
            .await?;
        self.attach_queue_details(&mut competitions).await?;
        Ok(competitions)
    }

    /// Operator list with retained errors and queue details, omitting contract blobs.
    pub async fn list_operator_competitions(&self) -> Result<Vec<Competition>, Error> {
        let mut competitions = self.competition_store.list_operator_competitions().await?;
        self.attach_queue_details(&mut competitions).await?;
        Ok(competitions)
    }

    pub async fn request_ticket(
        &self,
        pubkey: String,
        competition_id: Uuid,
        btc_pubkey: BitcoinPublicKey,
    ) -> Result<TicketResponse, Error> {
        self.request_ticket_with_payout(pubkey, competition_id, btc_pubkey, None)
            .await
    }

    /// A ticket for `pubkey`'s entry on the competition, and the invoice that pays for it.
    ///
    /// The payout choice's entry id is the request's idempotency key for a player on a
    /// competition: a request for the entry its unpaid ticket is reserved for, with the same entry
    /// key and payout choices, gets that ticket, invoice and payout policy back, however often it
    /// is sent, and a retry sent while the first request is still being answered waits for it
    /// rather than issuing a second invoice. A request for another entry while one is reserved is
    /// refused with [`Error::Conflict`] and releases the reservation, so the next request gets a
    /// ticket. Once the ticket is entered, or its reservation lapses unpaid, a request is answered
    /// as a new one.
    pub async fn request_ticket_with_payout(
        &self,
        pubkey: String,
        competition_id: Uuid,
        btc_pubkey: BitcoinPublicKey,
        payout: Option<coordinator_core::PayoutRegistrationRequest>,
    ) -> Result<TicketResponse, Error> {
        self.require_new_money_allowed()?;
        let _one_at_a_time = self.lock_ticket_request(competition_id, &pubkey).await;
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;
        if competition.kind == super::CompetitionKind::Queued {
            // No seats: the ticket is made for this entry.
            return self
                .request_queued_ticket(pubkey, competition, btc_pubkey, payout)
                .await;
        }
        competition.require_ticket_admission(OffsetDateTime::now_utc())?;
        if competition.total_entries as usize >= competition.event_submission.total_allowed_entries
        {
            return Err(Error::CompetitionFull);
        }
        let automatic = self
            .competition_store
            .has_automatic_payouts(competition_id)
            .await?;
        if automatic {
            let choice = payout.as_ref().ok_or_else(|| Error::BadRequest("This competition requires payout authorization before ticket payment; update your client".into()))?;
            Self::validate_ticket_payout_choice(&btc_pubkey, choice)?;
            // The entry this ticket pays for is finished within the window its id allows, as a
            // queued one is: a ticket is issued only while the id leaves time for that.
            super::queued::check_ticket_entry_id(choice.entry_id, OffsetDateTime::now_utc())
                .map_err(Error::BadRequest)?;
            self.require_payout_capabilities(choice.lightning_address.is_some())
                .await?;
        }
        debug!("got competition: {:?}", competition);

        // Get ticket
        let reservation = self
            .competition_store
            .get_and_reserve_ticket_before(
                competition_id,
                &pubkey,
                competition.ticket_deadline(),
                competition.event_submission.max_entries_per_player,
            )
            .await
            .map_err(|e| match e {
                DatabaseWriteError::Database(sqlx::Error::RowNotFound) => Error::NoAvailableTickets,
                e => Error::from(e),
            })?;
        let ReservedTicket {
            ticket,
            superseded_payment_hash,
        } = match reservation {
            TicketReservation::Reserved(reserved) => *reserved,
            TicketReservation::Closed => {
                return Err(Error::BadRequest(super::admission::TICKETS_CLOSED.into()))
            }
            TicketReservation::EntryLimit => {
                return Err(entry_limit_error(
                    competition.event_submission.max_entries_per_player,
                ))
            }
            // A stale page or another client: the entry form shows this and no Pay.
            TicketReservation::Lapsed => return Err(Error::BadRequest(super::LAPSED_ENTRY.into())),
        };
        if let Some(old_hash) = superseded_payment_hash {
            self.cancel_superseded_invoice(ticket.id, old_hash).await;
        }
        let result = async {
            competition.require_ticket_admission(OffsetDateTime::now_utc())?;
            if automatic {
                self.prepare_ticket_payout_policy(
                    &competition,
                    &ticket,
                    &btc_pubkey,
                    payout.as_ref().expect("validated payout choice"),
                )
                .await?;
            }
            self.create_ticket_response(ticket.clone(), btc_pubkey, competition)
                .await
        }
        .await;
        if result.is_err() {
            self.release_failed_reservation(&ticket).await;
        }
        result
    }

    /// Serializes a player's ticket requests for a competition. The reservation is atomic, but
    /// the invoice is added to it later: two requests answered side by side would both find the
    /// ticket without one and each add their own. The second one waits, then finds the first's.
    async fn lock_ticket_request(
        &self,
        competition_id: Uuid,
        pubkey: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        self.ticket_request_lock(competition_id, pubkey)
            .lock_owned()
            .await
    }

    fn ticket_request_lock(
        &self,
        competition_id: Uuid,
        pubkey: &str,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .ticket_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        let key = (competition_id, pubkey.to_owned());
        match locks.get(&key).and_then(std::sync::Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        }
    }

    /// Release the reservation a failed ticket request was handed, so the player's next
    /// request starts afresh. An invoice an earlier request issued for it is cancelled: the
    /// ticket's hash rotates, so a payment to it could no longer buy the ticket.
    pub(super) async fn release_failed_reservation(&self, ticket: &Ticket) {
        match self
            .competition_store
            .clear_ticket_reservation(ticket)
            .await
        {
            Ok(true) if ticket.payment_request.is_some() => {
                self.cancel_superseded_invoice(ticket.id, ticket.hash.clone())
                    .await
            }
            Ok(_) => {}
            Err(e) => error!(
                "Failed to clear ticket reservation for ticket {}: {}",
                ticket.id, e
            ),
        }
    }

    /// A stale reservation was taken over and the ticket already carries a
    /// fresh hash, so nothing the previous holder still has can pay for it.
    /// Their invoice is cancelled to refund any late payment promptly; if LND
    /// cannot be reached, LND itself cancels a held HTLC before it times out.
    async fn cancel_superseded_invoice(&self, ticket_id: Uuid, old_hash: String) {
        if let Err(e) = self.ln.cancel_hold_invoice(old_hash).await {
            warn!(
                "Failed to cancel the superseded invoice of ticket {}: {}",
                ticket_id, e
            );
        }
    }

    async fn create_ticket_response(
        &self,
        ticket: Ticket,
        btc_pubkey: BitcoinPublicKey,
        competition: Competition,
    ) -> Result<TicketResponse, Error> {
        competition.require_ticket_admission(OffsetDateTime::now_utc())?;
        let mut keymeld_registration =
            if self.is_keymeld_enabled() && competition.kind == super::CompetitionKind::Queued {
                // A queued ticket's key is deposited under the competition's terms: no session yet.
                Some(
                    self.queued_registration_assignment(&competition, ticket.id)
                        .await?,
                )
            } else if self.is_keymeld_enabled() {
                let stored = self
                    .competition_store
                    .get_keymeld_session(competition.id)
                    .await
                    .map_err(Error::from)?
                    .ok_or_else(|| {
                        Error::BadRequest("Competition has no authorized Keymeld session".into())
                    })?;
                let session = self.restore_keymeld_session(&stored)?;
                Some(
                    self.keymeld
                        .get_registration_assignment(&session, UserId::from(ticket.id))
                        .await
                        .map_err(|error| Error::Bitcoin(anyhow!(error)))?,
                )
            } else {
                None
            };
        if let Some(assignment) = keymeld_registration.as_mut() {
            assignment.payout_policy = self
                .competition_store
                .ticket_payout_policy(ticket.id, &ticket.hash)
                .await?;
        }
        let preimage = self
            .competition_store
            .ticket_preimage(&ticket)
            .map_err(anyhow::Error::from)?;

        // Calculate payment hash from preimage
        let payment_hash = sha256::Hash::hash(&preimage).to_byte_array();

        // The escrow transaction is built and broadcast only once the HODL
        // invoice is accepted (see the invoice watcher): handing it out earlier
        // let anyone lock the coordinator's funds without paying. Only the key
        // the escrow will be locked to is recorded now.
        competition.require_ticket_admission(OffsetDateTime::now_utc())?;
        if self.escrow_enabled {
            let stored = self
                .competition_store
                .update_ticket_pubkey(&ticket, btc_pubkey.to_string())
                .await
                .map_err(|e| {
                    error!("Failed to record ticket {} escrow key: {}", ticket.id, e);
                    Error::from(e)
                })?;

            if !stored {
                return Err(Error::BadRequest(
                    "Ticket reservation changed; request a new ticket".into(),
                ));
            }
        }

        // The entry form shows the entry and coordinator fees, and the browser refuses an
        // invoice for anything but those and the network fee before exposing it for payment.
        let price = self.ticket_price(&competition, &ticket).await?;
        let full_fee = price.ticket_price_sats;

        // Check if ticket already has a payment request (reuse existing invoice if not expired)
        // Invoice needs to stay active through:
        // 1. Registration period (until start_observation_date when entries close)
        // 2. Keymeld signing (~5 min buffer)
        // 3. Funding transaction broadcast (~5 min buffer)
        let now = time::OffsetDateTime::now_utc();
        let time_until_entries_close =
            (competition.event_submission.start_observation_date - now).whole_seconds();
        let buffer_seconds = 600i64; // 10 minutes buffer for signing + broadcast
        let invoice_expiry_seconds = (time_until_entries_close + buffer_seconds).max(900); // minimum 15 min
        let (payment_request, invoice_expires_at) = if let Some(existing_payment_request) =
            &ticket.payment_request
        {
            // Expired unpaid invoices are rotated atomically by the ticket
            // store. LND does not permit reusing a cancelled payment hash.
            (existing_payment_request.clone(), ticket.invoice_expires_at)
        } else {
            // An Arkade competition's invoice comes from the swap into the ticket's escrow.
            let (payment_request, expires_at) =
                if let Some(ark) = self.ark_for(ticket.competition_id).await? {
                    competition.require_ticket_admission(OffsetDateTime::now_utc())?;
                    self.ticket_ark_invoice(ark, &ticket, full_fee, competition.ticket_deadline())
                        .await?
                } else {
                    // Awaited lookups must not extend the invoice admission window.
                    competition.require_ticket_admission(OffsetDateTime::now_utc())?;
                    // Create new HODL invoice
                    let invoice = self
                        .ln
                        .add_hold_invoice(
                            full_fee,
                            invoice_expiry_seconds as u64,
                            hex::encode(payment_hash),
                            ticket.competition_id,
                        )
                        .await
                        .map_err(|e| {
                            error!("Failed to create HODL invoice: {}", e);
                            Error::BadRequest("Failed to create invoice".to_string())
                        })?;
                    (
                        invoice.payment_request,
                        time::OffsetDateTime::now_utc()
                            + time::Duration::seconds(invoice_expiry_seconds),
                    )
                };

            // Update ticket with payment request and expiry
            let stored = self
                .competition_store
                .update_ticket_payment_request(&ticket, &payment_request, expires_at)
                .await
                .map_err(|e| {
                    error!("Failed to update ticket with payment request: {}", e);
                    Error::from(e)
                })?;

            if !stored {
                self.cancel_superseded_invoice(ticket.id, ticket.hash.clone())
                    .await;
                return Err(Error::BadRequest(
                    "Ticket reservation changed; request a new ticket".into(),
                ));
            }
            (payment_request, Some(expires_at))
        };

        let keymeld_session_id = keymeld_registration
            .as_ref()
            .map(|assignment| assignment.session_id.clone());
        let keymeld_enclave_public_key = keymeld_registration
            .as_ref()
            .map(|assignment| assignment.enclave_public_key.clone());

        Ok(TicketResponse {
            ticket_id: ticket.id,
            payment_request,
            invoice_expires_at,
            payment_hash: hex::encode(payment_hash),
            amount_sats: full_fee,
            price,
            // ticket_id is used as the keymeld user_id for consistency
            keymeld_user_id: ticket.id,
            keymeld_gateway_url: self.keymeld_gateway_url.clone(),
            keymeld_session_id,
            keymeld_enclave_public_key,
            keymeld_registration,
        })
    }

    pub async fn get_ticket_status(
        &self,
        user_pubkey: String,
        competition_id: Uuid,
        ticket_id: Uuid,
    ) -> Result<TicketStatus, Error> {
        let ticket = self
            .competition_store
            .get_ticket(ticket_id)
            .await
            .map_err(|e| {
                debug!("error: {:?}", e);
                match e {
                    sqlx::Error::RowNotFound => Error::NotFound("Ticket not found".into()),
                    e => Error::from(e),
                }
            })?;

        // Verify this ticket belongs to this competition
        if ticket.competition_id != competition_id {
            return Err(Error::BadRequest(
                "Ticket does not belong to this competition".into(),
            ));
        }

        // Verify this ticket was reserved by this user
        if ticket.reserved_by.as_deref() != Some(&user_pubkey) {
            return Err(Error::BadRequest("Ticket not reserved by this user".into()));
        }

        Ok(ticket.get_status())
    }

    pub async fn get_competition(&self, competition_id: Uuid) -> Result<Competition, Error> {
        self.get_competition_detail(competition_id, true).await
    }

    /// A detailed public read, optionally omitting the signed contract's transaction graph.
    pub async fn get_competition_detail(
        &self,
        competition_id: Uuid,
        include_signed_contract: bool,
    ) -> Result<Competition, Error> {
        let mut competition = self
            .competition_store
            .get_competition_detail(competition_id, include_signed_contract)
            .map_err(|e| {
                error!(
                    "failed to get competition: competition_id {} {:?}",
                    competition_id, e
                );
                Error::from(e)
            })
            .await?;
        self.attach_queue_details(std::slice::from_mut(&mut competition))
            .await?;
        self.attach_kickoff_checks(std::slice::from_mut(&mut competition))
            .await?;
        Ok(competition)
    }

    /// A competition as the public pages read it: without its signed contract, which no page
    /// shows. Decoding a signed contract rebuilds every outcome's transactions, which for a
    /// 20-entry pool paying two places is most of the time its leaderboard takes. One whose
    /// expiry transaction was broadcast is read whole, since whether its pot went back by expiry
    /// is told by comparing its outcome transaction with the contract's expiry transaction.
    pub async fn get_competition_for_page(
        &self,
        competition_id: Uuid,
    ) -> Result<Competition, Error> {
        let competition = self.get_competition_detail(competition_id, false).await?;
        if competition.expiry_broadcasted_at.is_none() {
            return Ok(competition);
        }
        self.get_competition(competition_id).await
    }

    /// Delete a competition by ID. Only allowed if no entries have been paid.
    pub async fn delete_competition(&self, competition_id: Uuid) -> Result<(), Error> {
        // First check if competition exists and has no paid entries
        let competition = self.get_competition(competition_id).await?;
        if competition.kind == super::CompetitionKind::Pool
            || competition.pools_formed_at.is_some()
            || (competition.kind == super::CompetitionKind::Queued
                && self
                    .competition_store
                    .ticket_ids(competition_id)
                    .await?
                    .into_iter()
                    .next()
                    .is_some())
        {
            // A queued competition's tickets hold buy-ins in escrows, paid or on their way; its
            // pools hold its players' entries.
            return Err(Error::BadRequest(format!(
                "Cannot delete competition {competition_id}: it is a pool, formed pools, or has \
                 tickets"
            )));
        }

        if competition.total_paid_entries > 0 {
            return Err(Error::BadRequest(format!(
                "Cannot delete competition {} - it has {} paid entries",
                competition_id, competition.total_paid_entries
            )));
        }

        self.competition_store
            .delete_competition(competition_id)
            .await
            .map_err(|e| {
                error!(
                    "failed to delete competition: competition_id {} {:?}",
                    competition_id, e
                );
                Error::from(e)
            })?;

        info!("Deleted competition: {}", competition_id);
        Ok(())
    }

    pub async fn handle_invoice_accepted(
        &self,
        competition_id: Uuid,
        ticket_hash: &str,
    ) -> Result<(), Error> {
        self.competition_store
            .mark_ticket_paid(ticket_hash, competition_id)
            .await
            .map_err(|e| match e {
                DatabaseWriteError::Database(sqlx::Error::RowNotFound) => {
                    Error::BadRequest("Invalid ticket or competition".into())
                }
                e => Error::from(e),
            })?;
        self.wake_competition(competition_id);

        Ok(())
    }

    pub async fn add_entry(&self, pubkey: String, mut entry: AddEntry) -> Result<UserEntry, Error> {
        self.require_new_money_allowed()?;
        let competition = self
            .competition_store
            .get_competition(entry.event_id)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => Error::BadRequest("Competition not found".into()),
                e => {
                    error!("error {:?}", e);
                    Error::from(e)
                }
            })?;

        competition.require_entry_admission(OffsetDateTime::now_utc())?;
        let entry_deadline = competition.event_submission.start_observation_date;
        let max_per_player = competition.event_submission.max_entries_per_player;
        let kind = competition.kind;
        validate_entry_keys(&mut entry)?;
        validate_entry(entry.clone().into(), competition).await?;

        debug!("entry: {:?}", entry);
        let ticket = self
            .competition_store
            .get_ticket(entry.ticket_id)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => Error::BadRequest("Ticket not found".into()),
                e => {
                    error!("error {:?}", e);
                    Error::from(e)
                }
            })?;

        if ticket.reserved_by.as_deref() != Some(&pubkey) {
            return Err(Error::BadRequest("Ticket not reserved by this user".into()));
        }

        if ticket.paid_at.is_none() {
            return Err(Error::BadRequest("Ticket has not been paid".into()));
        }

        if ticket.entry_id.is_some() {
            return Err(Error::BadRequest("Ticket has already been used".into()));
        }

        if ticket.competition_id != entry.event_id {
            return Err(Error::BadRequest(
                "Ticket belongs to a different competition".into(),
            ));
        }

        if let Some(btc_pubkey) = &ticket.ephemeral_pubkey {
            if btc_pubkey != &entry.ephemeral_pubkey {
                return Err(Error::BadRequest(format!(
                    "Entry public key {} must match ticket escrow public key {}",
                    entry.ephemeral_pubkey, btc_pubkey
                )));
            }
        }

        // With automatic payouts the entry id is the one the ticket's payout authorization
        // names (checked below), made when the player started the entry. The entry is finished
        // within the window that id allows; a paid ticket left past it has lapsed and is
        // refunded, as any paid ticket left without an entry. Its write checks the window again.
        let finish_by = if self
            .competition_store
            .has_automatic_payouts(entry.event_id)
            .await?
        {
            if super::queued::check_entry_id(entry.id, OffsetDateTime::now_utc()).is_err() {
                return Err(Error::BadRequest(super::queued::ENTRY_WINDOW_PASSED.into()));
            }
            Some(super::queued::entry_finish_by(entry.id).map_err(Error::BadRequest)?)
        } else {
            None
        };

        if self.is_keymeld_enabled() {
            self.use_ticket_registration(&mut entry, &ticket).await?;
        }
        let policy = self.validate_entry_payout_policy(&entry, &ticket).await?;
        if self.is_keymeld_enabled() {
            let data = ParticipantRegistrationData {
                encrypted_private_key: entry.encrypted_keymeld_private_key.clone().ok_or_else(
                    || Error::BadRequest("Missing authorized Keymeld registration envelope".into()),
                )?,
                public_key: entry.ephemeral_pubkey.clone(),
                auth_pubkey: entry.keymeld_auth_pubkey.clone().ok_or_else(|| {
                    Error::BadRequest("Missing Keymeld authentication key".into())
                })?,
                context: entry.keymeld_registration_context.clone().ok_or_else(|| {
                    Error::BadRequest("Missing Keymeld registration context".into())
                })?,
                payout_policy: policy
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|error| Error::Bitcoin(error.into()))?,
                escrow_policy: entry.keymeld_escrow_policy.clone(),
            };
            coordinator_core::keymeld::verify_registration_policy(
                &data.context,
                data.payout_policy.as_ref(),
                entry.keymeld_escrow_policy.as_ref(),
            )
            .map_err(|error| Error::BadRequest(error.to_string()))?;
            if kind == super::CompetitionKind::Queued {
                // A key deposit, checked by the enclave when the ticket was paid for.
                self.check_queued_entry_registration(entry.event_id, &ticket, &entry, &data)
                    .await?;
            } else {
                let stored = self
                    .competition_store
                    .get_keymeld_session(entry.event_id)
                    .await
                    .map_err(Error::from)?
                    .ok_or_else(|| {
                        Error::BadRequest("Competition has no authorized Keymeld session".into())
                    })?;
                self.restore_keymeld_session(&stored)?
                    .validate_registration(&UserId::from(ticket.id), &data)
                    .map_err(|_| {
                        Error::BadRequest("Invalid Keymeld registration context".into())
                    })?;
            }
            // The entry must register the key the ticket was paid with, if one was sent before
            // paying: that is the key its escrow is refunded with.
            if let Some(stored) = self
                .competition_store
                .ticket_registration(ticket.id, &ticket.hash)
                .await?
            {
                let stored: TicketRegistration =
                    serde_json::from_str(&stored).map_err(|e| Error::Bitcoin(e.into()))?;
                let sent = TicketRegistration {
                    ephemeral_pubkey: entry.ephemeral_pubkey.clone(),
                    encrypted_keymeld_private_key: data.encrypted_private_key.clone(),
                    keymeld_auth_pubkey: data.auth_pubkey.clone(),
                    keymeld_registration_context: data.context.clone(),
                    keymeld_escrow_policy: data.escrow_policy.clone(),
                };
                if !stored.same_as(&sent) {
                    return Err(Error::BadRequest(
                        "The entry's Keymeld registration differs from the one sent for its \
                         ticket before paying"
                            .into(),
                    ));
                }
            }
        }

        let mut user_entry = entry.clone().into_user_entry(pubkey);
        if policy.is_some() {
            user_entry.entry_submission.id = ticket.id;
        }
        let user_entry = match self
            .competition_store
            .add_entry_with_policy_before(
                user_entry,
                ticket.id,
                policy,
                entry_deadline,
                finish_by,
                max_per_player,
            )
            .await
        {
            Ok(EntryAdmission::Added(entry)) => *entry,
            Ok(EntryAdmission::Closed) => {
                return Err(Error::BadRequest(super::admission::ENTRIES_CLOSED.into()))
            }
            Ok(EntryAdmission::EntryLimit) => return Err(entry_limit_error(max_per_player)),
            Ok(EntryAdmission::Lapsed) => {
                return Err(Error::BadRequest(super::queued::ENTRY_WINDOW_PASSED.into()))
            }
            Err(error) => {
                let unique_conflict = matches!(&error,
                    DatabaseWriteError::Database(sqlx::Error::Database(error)) if error.is_unique_violation());
                let ticket_has_entry = unique_conflict
                    && self
                        .competition_store
                        .get_ticket(ticket.id)
                        .await?
                        .entry_id
                        .is_some();
                if !ticket_has_entry {
                    error!(
                        "Failed to save entry {} for competition {}: {}",
                        entry.id, entry.event_id, error
                    );
                }
                return Err(super::admission::entry_write_error(error, ticket_has_entry));
            }
        };

        self.wake_competition(user_entry.event_id);
        Ok(user_entry)
    }

    /// An entry for a paid ticket that leaves out its Keymeld registration is entered with the
    /// one sent for the ticket before paying: the player paid, then their page reloaded before
    /// the entry went in, and a paid ticket's registration can no longer be sent again. It was
    /// checked when it was sent, and is checked again below as the entry's. It must be for the
    /// entry's key.
    async fn use_ticket_registration(
        &self,
        entry: &mut AddEntry,
        ticket: &Ticket,
    ) -> Result<(), Error> {
        if entry.encrypted_keymeld_private_key.is_some()
            || entry.keymeld_auth_pubkey.is_some()
            || entry.keymeld_registration_context.is_some()
            || entry.keymeld_escrow_policy.is_some()
        {
            return Ok(());
        }
        let Some(stored) = self
            .competition_store
            .ticket_registration(ticket.id, &ticket.hash)
            .await?
        else {
            return Ok(());
        };
        let stored: TicketRegistration =
            serde_json::from_str(&stored).map_err(|e| Error::Bitcoin(e.into()))?;
        if stored.ephemeral_pubkey != entry.ephemeral_pubkey {
            return Err(Error::BadRequest(
                "The entry key differs from the one its ticket was paid with".into(),
            ));
        }
        entry.encrypted_keymeld_private_key = Some(stored.encrypted_keymeld_private_key);
        entry.keymeld_auth_pubkey = Some(stored.keymeld_auth_pubkey);
        entry.keymeld_registration_context = Some(stored.keymeld_registration_context);
        entry.keymeld_escrow_policy = stored.keymeld_escrow_policy;
        Ok(())
    }

    /// The tickets `pubkey` paid for and has not entered yet, the first paid first, so the entry
    /// can be finished with the registration sent before paying (see [`Self::add_entry`]).
    ///
    /// For one competition: only while it takes entries. For all of them, the caller keeps the
    /// ones whose competitions still do. A ticket without the registration its entry needs, or
    /// without a payout authorization naming its entry id, is left out: it can only be refunded.
    /// So is one whose entry id is older than the entry may be (see `queued::check_entry_id`):
    /// its entry is refused, and the ticket refunded.
    pub async fn paid_tickets(
        &self,
        pubkey: &str,
        competition_id: Option<Uuid>,
    ) -> Result<Vec<super::PaidTicket>, Error> {
        Ok(self.unentered_tickets(pubkey, competition_id).await?.paid)
    }

    /// The tickets `pubkey` paid for and has not entered: those it can still enter (see
    /// [`Self::paid_tickets`]), and those that lapsed, whose entry fees are refunded (see
    /// [`super::LapsedTicket`]). For a single competition, also whether a lapsed ticket keeps the
    /// player from paying for another seat.
    ///
    /// For one competition: only while it takes entries. For all of them, the caller keeps the
    /// ones whose competitions still do.
    pub async fn unentered_tickets(
        &self,
        pubkey: &str,
        competition_id: Option<Uuid>,
    ) -> Result<super::UnenteredTickets, Error> {
        let now = OffsetDateTime::now_utc();
        // The single competition asked about, and how many entries it allows one player.
        let mut single = None;
        if let Some(competition_id) = competition_id {
            let competition = self
                .competition_store
                .get_competition(competition_id)
                .await
                .map_err(|e| match e {
                    sqlx::Error::RowNotFound => Error::NotFound("Competition not found".into()),
                    e => Error::from(e),
                })?;
            if competition.require_entry_admission(now).is_err() {
                return Ok(super::UnenteredTickets::default());
            }
            if competition.kind == super::CompetitionKind::Single {
                single = Some((
                    competition_id,
                    competition.event_submission.max_entries_per_player,
                ));
            }
        }
        let keymeld = self.is_keymeld_enabled();
        let mut unentered = super::UnenteredTickets::default();
        for ticket in self
            .competition_store
            .paid_unentered_tickets(pubkey, competition_id)
            .await?
        {
            if ticket
                .entry_id
                .is_some_and(|entry_id| super::queued::entry_window_passed(entry_id, now))
            {
                unentered.lapsed.push(super::LapsedTicket {
                    ticket_id: ticket.ticket_id,
                    competition_id: ticket.competition_id,
                });
            } else if let Some(paid) = Self::enterable(ticket, keymeld, now) {
                unentered.paid.push(paid);
            }
        }
        // A single competition's lapsed ticket still counts as the player's entry, so once their
        // paid tickets reach its limit no new ticket is issued (see `TicketReservation::Lapsed`).
        if let Some((competition_id, max_per_player)) = single {
            if !unentered.lapsed.is_empty() {
                let paid = self
                    .competition_store
                    .paid_ticket_count(competition_id, pubkey)
                    .await?;
                unentered.pay_refused = paid >= u64::from(max_per_player);
            }
        }
        Ok(unentered)
    }

    /// A paid ticket without an entry, as a page finishes its entry, if it can be (see
    /// [`Self::paid_tickets`]).
    fn enterable(
        ticket: super::PaidUnenteredTicket,
        keymeld: bool,
        now: OffsetDateTime,
    ) -> Option<super::PaidTicket> {
        if keymeld && !ticket.registered {
            return None;
        }
        // The entry id names the entry key; without a payout authorization naming it, a page
        // cannot finish the entry.
        let policy: coordinator_escrow::authorization::PayoutPolicy =
            serde_json::from_str(ticket.payout_policy.as_deref()?).ok()?;
        let consent = coordinator_escrow::queued::EntryConsent::from_policy(&policy).ok()?;
        let entry_id = consent.entry_id();
        super::queued::check_entry_id(entry_id, now).ok()?;
        Some(super::PaidTicket {
            ticket_id: ticket.ticket_id,
            competition_id: ticket.competition_id,
            entry_id,
            ephemeral_pubkey: ticket.entry_pubkey,
            finish_by: super::queued::entry_finish_by(entry_id).ok()?,
        })
    }

    /// Keep the Keymeld registration a player sends for their ticket before paying for it.
    ///
    /// It is checked as an entry's would be, so that a ticket paid for but never used for an
    /// entry can still have its escrow refunded. It lasts only as long as the reservation.
    pub async fn register_ticket(
        &self,
        pubkey: String,
        competition_id: Uuid,
        ticket_id: Uuid,
        mut registration: TicketRegistration,
    ) -> Result<(), Error> {
        if !self.is_keymeld_enabled() {
            return Err(Error::BadRequest(
                "This coordinator does not register entries with Keymeld".into(),
            ));
        }
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => Error::NotFound("Competition not found".into()),
                e => Error::from(e),
            })?;
        competition.require_entry_admission(OffsetDateTime::now_utc())?;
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
                "Ticket belongs to a different competition".into(),
            ));
        }
        if ticket.reserved_by.as_deref() != Some(&pubkey) {
            return Err(Error::BadRequest("Ticket not reserved by this user".into()));
        }
        if ticket.entry_id.is_some() {
            return Err(Error::BadRequest("Ticket has already been used".into()));
        }
        let entry_key = Point::from_hex(&registration.ephemeral_pubkey).map_err(|_| {
            Error::BadRequest("ephemeral_pubkey must be a compressed secp256k1 point in hex".into())
        })?;
        registration.ephemeral_pubkey = hex::encode(entry_key.serialize());
        if ticket
            .ephemeral_pubkey
            .as_ref()
            .is_some_and(|key| key != &registration.ephemeral_pubkey)
        {
            return Err(Error::BadRequest(
                "The registration's key differs from the ticket's escrow key".into(),
            ));
        }
        let policy = self
            .competition_store
            .ticket_payout_policy(ticket.id, &ticket.hash)
            .await?;
        if self
            .competition_store
            .has_automatic_payouts(competition_id)
            .await?
        {
            if policy.is_none() {
                return Err(Error::BadRequest(
                    "Missing pre-payment payout authorization".into(),
                ));
            }
            let registered_key = self
                .competition_store
                .ticket_payout_public_key(ticket.id, &ticket.hash)
                .await?;
            if registered_key != registration.ephemeral_pubkey {
                return Err(Error::BadRequest(
                    "The registration's key differs from its pre-payment payout authorization"
                        .into(),
                ));
            }
        }
        let data = ParticipantRegistrationData {
            encrypted_private_key: registration.encrypted_keymeld_private_key.clone(),
            public_key: registration.ephemeral_pubkey.clone(),
            auth_pubkey: registration.keymeld_auth_pubkey.clone(),
            context: registration.keymeld_registration_context.clone(),
            payout_policy: policy
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| Error::Bitcoin(error.into()))?,
            escrow_policy: registration.keymeld_escrow_policy.clone(),
        };
        coordinator_core::keymeld::verify_registration_policy(
            &data.context,
            data.payout_policy.as_ref(),
            data.escrow_policy.as_ref(),
        )
        .map_err(|error| Error::BadRequest(error.to_string()))?;
        if competition.kind == super::CompetitionKind::Queued {
            // A key deposit: no session exists yet, so the enclave checks it on its own.
            self.validate_queued_deposit(&competition, ticket.id, &data)
                .await?;
        } else {
            let stored = self
                .competition_store
                .get_keymeld_session(competition_id)
                .await
                .map_err(Error::from)?
                .ok_or_else(|| {
                    Error::BadRequest("Competition has no authorized Keymeld session".into())
                })?;
            self.restore_keymeld_session(&stored)?
                .validate_registration(&UserId::from(ticket.id), &data)
                .map_err(|_| Error::BadRequest("Invalid Keymeld registration context".into()))?;
        }
        let json = serde_json::to_string(&registration).map_err(|e| Error::Bitcoin(e.into()))?;
        match self
            .competition_store
            .store_ticket_registration_before(
                ticket.id,
                ticket.hash.clone(),
                pubkey,
                json,
                competition.event_submission.start_observation_date,
            )
            .await?
            .ok_or_else(|| Error::BadRequest(super::admission::ENTRIES_CLOSED.into()))?
        {
            RegistrationStored::Stored | RegistrationStored::Unchanged => Ok(()),
            RegistrationStored::ReservationChanged => Err(Error::BadRequest(
                "Ticket reservation changed; request a new ticket".into(),
            )),
            RegistrationStored::Fixed => Err(Error::BadRequest(
                "The ticket is paid, so its Keymeld registration can no longer change".into(),
            )),
        }
    }

    pub async fn get_entries(
        &self,
        pubkey: String,
        filter: SearchBy,
    ) -> Result<Vec<UserEntry>, Error> {
        self.competition_store
            .get_user_entries(pubkey, filter)
            .map_err(Error::from)
            .await
    }

    /// Get lightweight entry views for the entries list page.
    /// Single query that joins entries with competitions for dates and payout status.
    pub async fn get_user_entry_views(&self, pubkey: String) -> Result<Vec<UserEntryView>, Error> {
        self.competition_store
            .get_user_entry_views(pubkey)
            .map_err(Error::from)
            .await
    }

    /// Get a single entry by ID (public, for leaderboard entry details)
    pub async fn get_entry_by_id(&self, entry_id: Uuid) -> Result<Option<UserEntry>, Error> {
        self.competition_store
            .get_entry_by_id(entry_id)
            .map_err(Error::from)
            .await
    }

    pub async fn get_contract_parameters(
        &self,
        pubkey: String,
        competition_id: Uuid,
    ) -> Result<FundedContract, Error> {
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;

        // Verify user has an entry in this competition
        let entries = self
            .competition_store
            .get_user_entries(
                pubkey.clone(),
                SearchBy {
                    event_ids: Some(vec![competition_id]),
                },
            )
            .await?;

        if entries.is_empty() {
            return Err(Error::NotFound(format!(
                "No entry found for user in competition {}",
                competition_id
            )));
        }

        let contract = competition.contract_parameters.ok_or_else(|| {
            Error::NotFound(format!(
                "Contract parameters not yet available for competition {}",
                competition_id
            ))
        })?;

        let funding_outpoint = competition.funding_outpoint.ok_or_else(|| {
            Error::NotFound(format!(
                "Funding transaction is not yet available for competition {}",
                competition_id
            ))
        })?;

        let funding_psbt_base64 = competition.funding_psbt_base64;
        if funding_psbt_base64.is_none()
            && !self.competition_store.is_ark_funded(competition_id).await?
        {
            return Err(Error::NotFound(format!(
                "Funding psbt is not yet available for competition {}",
                competition_id
            )));
        }

        // Get keymeld signing info if enabled
        let keymeld = if self.is_keymeld_enabled() {
            self.get_keymeld_signing_info(competition_id, &pubkey, &entries[0])
                .await
                .ok()
        } else {
            None
        };

        Ok(FundedContract {
            contract_params: contract,
            funding_outpoint,
            funding_psbt_base64,
            keymeld,
        })
    }

    /// Get keymeld signing info for a user's entry
    /// Only returns info if the user's ticket has been paid (HODL invoice accepted)
    /// Decrypts the stored session secret and re-encrypts it to the user's nostr pubkey
    async fn get_keymeld_signing_info(
        &self,
        competition_id: Uuid,
        user_pubkey: &str,
        entry: &UserEntry,
    ) -> Result<KeymeldSigningInfo, Error> {
        // Check that the user's ticket has been paid before revealing keymeld info
        let ticket = self
            .competition_store
            .get_ticket(entry.ticket_id)
            .await
            .map_err(Error::from)?;

        if ticket.paid_at.is_none() {
            return Err(Error::BadRequest(
                "Keymeld info not available until payment is received".to_string(),
            ));
        }

        let stored_session = self
            .competition_store
            .get_keymeld_session(competition_id)
            .await
            .map_err(Error::from)?
            .ok_or_else(|| {
                Error::NotFound(format!(
                    "Keymeld session not found for competition {}",
                    competition_id
                ))
            })?;

        let gateway_url = self
            .keymeld_gateway_url
            .clone()
            .ok_or_else(|| Error::BadRequest("Keymeld gateway URL not configured".to_string()))?;

        // Decrypt the session secret from storage
        let session = self.restore_keymeld_session(&stored_session)?;
        let session_secret = session.session_secret;

        // Re-encrypt to the user's pubkey
        let nostr_pubkey = NostrPublicKey::from_hex(user_pubkey)
            .map_err(|e| Error::BadRequest(format!("Invalid user pubkey: {}", e)))?;

        let coordinator_secret_key = SecretKey::from_slice(&self.private_key.serialize())
            .map_err(|e| Error::BadRequest(format!("Failed to create secret key: {}", e)))?;

        let encrypted_session_secret = nip44::encrypt(
            &coordinator_secret_key,
            &nostr_pubkey,
            hex::encode(session_secret),
            nip44::Version::V2,
        )
        .map_err(|e| Error::BadRequest(format!("NIP-44 encryption failed: {}", e)))?;

        Ok(KeymeldSigningInfo {
            enabled: true,
            gateway_url,
            session_id: stored_session.session_id,
            encrypted_session_secret,
            authorization_manifest: stored_session.authorization_manifest,
            // Use ticket_id as user_id for consistency with keygen session creation
            user_id: entry.ticket_id.to_string(),
        })
    }

    pub async fn submit_public_nonces(
        &self,
        pubkey: String,
        competition_id: Uuid,
        entry_id: Uuid,
        public_nonces: SigMap<PubNonce>,
    ) -> Result<(), Error> {
        debug!(
            "Submitting nonces for entry {}: {:?}",
            entry_id, public_nonces
        );
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;

        if competition.contract_parameters.is_none() {
            return Err(Error::BadRequest(
                "Contract parameters not yet available".to_string(),
            ));
        }

        let Some(coordinator_nonces) = competition.public_nonces.as_ref() else {
            return Err(Error::BadRequest(
                "Coordinator nonces not yet available".to_string(),
            ));
        };

        if !public_nonces.is_mirror(coordinator_nonces) {
            return Err(Error::BadRequest(format!(
                "public nonces do not match competitions: {}",
                entry_id
            )));
        }

        let entries = self
            .competition_store
            .get_user_entries(
                pubkey,
                SearchBy {
                    event_ids: Some(vec![competition_id]),
                },
            )
            .await?;

        let entry = entries
            .iter()
            .find(|e| e.id == entry_id)
            .ok_or_else(|| Error::NotFound(format!("Entry {} not found", entry_id)))?;

        if entry.public_nonces.is_some() {
            return Err(Error::BadRequest(
                "Public nonces already submitted for this entry".to_string(),
            ));
        }

        let stored = self
            .competition_store
            .add_public_nonces(entry_id, public_nonces)
            .await
            .map_err(|e| {
                error!(
                    "failed save entry public nonces: entry_id {}, event_id {} {:?}",
                    entry_id, competition_id, e
                );
                Error::from(e)
            })?;
        if !stored {
            return Err(Error::BadRequest(
                "Public nonces already submitted for this entry".to_string(),
            ));
        }

        Ok(())
    }

    pub async fn get_aggregate_nonces(
        &self,
        pubkey: String,
        competition_id: Uuid,
    ) -> Result<SigMap<AggNonce>, Error> {
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;

        let entries = self
            .competition_store
            .get_user_entries(
                pubkey,
                SearchBy {
                    event_ids: Some(vec![competition_id]),
                },
            )
            .await?;

        if entries.is_empty() {
            return Err(Error::NotFound(format!(
                "No entry found for user in competition {}",
                competition_id
            )));
        }

        competition.aggregated_nonces.ok_or_else(|| {
            Error::NotFound(format!(
                "Aggregate nonces not yet available for competition {}",
                competition_id
            ))
        })
    }

    pub async fn submit_final_signatures(
        &self,
        pubkey: String,
        competition_id: Uuid,
        entry_id: Uuid,
        final_signatures: FinalSignatures,
    ) -> Result<(), Error> {
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;

        if competition.contract_parameters.is_none() {
            return Err(Error::BadRequest(
                "Contract parameters not yet available".to_string(),
            ));
        }

        let Some(comp_partial_signatures) = competition.partial_signatures else {
            return Err(Error::BadRequest(
                "Contract partial_signatures not yet available".to_string(),
            ));
        };

        if !final_signatures
            .partial_signatures
            .is_mirror(&comp_partial_signatures)
        {
            return Err(Error::BadRequest(format!(
                "partial signatures do not match competitions: {}",
                entry_id
            )));
        }
        debug!("adding signatures on entry {} for {}", entry_id, pubkey);
        let entries = self
            .competition_store
            .get_user_entries(
                pubkey,
                SearchBy {
                    event_ids: Some(vec![competition_id]),
                },
            )
            .await?;

        entries
            .iter()
            .find(|e| e.id == entry_id)
            .ok_or_else(|| Error::NotFound(format!("Entry {} not found", entry_id)))?;

        let stored = self
            .competition_store
            .add_final_signatures(entry_id, final_signatures)
            .await
            .map_err(|e| {
                error!(
                    "failed save entry signatures: entry_id {}, event_id {} {:?}",
                    entry_id, competition_id, e
                );
                Error::from(e)
            })?;
        if !stored {
            return Err(Error::BadRequest(
                "Signatures already submitted for this entry".to_string(),
            ));
        }

        Ok(())
    }

    /// The checks every payout path shares: the caller owns the entry, the
    /// competition is attested and still open for sellbacks, the entry won,
    /// and the key and preimage handed over are the entry's own. Returns the
    /// winnings in sats.
    async fn verify_payout_release(
        &self,
        pubkey: &str,
        competition_id: Uuid,
        entry_id: Uuid,
        ticket_id: Uuid,
        ephemeral_private_key: &str,
        payout_preimage: &str,
    ) -> Result<u64, Error> {
        if self
            .competition_store
            .entry_payout_policy(entry_id)
            .await?
            .is_some()
        {
            return Err(Error::BadRequest(
                "This entry uses payment-proof escrow; submit a signed invoice authorization"
                    .into(),
            ));
        }
        let competition = self
            .competition_store
            .get_competition(competition_id)
            .await?;
        if !competition.is_attested() && !competition.settled_by_expiry() {
            return Err(Error::BadRequest(
                "Competition results not yet attested".into(),
            ));
        }
        if competition.is_delta_broadcasted() || competition.is_completed() {
            return Err(Error::BadRequest(
                "Funds already received to user's on-chain key".into(),
            ));
        }

        let entries = self
            .competition_store
            .get_user_entries(
                pubkey.to_string(),
                SearchBy {
                    event_ids: Some(vec![competition_id]),
                },
            )
            .await?;
        let entry = entries
            .iter()
            .find(|e| e.id == entry_id)
            .ok_or_else(|| Error::NotFound(format!("Entry {} not found", entry_id)))?;
        if entry.ticket_id != ticket_id {
            return Err(Error::BadRequest("Invalid ticket for this entry".into()));
        }
        let tickets = self.competition_store.get_tickets(competition_id).await?;
        if !tickets.contains_key(&entry.id) {
            return Err(Error::NotFound("Ticket not found".into()));
        }
        if let Some(paid_out_at) = entry.paid_out_at {
            return Err(Error::BadRequest(format!(
                "Entry {} already paid out at {}",
                entry.id, paid_out_at
            )));
        }
        if self.competition_store.payout_held(entry.id).await? {
            return Err(Error::Conflict(
                "This payout is being checked; try again later".into(),
            ));
        }

        let outcome = competition.get_current_outcome()?;
        let signed_contract = competition
            .signed_contract
            .as_ref()
            .ok_or_else(|| Error::BadRequest("Competition contract not yet signed".into()))?;
        let ephemeral_pubkey = Point::from_hex(&entry.ephemeral_pubkey)
            .map_err(|e| Error::BadRequest(format!("Invalid ephemeral pubkey: {}", e)))?;
        let rejected = |e: PayoutRejection| Error::BadRequest(e.to_string());
        let payout_amount_sats =
            winner_payout_sats(signed_contract.params(), &outcome, &ephemeral_pubkey)
                .map_err(rejected)?;
        verify_entry_key(ephemeral_private_key, &ephemeral_pubkey).map_err(rejected)?;
        verify_payout_preimage(payout_preimage, &entry.payout_hash).map_err(rejected)?;
        debug!(
            "Entry {} wins {} sats for outcome {:?}",
            entry.id, payout_amount_sats, outcome
        );
        Ok(payout_amount_sats)
    }

    /// Pay a winner the invoice they pasted. The key and preimage arrive
    /// before the payment, so the winner trusts the coordinator to pay; see
    /// `PayoutInfo`.
    pub async fn submit_ticket_payout(
        &self,
        pubkey: String,
        competition_id: Uuid,
        entry_id: Uuid,
        payout_info: PayoutInfo,
    ) -> Result<(), Error> {
        let invoice =
            parse_invoice(&payout_info.ln_invoice).map_err(|e| Error::BadRequest(e.to_string()))?;
        let payout_amount_sats = self
            .verify_payout_release(
                &pubkey,
                competition_id,
                entry_id,
                payout_info.ticket_id,
                &payout_info.ephemeral_private_key,
                &payout_info.payout_preimage,
            )
            .await?;
        // An amountless invoice is paid the winnings; a stated amount must be
        // exactly the winnings.
        if let Some(invoice_msat) = invoice.amount_milli_satoshis() {
            if invoice_msat != payout_amount_sats.saturating_mul(1000) {
                return Err(Error::BadRequest(format!(
                    "Invoice amount {} sats does not match expected payout {} sats",
                    invoice_msat / 1000,
                    payout_amount_sats
                )));
            }
        }
        self.pay_payout(
            entry_id,
            payout_info.payout_preimage,
            payout_info.ephemeral_private_key,
            payout_info.ln_invoice,
            payout_amount_sats,
        )
        .await?;
        Ok(())
    }

    /// Legacy address recovery for entries without escrow authorization.
    /// The caller explicitly releases entry secrets before Lightning payment.
    /// Escrow-authorized entries use the background worker instead.
    pub async fn claim_ticket_payout(
        &self,
        pubkey: String,
        competition_id: Uuid,
        entry_id: Uuid,
        claim: PayoutClaimInfo,
        address: &LightningAddress,
    ) -> Result<PayoutClaimReceipt, Error> {
        let payout_amount_sats = self
            .verify_payout_release(
                &pubkey,
                competition_id,
                entry_id,
                claim.ticket_id,
                &claim.ephemeral_private_key,
                &claim.payout_preimage,
            )
            .await?;
        let amount_msat = payout_amount_sats
            .checked_mul(1000)
            .ok_or_else(|| Error::BadRequest("Payout amount is out of range".into()))?;
        let request = self
            .lnurl
            .resolve(address)
            .await
            .map_err(payout_unavailable)?;
        let invoice = self
            .lnurl
            .request_invoice(&request, amount_msat)
            .await
            .map_err(payout_unavailable)?;
        let payout_id = self
            .pay_payout(
                entry_id,
                claim.payout_preimage,
                claim.ephemeral_private_key,
                invoice.to_string(),
                payout_amount_sats,
            )
            .await?;
        Ok(PayoutClaimReceipt {
            payout_id,
            lightning_address: address.to_string(),
            amount_sats: payout_amount_sats,
        })
    }

    /// Record the pending payout for PayoutWatcher to send and reconcile.
    /// The database allows one live payout per entry across concurrent requests.
    async fn pay_payout(
        &self,
        entry_id: Uuid,
        payout_preimage: String,
        ephemeral_private_key: String,
        ln_invoice: String,
        payout_amount_sats: u64,
    ) -> Result<Uuid, Error> {
        let payout_id = self
            .competition_store
            .store_payout_info_pending(
                entry_id,
                payout_preimage,
                ephemeral_private_key,
                ln_invoice.clone(),
                payout_amount_sats,
            )
            .await
            .map_err(|e| match e {
                DatabaseWriteError::Database(sqlx::Error::Database(db))
                    if db.is_unique_violation() =>
                {
                    Error::BadRequest("A payout for this entry is already in progress".into())
                }
                e => Error::from(e),
            })?;
        info!("Payout {} initiated for entry {}", payout_id, entry_id);

        // The payout watcher is the sole sender. Persisting this outbox item
        // before acknowledging the request also survives shutdown before the
        // first RPC. Ambiguous RPC errors never release the entry's payout lock.
        Ok(payout_id)
    }
}

/// Resolution or invoice errors are the provider's or the address's; the
/// winner can fix the address or paste an invoice instead.
fn payout_unavailable(error: LnurlError) -> Error {
    Error::BadRequest(format!("Lightning Address payout failed: {error}"))
}

fn generate_players(
    entries: &Vec<UserEntry>,
    tickets: &HashMap<Uuid, Ticket>,
) -> Result<Vec<Player>, anyhow::Error> {
    let mut players = vec![];
    for entry in entries {
        let Some(ticket) = tickets.get(&entry.id) else {
            error!("ticket missing for entry {} , skipping", entry.id);
            continue;
        };

        let payout_hash = entry.payout_hash.as_str();
        debug!("player_pubkey: {}", entry.ephemeral_pubkey);

        let pubkey = Point::from_hex(&entry.ephemeral_pubkey)
            .map_err(|e| anyhow!("failed to get point: {}", e))?;
        let player = Player {
            pubkey,
            // coordinator generates this preimage and only shares after player has paid for a ticket
            ticket_hash: parse_hash32(&ticket.hash)?,
            // players generate this preimage and only share after winning with the coordinator
            payout_hash: parse_hash32(payout_hash)?,
        };
        players.push(player);
    }

    Ok(players)
}
/// A 32-byte hash from hex. Entry and ticket hashes are validated on the way
/// in; a bad row must still fail the competition rather than panic the watcher.
fn parse_hash32(hex_str: &str) -> Result<[u8; 32], anyhow::Error> {
    let hex_str = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    let bytes = hex::decode(hex_str).map_err(|e| anyhow!("invalid hash hex: {}", e))?;
    bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| anyhow!("hash must be 32 bytes, got {}", bytes.len()))
}

/// Entry keys are used verbatim when the contract is built; reject anything
/// the contract builder could not parse so one entry cannot poison a
/// competition.
/// Refusal for a player who already has as many entries as a competition allows one player.
pub(super) fn entry_limit_error(max_per_player: u32) -> Error {
    Error::BadRequest(match max_per_player {
        1 => "You've already entered this competition".into(),
        max => format!("You've already made the {max} entries this competition allows one player"),
    })
}

fn validate_entry_keys(entry: &mut AddEntry) -> Result<(), Error> {
    let pubkey = Point::from_hex(&entry.ephemeral_pubkey).map_err(|_| {
        Error::BadRequest("ephemeral_pubkey must be a compressed secp256k1 point in hex".into())
    })?;
    let payout_hash = parse_hash32(&entry.payout_hash)
        .map_err(|_| Error::BadRequest("payout_hash must be 32 bytes in hex".into()))?;
    // The database's per-competition uniqueness constraints compare strings.
    // Store a single encoding so case/prefix aliases cannot bypass them.
    entry.ephemeral_pubkey = hex::encode(pubkey.serialize());
    entry.payout_hash = hex::encode(payout_hash);
    Ok(())
}

/// Each paid place's share of the pot, in percent, first place first.
pub fn get_percentage_weights(num_winners: usize) -> Vec<u64> {
    match num_winners {
        1 => vec![100],
        2 => vec![70, 30],
        3 => vec![45, 35, 20],
        4 => vec![42, 30, 18, 10],
        5 => vec![40, 27, 16, 9, 8],
        _ => vec![100], // fallback to winner takes all
    }
}

fn generate_payouts(
    competition: &Competition,
    entries: &[UserEntry],
    players: &[Player],
) -> Result<BTreeMap<Outcome, PayoutWeights>, anyhow::Error> {
    debug!("Generating payouts for {} players", players.len());

    // NOAA outcome indices refer to entries sorted by their submitted entry IDs.
    // Contract players keep ticket order, so map each winner back by public key.
    let mut oracle_entries: Vec<_> = entries.iter().collect();
    oracle_entries.sort_by_key(|entry| entry.entry_submission.id);
    let mut payouts: BTreeMap<Outcome, PayoutWeights> = BTreeMap::new();

    let possible_rankings = generate_ranking_permutations(
        entries.len(),
        competition.event_submission.number_of_places_win,
    );
    debug!("Generated {} possible rankings", possible_rankings.len());
    for (outcome_index, winner_indices) in possible_rankings.iter().enumerate() {
        debug!(
            "Processing outcome {} with winner indices: {:?}",
            outcome_index, winner_indices
        );

        // Special handling for "all players" outcome
        if winner_indices.len() == entries.len() {
            debug!("Processing special 'all players' outcome for equal refunds");

            // Ratios preserve equality even when the player count does not divide 100.
            let equal_weights: PayoutWeights = (0..players.len()).map(|i| (i, 1)).collect();

            debug!(
                "Final weights for refund outcome {}: {:?}",
                outcome_index, equal_weights
            );

            payouts.insert(Outcome::Attestation(outcome_index), equal_weights);
            continue;
        }

        // Normal outcome processing
        let entry_pubkeys = winner_indices
            .iter()
            .map(|&index| oracle_entries[index].ephemeral_pubkey.clone())
            .collect();
        debug!("Winner pubkeys: {:?}", entry_pubkeys);

        let player_indices = find_player_indices(players, entry_pubkeys)?;
        debug!("Mapped to player indices: {:?}", player_indices);

        if player_indices.len() != competition.event_submission.number_of_places_win {
            return Err(anyhow!(
                "Incorrect number of winners for outcome {}",
                outcome_index
            ));
        }

        let percentage_weights =
            get_percentage_weights(competition.event_submission.number_of_places_win);
        let mut payout_weights: BTreeMap<PlayerIndex, u64> = BTreeMap::new();

        for (rank, &player_index) in player_indices.iter().enumerate() {
            let weight = percentage_weights[rank];
            debug!(
                "Assigning weight {} to player index {}",
                weight, player_index
            );
            payout_weights.insert(player_index, weight);
        }

        debug!(
            "Final weights for outcome {}: {:?}",
            outcome_index, payout_weights
        );

        // Verify total weight is 100
        let total_weight: u64 = payout_weights.values().sum();
        if total_weight != 100 {
            return Err(anyhow!(
                "Total weight for outcome {} should be 100, got {}",
                outcome_index,
                total_weight
            ));
        }

        payouts.insert(Outcome::Attestation(outcome_index), payout_weights);
    }

    // Expiry refunds the same stake to every player too.
    let expiry_weights = (0..players.len()).map(|i| (i, 1)).collect();
    payouts.insert(Outcome::Expiry, expiry_weights);

    debug!("Generated {} total outcomes", payouts.len());
    Ok(payouts)
}

pub fn generate_ranking_permutations(num_players: usize, rankings: usize) -> Vec<Vec<usize>> {
    let mut permutations = (0..num_players)
        .permutations(rankings)
        .collect::<Vec<Vec<usize>>>();

    // Always add the special "refund all" outcome
    permutations.push((0..num_players).collect());

    permutations
}

/// Pre-compute DLC subset definitions for keygen session creation.
///
/// This generates subset definitions based on the competition parameters (number of entries
/// and number of winners). Each outcome has a subset containing the coordinator plus all
/// winning players for that outcome.
///
/// The player_user_ids must be ordered to match the player indices (0, 1, 2, ...).
/// At competition creation time, tickets are generated in order, so ticket_ids map
/// directly to player indices.
///
/// Returns DlcSubsetInfo containing:
/// - definitions: SubsetDefinition list for keygen session creation
/// - outcome_subset_ids: Mapping from outcome index to subset UUID for signing
pub fn compute_dlc_subset_definitions(
    coordinator_user_id: UserId,
    player_user_ids: &[UserId],
    number_of_places_win: usize,
) -> DlcSubsetInfo {
    let num_players = player_user_ids.len();
    let possible_rankings = generate_ranking_permutations(num_players, number_of_places_win);

    let mut definitions = Vec::new();
    let mut outcome_subset_ids = BTreeMap::new();

    for (outcome_index, winner_indices) in possible_rankings.iter().enumerate() {
        let subset_id = Uuid::now_v7();
        outcome_subset_ids.insert(outcome_index, subset_id);

        // Subset includes: coordinator + all winners for this outcome
        let mut participants = vec![coordinator_user_id.clone()];
        for &winner_idx in winner_indices {
            if winner_idx < player_user_ids.len() {
                participants.push(player_user_ids[winner_idx].clone());
            }
        }

        debug!(
            "Outcome {}: subset {} with {} participants (winners: {:?})",
            outcome_index,
            subset_id,
            participants.len(),
            winner_indices
        );

        definitions.push(SubsetDefinition::with_id(subset_id, participants));
    }

    info!(
        "Pre-computed {} subset definitions for {} players with {} winners per outcome",
        definitions.len(),
        num_players,
        number_of_places_win
    );

    DlcSubsetInfo {
        definitions,
        outcome_subset_ids,
    }
}

fn verify_accepted_keymeld_roster(
    session: &DlcKeygenSession,
    signed: &SignedRoster,
    expected_keys: &BTreeMap<UserId, Vec<u8>>,
    expected_contexts: &BTreeMap<UserId, RegistrationContext>,
    coordinator_id: UserId,
    number_of_places_win: usize,
) -> Result<(), anyhow::Error> {
    let roster = &signed.roster;
    let recipients = &session.recipient_authorization;
    let enclave = recipients
        .user_enclave_assignments
        .get(&coordinator_id)
        .ok_or_else(|| anyhow!("Coordinator enclave is absent from pinned recipients"))?;
    let key = recipients
        .recipient_public_keys
        .get(enclave)
        .ok_or_else(|| anyhow!("Coordinator enclave key is absent from pinned recipients"))?;
    signed.verify(key)?;
    signed.verify_registrations(&session.authorization_manifest)?;
    roster.verify_aggregates()?;
    if roster.participants != *expected_keys
        || !matches!(roster.taproot_tweak, keymeld_sdk::TaprootTweak::None)
    {
        return Err(anyhow!(
            "Keymeld roster does not match accepted participant keys or funding tweak"
        ));
    }
    for (user, authorization) in &roster.registrations {
        if recipients.user_enclave_assignments.get(user) != Some(&authorization.context.enclave_id)
            || authorization.context.require_signing_approval
            || (user != &coordinator_id
                && expected_contexts.get(user) != Some(&authorization.context))
        {
            return Err(anyhow!("Keymeld roster registration differs from accepted entry or delegated signing policy"));
        }
    }
    let players = expected_keys
        .keys()
        .filter(|user| *user != &coordinator_id)
        .cloned()
        .collect::<Vec<_>>();
    let rankings = generate_ranking_permutations(players.len(), number_of_places_win);
    if rankings.len() != session.outcome_subset_ids.len()
        || roster.subset_definitions.len() != session.outcome_subset_ids.len()
    {
        return Err(anyhow!("Keymeld subsets do not match competition outcomes"));
    }
    for (outcome, winners) in rankings.into_iter().enumerate() {
        let subset_id = session
            .outcome_subset_ids
            .get(&outcome)
            .ok_or_else(|| anyhow!("Missing Keymeld outcome subset"))?;
        let subset = roster
            .subset_definitions
            .iter()
            .find(|subset| &subset.subset_id == subset_id)
            .ok_or_else(|| anyhow!("Missing authorized outcome subset"))?;
        let mut participants = vec![coordinator_id.clone()];
        participants.extend(winners.into_iter().map(|winner| players[winner].clone()));
        if subset.participants != participants {
            return Err(anyhow!(
                "Keymeld subset participants differ from competition payout recipients"
            ));
        }
    }
    if !session.aggregate_key.is_empty() && session.aggregate_key != roster.aggregate_public_key {
        return Err(anyhow!(
            "Keymeld aggregate key differs from the completed session"
        ));
    }
    Ok(())
}

fn find_player_indices(
    players: &[Player],
    entry_ticket_pubkeys: Vec<String>,
) -> Result<Vec<usize>, anyhow::Error> {
    entry_ticket_pubkeys
        .into_iter()
        .map(|pubkey| {
            let pubkey_point = Point::from_hex(&pubkey)?;
            players
                .iter()
                .position(|player| player.pubkey == pubkey_point)
                .ok_or_else(|| anyhow!("No player found for pubkey: {}", pubkey))
        })
        .collect()
}

/// Copy a player's signatures into the funding PSBT: only their own
/// `partial_sigs`, only on inputs whose witness script pushes their key, and
/// only from a packet spending the same transaction. Nothing else in a
/// player's packet is trusted, so a player cannot alter other inputs or
/// fields. Returns how many signatures were copied.
fn merge_sender_signatures(
    master: &mut Psbt,
    sender: &Psbt,
    sender_key: &BitcoinPublicKey,
) -> Result<usize, anyhow::Error> {
    if sender.unsigned_tx != master.unsigned_tx {
        return Err(anyhow!("funding PSBT spends a different transaction"));
    }
    let key_bytes = sender_key.to_bytes();
    let mut copied = 0;
    for (master_input, sender_input) in master.inputs.iter_mut().zip(&sender.inputs) {
        let Some(script) = &master_input.witness_script else {
            continue;
        };
        let pushes_key = script.instructions().any(|instruction| {
            matches!(instruction, Ok(Instruction::PushBytes(bytes)) if bytes.as_bytes() == key_bytes)
        });
        if !pushes_key {
            continue;
        }
        if let Some(signature) = sender_input.partial_sigs.get(sender_key) {
            if signature.sighash_type != EcdsaSighashType::All {
                return Err(anyhow!(
                    "escrow input signed with sighash {}, only ALL is accepted",
                    signature.sighash_type
                ));
            }
            master_input.partial_sigs.insert(*sender_key, *signature);
            copied += 1;
        }
    }
    Ok(copied)
}

async fn signed_funding_tx(
    bitcoin_client: Arc<dyn Bitcoin>,
    mut funding_tx: Psbt,
) -> Result<Transaction, anyhow::Error> {
    debug!("Funding Psbt before coordinator signing: {:?}", funding_tx);

    // Sign the PSBT (including escrow inputs)
    let fully_signed = bitcoin_client
        .sign_psbt_with_escrow_support(&mut funding_tx)
        .await?;

    debug!(
        "Coordinator signing complete. Fully signed: {}",
        fully_signed
    );

    // Log signature state after signing
    for (i, input) in funding_tx.inputs.iter().enumerate() {
        if input.witness_script.is_some() {
            debug!("Input {} signature count: {}", i, input.partial_sigs.len());
            for pk in input.partial_sigs.keys() {
                debug!("  - Signed by: {}", pk);
            }
        }
    }

    // Verify we have all required signatures
    let mut validation_errors = Vec::new();
    for (i, input) in funding_tx.inputs.iter().enumerate() {
        // Skip already finalized inputs
        if input.final_script_witness.is_some() {
            debug!("Input {} is already finalized", i);
            continue;
        }

        // Check escrow inputs
        if input.witness_script.is_some() {
            // For 2-of-2 multisig escrow, we need exactly 2 signatures
            if input.partial_sigs.len() < 2 {
                validation_errors.push(format!(
                    "Input {}: Escrow input has {} signatures, needs 2",
                    i,
                    input.partial_sigs.len()
                ));
            }
        } else if input.partial_sigs.is_empty() && input.tap_key_sig.is_none() {
            validation_errors.push(format!("Input {}: No signatures present", i));
        }
    }

    if !validation_errors.is_empty() {
        return Err(anyhow!(
            "PSBT not ready for finalization. Issues: {}",
            validation_errors.join(", ")
        ));
    }

    // Now finalize the PSBT
    let finalized = bitcoin_client
        .finalize_psbt_with_escrow_support(&mut funding_tx)
        .await?;

    if !finalized {
        return Err(anyhow!("Failed to finalize PSBT after signing"));
    }

    // Extract the final transaction
    match funding_tx.clone().extract_tx() {
        Ok(final_tx) => {
            debug!(
                "Successfully extracted and finalized funding transaction: {}",
                final_tx.compute_txid()
            );
            Ok(final_tx)
        }
        Err(e) => {
            // Detailed debugging if extraction fails
            debug!("Failed to extract transaction: {:?}", e);

            for (i, input) in funding_tx.inputs.iter().enumerate() {
                if input.final_script_witness.is_none() && input.witness_script.is_some() {
                    debug!("Input {} not finalized:", i);
                    debug!("  - Signatures: {}", input.partial_sigs.len());
                    if let Some(ws) = &input.witness_script {
                        debug!("  - Witness script: {}", ws.to_hex_string());
                    }
                }
            }

            Err(anyhow!("Failed to extract transaction: {}", e))
        }
    }
}

fn p2tr_script_pubkey(pubkey: Point) -> ScriptBuf {
    let (xonly, _) = pubkey.into();
    let tweaked = TweakedPublicKey::dangerous_assume_tweaked(convert_xonly_key(xonly));
    ScriptBuf::new_p2tr_tweaked(tweaked)
}

/// A sweep whose fee would leave less than the dust limit, so the network would reject it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UneconomicSweep {
    /// The value of the output to sweep.
    value: Amount,
    /// The sweep's fee at `fee_rate`.
    fee: Amount,
    fee_rate: FeeRate,
    /// The smallest output the destination script may be paid.
    dust_limit: Amount,
    /// Whether even LND's fee rate floor would leave dust, so no fee rate ever makes the output
    /// worth sweeping. Otherwise fees are only high for now, and a later sweep may succeed.
    permanent: bool,
}

impl std::fmt::Display for UneconomicSweep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sweeping {} sats at {} sat/vB costs {} sats, leaving less than the {} sat dust limit{}",
            self.value.to_sat(),
            self.fee_rate.to_sat_per_kwu() as f64 / 250.0,
            self.fee.to_sat(),
            self.dust_limit.to_sat(),
            if self.permanent {
                " at any fee rate"
            } else {
                " until fees fall"
            }
        )
    }
}

impl std::error::Error for UneconomicSweep {}

/// Build a single-input sweep and return the position to sign in the new transaction.
/// The spent outpoint's `vout` identifies an output in the parent, not this input's index.
/// Fails without building anything when the fee would leave less than the dust limit.
fn simple_sweep_tx(
    destination_pubkey: Point,
    input: TxIn,
    input_weight: InputWeightPrediction,
    prevout_value: Amount,
    fee_rate: FeeRate,
) -> Result<(Transaction, usize), UneconomicSweep> {
    let script_pubkey = p2tr_script_pubkey(destination_pubkey);
    let dust_limit = script_pubkey.minimal_non_dust();
    let tx_weight = predict_weight([input_weight], [script_pubkey.len()]);
    let fee = fee_rate
        .checked_mul_by_weight(tx_weight)
        .unwrap_or(Amount::MAX);
    let leaves_dust = |fee: Amount| {
        prevout_value
            .checked_sub(fee)
            .is_none_or(|value| value < dust_limit)
    };
    if leaves_dust(fee) {
        let floor_fee = LND_FEE_RATE_FLOOR
            .checked_mul_by_weight(tx_weight)
            .unwrap_or(Amount::MAX);
        return Err(UneconomicSweep {
            value: prevout_value,
            fee,
            fee_rate,
            dust_limit,
            permanent: leaves_dust(floor_fee),
        });
    }
    let value = prevout_value - fee;
    let transaction = Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input: vec![input],
        output: vec![TxOut {
            value,
            script_pubkey,
        }],
    };
    Ok((transaction, 0))
}

#[cfg(test)]
#[path = "settlement_sweep_tests.rs"]
mod settlement_sweep_tests;

/// Seed for the market maker's MuSig2 nonces.
///
/// Secret nonces are never stored: each signing step re-derives them and checks
/// they reproduce the published public nonces, so they must be deterministic.
/// The seed binds the key, the funding outpoint and the full contract
/// parameters, so a changed contract never reuses a nonce. The remaining rule
/// is that a nonce set must only ever sign one set of aggregate nonces; the
/// write-once `public_nonces`/`partial_signatures` fields and the one-shot
/// nonce submission per entry enforce that.
fn create_deterministic_rng(
    funding_outpoint: &OutPoint,
    private_key: Scalar,
    params: &ContractParameters,
) -> Result<ChaCha20Rng, anyhow::Error> {
    let params_digest = sha256::Hash::hash(&serde_json::to_vec(params)?);
    let tag = sha256::Hash::hash(b"coordinator/musig-nonce/v1");

    let mut engine = sha256::Hash::engine();
    engine.input(tag.as_byte_array());
    engine.input(tag.as_byte_array());
    engine.input(&private_key.serialize());
    engine.input(funding_outpoint.txid.as_byte_array());
    engine.input(&funding_outpoint.vout.to_le_bytes());
    engine.input(params_digest.as_byte_array());

    Ok(ChaCha20Rng::from_seed(
        sha256::Hash::from_engine(engine).to_byte_array(),
    ))
}

async fn validate_entry(entry: AddEventEntry, competition: Competition) -> Result<(), Error> {
    if entry.id.get_version_num() != 7 {
        return Err(Error::BadRequest(format!(
            "Client needs to provide a valid Uuidv7 for entry id {}",
            entry.id
        )));
    }

    if competition.event_submission.scoring_rules().is_streak() {
        if !entry.expected_observations.is_empty() || entry.captain.is_some() {
            return Err(Error::BadRequest(
                "Use opening_pick for Streak instead of observations or a Captain".into(),
            ));
        }
        // Paid tickets and older clients may still enter without an initial
        // choice. They can make one during the regular Round 1 window.
        if let Some(pick) = entry.opening_pick {
            let event = &competition.event_submission;
            if !event.locations.contains(&pick.target)
                || !event
                    .metrics()
                    .iter()
                    .any(|metric| metric.id() == pick.metric)
            {
                return Err(Error::BadRequest("Choose an available Round 1 line".into()));
            }
        }
        return Ok(());
    }
    if entry.opening_pick.is_some() {
        return Err(Error::BadRequest(
            "Only Streak accepts an opening pick".into(),
        ));
    }

    let metrics = competition.event_submission.metrics();
    let mut choice_count = 0;
    for weather_choice in &entry.expected_observations {
        for (metric, pick) in [
            (Metric::TempHigh, &weather_choice.temp_high),
            (Metric::TempLow, &weather_choice.temp_low),
            (Metric::WindSpeed, &weather_choice.wind_speed),
        ] {
            if pick.is_none() {
                continue;
            }
            // The oracle refuses every entry of an event when one picks a metric it doesn't score.
            if !metrics.contains(&metric) {
                return Err(Error::BadRequest(format!(
                    "entry_id {} not valid, this competition does not score {}",
                    entry.id,
                    metric.id()
                )));
            }
            choice_count += 1;
        }

        if choice_count > competition.event_submission.number_of_values_per_entry {
            return Err(Error::BadRequest(format!(
                "entry_id {0} not valid, too many value choices, max allowed {1} but got {2}",
                entry.id, competition.event_submission.number_of_values_per_entry, choice_count
            )));
        }
    }

    if choice_count != competition.event_submission.number_of_values_per_entry {
        return Err(Error::BadRequest(format!(
            "Make exactly {} picks; you made {choice_count}",
            competition.event_submission.number_of_values_per_entry,
        )));
    }
    let mut locations = std::collections::HashSet::new();
    if entry
        .expected_observations
        .iter()
        .any(|choice| !locations.insert(&choice.stations))
    {
        return Err(Error::BadRequest(
            "Each city may appear only once in an entry".into(),
        ));
    }

    let locations_choose: Vec<String> = entry
        .expected_observations
        .clone()
        .iter()
        .map(|weather_vals| weather_vals.stations.clone())
        .collect();
    let all_valid_locations = locations_choose
        .iter()
        .all(|choose| competition.event_submission.locations.contains(choose));
    if !all_valid_locations {
        return Err(Error::BadRequest(format!(
            "entry_id {0} not valid, choose locations not in the even",
            entry.id
        )));
    }
    match competition.event_submission.scoring_rules() {
        crate::infra::oracle::ScoringRules::Showdown => {
            let Some(captain) = &entry.captain else {
                return Err(Error::BadRequest(
                    "Star one of your picks as your 2× Captain".into(),
                ));
            };
            let matches_pick = entry.expected_observations.iter().any(|choice| {
                choice.stations == captain.target
                    && match captain.metric.as_str() {
                        "temp_high" => choice.temp_high.is_some(),
                        "temp_low" => choice.temp_low.is_some(),
                        "wind_speed" => choice.wind_speed.is_some(),
                        _ => false,
                    }
            });
            if !matches_pick {
                return Err(Error::BadRequest(format!(
                    "Captain pick {}/{} must be one of your selected picks",
                    captain.target, captain.metric
                )));
            }
        }
        crate::infra::oracle::ScoringRules::Lines
        | crate::infra::oracle::ScoringRules::Fixed
        | crate::infra::oracle::ScoringRules::Streak => {
            if entry.captain.is_some() {
                return Err(Error::BadRequest(
                    "Captain picks are only supported for Showdown competitions".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod oracle_payout_order_tests {
    use super::*;

    #[test]
    fn oracle_entry_order_maps_to_ticket_order_players_for_every_ranking() {
        let now = OffsetDateTime::now_utc();
        let competition = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now + time::Duration::days(2),
            start_observation_date: now,
            end_observation_date: now + time::Duration::days(1),
            locations: vec!["KORD".into()],
            number_of_values_per_entry: 1,
            number_of_places_win: 2,
            total_allowed_entries: 3,
            entry_fee: 1_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(10),
            total_competition_pool: 2_700,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        let entry_ids = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        let tickets = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        let players: Vec<Player> = (1..=3)
            .map(|index| Player {
                pubkey: Scalar::from_slice(&[index; 32]).unwrap().base_point_mul(),
                ticket_hash: [index; 32],
                payout_hash: [index + 3; 32],
            })
            .collect();
        // Tickets 1 and 2 submit before ticket 0. Oracle order is players [1, 2, 0].
        let entries: Vec<_> = [2, 0, 1]
            .iter()
            .enumerate()
            .map(|(player, &entry)| {
                AddEntry {
                    opening_pick: None,
                    id: entry_ids[entry],
                    ticket_id: tickets[player],
                    event_id: competition.id,
                    ephemeral_pubkey: hex::encode(players[player].pubkey.serialize()),
                    payout_hash: hex::encode(players[player].payout_hash),
                    expected_observations: vec![],
                    captain: None,
                    encrypted_keymeld_private_key: None,
                    keymeld_auth_pubkey: None,
                    keymeld_registration_context: None,
                    keymeld_escrow_policy: None,
                }
                .into_user_entry(String::new())
            })
            .collect();

        let payouts = generate_payouts(&competition, &entries, &players).unwrap();
        for (outcome, winners) in [[1, 2], [1, 0], [2, 1], [2, 0], [0, 1], [0, 2]]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                payouts[&Outcome::Attestation(outcome)],
                BTreeMap::from([(winners[0], 70), (winners[1], 30)]),
            );
        }
        assert_eq!(
            payouts[&Outcome::Attestation(6)],
            BTreeMap::from([(0, 1), (1, 1), (2, 1)]),
        );
        assert_eq!(entries[0].ticket_id, tickets[0]);
    }
}

#[cfg(test)]
mod funding_lifecycle_tests {
    use super::*;

    #[test]
    fn confirmation_requirements_count_blocks_since_inclusion() {
        assert_eq!(confirmation_depth(900_000, 900_000), 1);
        assert_eq!(confirmation_depth(900_004, 900_000), 5);
        assert_eq!(confirmation_depth(900_005, 900_000), 6);
        assert_eq!(confirmation_depth(899_999, 900_000), 0);
    }

    #[test]
    fn funding_reservations_cover_future_competitions_and_extend_overdue_sessions() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let signing_date = now + time::Duration::days(30);
        let competition = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date,
            start_observation_date: now + time::Duration::days(28),
            end_observation_date: now + time::Duration::days(29),
            locations: vec![],
            number_of_values_per_entry: 1,
            number_of_places_win: 1,
            total_allowed_entries: 1,
            entry_fee: 1_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(10),
            total_competition_pool: 900,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        assert_eq!(
            competition.funding_reservation_deadline(now).unwrap(),
            (signing_date + time::Duration::days(1)).unix_timestamp() as u64,
        );
        let restarted_at = signing_date + time::Duration::days(2);
        assert_eq!(
            competition
                .funding_reservation_deadline(restarted_at)
                .unwrap(),
            (restarted_at + time::Duration::days(1)).unix_timestamp() as u64,
        );
    }
}

#[cfg(test)]
mod keymeld_authorization_tests {
    use super::*;
    use keymeld_core::{authorization::EnclaveRecipientAuthorization, KeyAggContext, PublicKey};
    use keymeld_sdk::{
        types::{ParticipantRoster, RegistrationAuthorization, SessionAuthorizationManifest},
        AuthorizationCredentials, EnclaveId, SessionCredentials, SessionId, UserCredentials,
    };

    struct Fixture {
        session: DlcKeygenSession,
        roster: SignedRoster,
        keys: BTreeMap<UserId, Vec<u8>>,
        contexts: BTreeMap<UserId, RegistrationContext>,
        coordinator: UserId,
        player: UserId,
    }

    fn fixture() -> Fixture {
        let coordinator = UserId::new_v7();
        let player = UserId::new_v7();
        let session_id = SessionId::new_v7();
        let creator = AuthorizationCredentials::from_secret(&[9; 32]).unwrap();
        let authority = AuthorizationCredentials::from_secret(&[2; 32]).unwrap();
        let credentials = SessionCredentials::from_session_secret(&[3; 32]).unwrap();
        let registrations = BTreeMap::from([
            (
                coordinator.clone(),
                AuthorizationCredentials::from_secret(&[4; 32]).unwrap(),
            ),
            (
                player.clone(),
                AuthorizationCredentials::from_secret(&[5; 32]).unwrap(),
            ),
        ]);
        let participant_keys = BTreeMap::from([
            (
                coordinator.clone(),
                UserCredentials::from_private_key(&[1; 32]).unwrap(),
            ),
            (
                player.clone(),
                UserCredentials::from_private_key(&[7; 32]).unwrap(),
            ),
        ]);
        let keys: BTreeMap<_, _> = participant_keys
            .iter()
            .map(|(id, key)| (id.clone(), key.public_key_bytes()))
            .collect();
        let subsets =
            compute_dlc_subset_definitions(coordinator.clone(), std::slice::from_ref(&player), 1);
        let manifest = keymeld_sdk::SignedSessionManifest::sign(
            SessionAuthorizationManifest {
                keygen_session_id: session_id.clone(),
                coordinator_user_id: coordinator.clone(),
                creator_pubkey: creator.public_key_bytes(),
                signing_pubkey: authority.public_key_bytes(),
                session_public_key: credentials.public_key_bytes(),
                participant_verifiers: registrations
                    .iter()
                    .map(|(id, credential)| (id.clone(), credential.public_key_bytes()))
                    .collect(),
                timeout_secs: 300,
                max_signing_sessions: None,
                encrypted_taproot_tweak: "unused-in-roster-test".into(),
                subset_definitions: subsets
                    .definitions
                    .iter()
                    .map(|subset| keymeld_core::protocol::SubsetDefinition {
                        subset_id: subset.subset_id,
                        participants: subset.participants.clone(),
                    })
                    .collect(),
                deposit_scope: None,
            },
            &creator.export_secret(),
        )
        .unwrap();
        let enclave = EnclaveId::new(1);
        let enclave_key = AuthorizationCredentials::from_secret(&[8; 32])
            .unwrap()
            .public_key_bytes();
        let recipients = EnclaveRecipientAuthorization::sign(
            &manifest,
            BTreeMap::from([(coordinator.clone(), enclave), (player.clone(), enclave)]),
            BTreeMap::from([(enclave, enclave_key.clone())]),
            &creator.export_secret(),
        )
        .unwrap();
        let contexts: BTreeMap<_, _> = participant_keys
            .iter()
            .map(|(id, key)| {
                (
                    id.clone(),
                    RegistrationContext {
                        keygen_session_id: session_id.clone(),
                        user_id: id.clone(),
                        manifest_hash: manifest.digest().unwrap(),
                        enclave_id: enclave,
                        enclave_key_epoch: 1,
                        public_key: key.public_key_bytes(),
                        auth_pubkey: key
                            .derive_session_auth_pubkey(&session_id.to_string())
                            .unwrap(),
                        require_signing_approval: false,
                    },
                )
            })
            .collect();
        let authorized = contexts
            .iter()
            .map(|(id, context)| {
                let envelope = participant_keys[id]
                    .prepare_registration(context.clone(), &hex::encode(&enclave_key))
                    .unwrap();
                (
                    id.clone(),
                    RegistrationAuthorization::sign(
                        &registrations[id].export_secret(),
                        context.clone(),
                        &envelope,
                    )
                    .unwrap(),
                )
            })
            .collect();
        let mut public_keys = keys
            .values()
            .map(|key| PublicKey::from_slice(key).unwrap())
            .collect::<Vec<_>>();
        public_keys.sort_by_key(|key| key.serialize());
        let aggregate: PublicKey = KeyAggContext::new(public_keys).unwrap().aggregated_pubkey();
        let aggregate = aggregate.serialize().to_vec();
        let roster = SignedRoster::sign(
            ParticipantRoster {
                keygen_session_id: session_id.clone(),
                manifest_hash: manifest.digest().unwrap(),
                participants: keys.clone(),
                registrations: authorized,
                aggregate_public_key: aggregate.clone(),
                subset_aggregate_keys: subsets
                    .definitions
                    .iter()
                    .map(|subset| (subset.subset_id, aggregate.clone()))
                    .collect(),
                subset_definitions: manifest.manifest.subset_definitions.clone(),
                taproot_tweak: keymeld_sdk::TaprootTweak::None,
            },
            &[8; 32],
        )
        .unwrap();
        Fixture {
            session: DlcKeygenSession {
                session_id,
                session_secret: [3; 32],
                authorization_manifest: manifest,
                recipient_authorization: recipients,
                signing_authority: authority,
                registration_authorities: registrations,
                aggregate_key: aggregate,
                outcome_subset_ids: subsets.outcome_subset_ids,
            },
            roster,
            keys,
            contexts,
            coordinator,
            player,
        }
    }

    #[test]
    fn funding_roster_accepts_only_the_paid_entry_keys_and_contexts() {
        let mut fixture = fixture();
        verify_accepted_keymeld_roster(
            &fixture.session,
            &fixture.roster,
            &fixture.keys,
            &fixture.contexts,
            fixture.coordinator.clone(),
            1,
        )
        .unwrap();
        fixture.keys.insert(
            fixture.player.clone(),
            UserCredentials::from_private_key(&[10; 32])
                .unwrap()
                .public_key_bytes(),
        );
        assert!(verify_accepted_keymeld_roster(
            &fixture.session,
            &fixture.roster,
            &fixture.keys,
            &fixture.contexts,
            fixture.coordinator.clone(),
            1
        )
        .is_err());
        fixture.keys = fixture.roster.roster.participants.clone();
        fixture
            .contexts
            .get_mut(&fixture.player)
            .unwrap()
            .enclave_key_epoch += 1;
        assert!(verify_accepted_keymeld_roster(
            &fixture.session,
            &fixture.roster,
            &fixture.keys,
            &fixture.contexts,
            fixture.coordinator,
            1
        )
        .is_err());
    }

    #[test]
    fn funding_roster_rejects_substituted_aggregates_and_outcome_assignments() {
        let mut fixture = fixture();
        fixture.roster.roster.aggregate_public_key = UserCredentials::from_private_key(&[10; 32])
            .unwrap()
            .public_key_bytes();
        fixture.roster = SignedRoster::sign(fixture.roster.roster, &[8; 32]).unwrap();
        assert!(verify_accepted_keymeld_roster(
            &fixture.session,
            &fixture.roster,
            &fixture.keys,
            &fixture.contexts,
            fixture.coordinator,
            1
        )
        .is_err());
        let mut fixture = self::fixture();
        fixture.session.outcome_subset_ids.insert(0, Uuid::now_v7());
        assert!(verify_accepted_keymeld_roster(
            &fixture.session,
            &fixture.roster,
            &fixture.keys,
            &fixture.contexts,
            fixture.coordinator,
            1
        )
        .is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlctix::{attestation_locking_point, hashlock, MarketMaker};
    use rand::RngCore;

    #[test]
    fn entry_key_validation_normalizes_aliases_before_uniqueness_checks() {
        let key = Scalar::from_slice(&[1; 32]).unwrap().base_point_mul();
        let mut entry = AddEntry {
            opening_pick: None,
            id: Uuid::now_v7(),
            ticket_id: Uuid::now_v7(),
            event_id: Uuid::now_v7(),
            ephemeral_pubkey: hex::encode(key.serialize()).to_uppercase(),
            payout_hash: format!("0x{}", hex::encode([0xab; 32]).to_uppercase()),
            expected_observations: vec![],
            captain: None,
            encrypted_keymeld_private_key: None,
            keymeld_auth_pubkey: None,
            keymeld_registration_context: None,
            keymeld_escrow_policy: None,
        };
        validate_entry_keys(&mut entry).unwrap();
        assert_eq!(entry.ephemeral_pubkey, hex::encode(key.serialize()));
        assert_eq!(entry.payout_hash, hex::encode([0xab; 32]));
        entry.payout_hash = "00".into();
        assert!(validate_entry_keys(&mut entry).is_err());
    }

    #[test]
    fn merge_copies_only_the_players_own_escrow_signatures() {
        use bitcoin::{
            absolute::LockTime as AbsLockTime,
            ecdsa,
            script::Builder,
            secp256k1::{Message, Secp256k1, SecretKey},
            sighash::EcdsaSighashType,
            transaction::Version,
            Psbt, ScriptBuf, Transaction, TxIn, TxOut,
        };
        let secp = Secp256k1::new();
        let key = |byte: u8| {
            let secret = SecretKey::from_slice(&[byte; 32]).unwrap();
            (secret, BitcoinPublicKey::new(secret.public_key(&secp)))
        };
        let (alice_secret, alice) = key(1);
        let (mallory_secret, mallory) = key(2);
        let script_for = |k: &BitcoinPublicKey| {
            Builder::new()
                .push_key(k)
                .push_opcode(bitcoin::opcodes::all::OP_CHECKSIG)
                .into_script()
        };
        let sig = |secret: &SecretKey, byte: u8| ecdsa::Signature {
            signature: secp.sign_ecdsa(&Message::from_digest([byte; 32]), secret),
            sighash_type: EcdsaSighashType::All,
        };
        let tx = Transaction {
            version: Version::TWO,
            lock_time: AbsLockTime::ZERO,
            input: vec![TxIn::default(), TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(1),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let mut master = Psbt::from_unsigned_tx(tx.clone()).unwrap();
        master.inputs[0].witness_script = Some(script_for(&alice));
        master.inputs[1].witness_script = Some(script_for(&mallory));

        // Mallory's packet carries signatures for both inputs under both keys.
        let mut sender = master.clone();
        sender.inputs[0]
            .partial_sigs
            .insert(alice, sig(&alice_secret, 9));
        sender.inputs[0]
            .partial_sigs
            .insert(mallory, sig(&mallory_secret, 8));
        sender.inputs[1]
            .partial_sigs
            .insert(mallory, sig(&mallory_secret, 7));
        sender.inputs[1]
            .partial_sigs
            .insert(alice, sig(&alice_secret, 6));
        let copied = merge_sender_signatures(&mut master, &sender, &mallory).unwrap();
        assert_eq!(copied, 1);
        assert!(master.inputs[0].partial_sigs.is_empty());
        assert_eq!(master.inputs[1].partial_sigs.len(), 1);
        assert!(master.inputs[1].partial_sigs.contains_key(&mallory));

        // A packet for a different transaction is refused outright.
        let mut other_tx = tx;
        other_tx.output[0].value = Amount::from_sat(2);
        let other = Psbt::from_unsigned_tx(other_tx).unwrap();
        assert!(merge_sender_signatures(&mut master, &other, &alice).is_err());

        // A signature with the wrong sighash is refused.
        let mut wrong = sender.clone();
        wrong.inputs[0].partial_sigs.insert(
            alice,
            ecdsa::Signature {
                signature: sig(&alice_secret, 5).signature,
                sighash_type: EcdsaSighashType::None,
            },
        );
        assert!(merge_sender_signatures(&mut master, &wrong, &alice).is_err());
    }

    fn params() -> ContractParameters {
        let mut rng = rand::rng();
        let player = |rng: &mut rand::rngs::ThreadRng| Player {
            pubkey: Scalar::random(rng).base_point_mul(),
            ticket_hash: hashlock::sha256(&hashlock::preimage_random(rng)),
            payout_hash: hashlock::sha256(&hashlock::preimage_random(rng)),
        };
        let oracle = Scalar::random(&mut rng).base_point_mul();
        let nonce = Scalar::random(&mut rng).base_point_mul();
        ContractParameters {
            market_maker: MarketMaker {
                pubkey: Scalar::random(&mut rng).base_point_mul(),
            },
            players: vec![player(&mut rng), player(&mut rng)],
            event: dlctix::EventLockingConditions {
                locking_points: vec![
                    attestation_locking_point(oracle, nonce, b"a"),
                    attestation_locking_point(oracle, nonce, b"b"),
                ],
                expiry: None,
            },
            outcome_payouts: BTreeMap::from([
                (Outcome::Attestation(0), PayoutWeights::from([(0, 1)])),
                (Outcome::Attestation(1), PayoutWeights::from([(1, 1)])),
            ]),
            fee_rate: dlctix::bitcoin::FeeRate::from_sat_per_vb_u32(1),
            funding_value: Amount::from_sat(100_000),
            relative_locktime_block_delta: 72,
            anchor: None,
            outcome_bound_splits: false,
        }
    }

    fn first_draw(outpoint: &OutPoint, key: Scalar, params: &ContractParameters) -> u64 {
        create_deterministic_rng(outpoint, key, params)
            .unwrap()
            .next_u64()
    }

    #[test]
    fn nonce_seed_is_stable_for_the_same_contract() {
        let key = Scalar::random(&mut rand::rng());
        let outpoint = OutPoint::null();
        let params = params();

        assert_eq!(
            first_draw(&outpoint, key, &params),
            first_draw(&outpoint, key, &params)
        );
    }

    #[test]
    fn nonce_seed_changes_with_contract_params() {
        let key = Scalar::random(&mut rand::rng());
        let outpoint = OutPoint::null();
        let params = params();
        let mut changed = params.clone();
        changed.fee_rate = dlctix::bitcoin::FeeRate::from_sat_per_vb_u32(2);

        assert_ne!(
            first_draw(&outpoint, key, &params),
            first_draw(&outpoint, key, &changed)
        );
    }

    /// The reclaim of an unpaid winner's split output waits for the split transaction to
    /// confirm and then its full reclaim delay. It used to count from the outcome, so it was
    /// broadcast a minute after the split and rejected, which failed the competition.
    #[test]
    fn split_reclaim_waits_for_the_split_confirmation_and_its_delay() {
        assert_eq!(
            reclaim_readiness(None, 5_000, 288),
            ReclaimReadiness::SplitUnconfirmed
        );
        // Just confirmed, though the outcome is far more than 288 blocks old.
        assert_eq!(
            reclaim_readiness(Some(5_000), 5_000, 288),
            ReclaimReadiness::Wait { blocks: 288 }
        );
        assert_eq!(
            reclaim_readiness(Some(5_000), 5_287, 288),
            ReclaimReadiness::Wait { blocks: 1 }
        );
        assert_eq!(
            reclaim_readiness(Some(5_000), 5_288, 288),
            ReclaimReadiness::Ready
        );
        // A tip that disagrees with the confirmation waits rather than broadcasting.
        assert_eq!(
            reclaim_readiness(Some(5_000), 4_990, 288),
            ReclaimReadiness::Wait { blocks: 288 }
        );
    }
}

#[cfg(test)]
mod required_pick_tests {
    use super::*;
    use crate::infra::oracle::{ValueOptions, WeatherChoices};

    #[tokio::test]
    async fn entries_require_the_advertised_count_without_repeating_a_city() {
        let now = OffsetDateTime::now_utc();
        let mut event = CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now + time::Duration::days(2),
            start_observation_date: now,
            end_observation_date: now + time::Duration::DAY,
            locations: vec!["KORD".into(), "KJFK".into()],
            number_of_values_per_entry: 6,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee: 1000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(3),
            total_competition_pool: 2000,
            relative_locktime_block_delta: None,
            unlisted: true,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        };
        let choice = |station: &str| WeatherChoices {
            stations: station.into(),
            temp_high: Some(ValueOptions::Over),
            temp_low: Some(ValueOptions::Par),
            wind_speed: Some(ValueOptions::Under),
        };
        let mut entry = AddEventEntry {
            opening_pick: None,
            id: Uuid::now_v7(),
            event_id: event.id,
            expected_observations: vec![choice("KORD"), choice("KJFK")],
            captain: None,
        };
        assert!(validate_entry(entry.clone(), Competition::new(&event))
            .await
            .is_ok());
        // Showdown requires a Captain matching one of the entry's picks.
        let mut showdown_event = event.clone();
        showdown_event.scoring_rules = Some(crate::infra::oracle::ScoringRules::Showdown);
        assert!(
            validate_entry(entry.clone(), Competition::new(&showdown_event))
                .await
                .is_err()
        );
        let mut showdown_entry = entry.clone();
        showdown_entry.captain = Some(crate::infra::oracle::CaptainPick {
            target: "KORD".into(),
            metric: "temp_high".into(),
        });
        assert!(
            validate_entry(showdown_entry.clone(), Competition::new(&showdown_event))
                .await
                .is_ok()
        );
        // Captain is rejected on non-Showdown competitions.
        assert!(validate_entry(showdown_entry, Competition::new(&event))
            .await
            .is_err());
        entry.expected_observations[1].wind_speed = None;
        assert!(validate_entry(entry.clone(), Competition::new(&event))
            .await
            .is_err());
        entry.expected_observations[1] = choice("KORD");
        assert!(validate_entry(entry.clone(), Competition::new(&event))
            .await
            .is_err());
        // An older capped competition keeps its advertised count.
        event.number_of_values_per_entry = 1;
        entry.expected_observations = vec![WeatherChoices {
            stations: "KORD".into(),
            temp_high: Some(ValueOptions::Over),
            temp_low: None,
            wind_speed: None,
        }];
        assert!(validate_entry(entry.clone(), Competition::new(&event))
            .await
            .is_ok());
        entry.expected_observations.clear();
        assert!(validate_entry(entry.clone(), Competition::new(&event))
            .await
            .is_err());

        // Streak takes a separate opening choice, never single-round observations.
        let mut streak_event = event.clone();
        let interval = 7 * 86_400u64;
        let rounds = 12u32;
        streak_event.scoring_rules = Some(crate::infra::oracle::ScoringRules::Streak);
        streak_event.number_of_values_per_entry = 1;
        streak_event.end_observation_date = streak_event.start_observation_date
            + time::Duration::seconds((rounds as i64) * (interval as i64));
        streak_event.signing_date = streak_event.end_observation_date + time::Duration::hours(3);
        streak_event.streak = Some(crate::infra::oracle::StreakConfig {
            total_rounds: rounds,
            round_interval_secs: interval,
            observation_window_secs: 86_400,
            strikes_allowed: 1,
            pick_mode: crate::infra::oracle::StreakPickMode::AvoidTail,
        });
        assert!(streak_event.validate_oracle_settings().is_ok());
        assert!(
            validate_entry(entry.clone(), Competition::new(&streak_event))
                .await
                .is_ok()
        );
        entry.opening_pick = Some(crate::infra::oracle::OpeningPick {
            target: "KORD".into(),
            metric: "temp_high".into(),
            prediction: crate::infra::oracle::StreakPrediction::NotUnder,
        });
        assert!(
            validate_entry(entry.clone(), Competition::new(&streak_event))
                .await
                .is_ok()
        );
        entry.opening_pick.as_mut().unwrap().target = "UNKNOWN".into();
        assert!(validate_entry(entry, Competition::new(&streak_event))
            .await
            .is_err());
        let non_empty = AddEventEntry {
            opening_pick: None,
            id: Uuid::now_v7(),
            event_id: streak_event.id,
            expected_observations: vec![WeatherChoices {
                stations: "KORD".into(),
                temp_high: Some(ValueOptions::Over),
                temp_low: None,
                wind_speed: None,
            }],
            captain: None,
        };
        assert!(validate_entry(non_empty, Competition::new(&streak_event))
            .await
            .is_err());

        // AwaitingAttestation wakes right after Round 1 ends (for early attestation) instead of
        // sleeping all 12 weeks until end_observation_date.
        let streak_comp = Competition::new(&streak_event);
        let awaiting =
            crate::domain::competitions::states::AwaitingAttestation::from_competition(streak_comp);
        let round1_end =
            streak_event.start_observation_date + time::Duration::seconds(interval as i64);
        let check = awaiting.next_check(
            streak_event.start_observation_date + time::Duration::hours(1),
            std::time::Duration::from_secs(15),
        );
        assert_eq!(check, round1_end);
        let after_r1 = round1_end + time::Duration::minutes(10);
        let check_after = awaiting.next_check(after_r1, std::time::Duration::from_secs(15));
        assert_eq!(check_after, after_r1 + time::Duration::seconds(15));
    }
}
