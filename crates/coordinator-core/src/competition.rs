//! Pure competition, ticket, ledger, payout, and recovery domain DTOs and constants.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::leaderboard::{Metric, Phase};

/// Maximum characters of a competition display name.
pub const COMPETITION_NAME_LENGTH: usize = 40;

/// Maximum players per pool; matches `coordinator_escrow::pools::MAX_POOL_PLAYERS`.
pub const MAX_POOL_PLAYERS: u64 = 25;

/// Smallest pool size that pays multiple places; matches
/// `coordinator_escrow::queued::MULTI_PLACE_MIN_PLAYERS`.
pub const MULTI_PLACE_MIN_PLAYERS: u32 = 10;

/// The places a pool of `players` pays when its competition pays `places`: one below
/// [`MULTI_PLACE_MIN_PLAYERS`] players, all of them from there.
pub fn pool_places(places: u32, players: usize) -> u32 {
    if players < MULTI_PLACE_MIN_PLAYERS as usize {
        1
    } else {
        places
    }
}

/// Header echoed by admin HTMX requests for cookie-session CSRF verification.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// The message a player sees while entries are paused because of Bitcoin fees.
pub const ENTRIES_PAUSED: &str = "Entries are paused while Bitcoin network fees are high";

/// The message a player sees while the Arkade server is failing batch steps.
pub const ARKADE_UNAVAILABLE: &str =
    "Entries are paused while the Arkade network recovers; try again in a little while";

/// What a player whose paid ticket lapsed is told.
pub const LAPSED_ENTRY: &str =
    "Your earlier entry wasn't finished in time; its fee is being refunded";

/// The coordinator only settles what it owes: no competition, ticket or entry is taken.
pub const SETTLE_ONLY_PAUSED: &str = "Entries are paused";

/// The longest note an operator may keep with a settled winner.
pub const MAX_SETTLED_NOTE_CHARS: usize = 500;

/// Each paid place's share of the pot, in percent, first place first.
pub fn get_percentage_weights(num_winners: usize) -> Vec<u64> {
    match num_winners {
        1 => vec![100],
        2 => vec![70, 30],
        3 => vec![45, 35, 20],
        4 => vec![42, 30, 18, 10],
        5 => vec![40, 27, 16, 9, 8],
        _ => vec![100],
    }
}

/// What a competition's window holds, as NOAA Oracle attests it (2.5.0 and later).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowShape {
    /// 24 hours or more, any start: highs, lows and wind.
    FullDay,
    /// 12:00–24:00 UTC: every station's daytime high, and wind.
    Day,
    /// 00:00–12:00 UTC: every station's overnight low, and wind.
    Night,
}

impl WindowShape {
    pub const RULE: &'static str =
        "the window must be a full day (24 hours or more), or a day (12:00–24:00 UTC) or night (00:00–12:00 UTC) half";

    pub fn of(start: OffsetDateTime, end: OffsetDateTime) -> Option<Self> {
        let length = end - start;
        if length >= Duration::DAY {
            return Some(Self::FullDay);
        }
        let start = start.to_offset(time::UtcOffset::UTC);
        if length != Duration::hours(12)
            || start.minute() != 0
            || start.second() != 0
            || start.nanosecond() != 0
        {
            return None;
        }
        match start.hour() {
            12 => Some(Self::Day),
            0 => Some(Self::Night),
            _ => None,
        }
    }

    pub fn metrics(self) -> &'static [Metric] {
        match self {
            Self::FullDay => &Metric::DEFAULT,
            Self::Day => &[Metric::TempHigh, Metric::WindSpeed],
            Self::Night => &[Metric::TempLow, Metric::WindSpeed],
        }
    }

    /// Whether `start` and `end` align on 6-hour UTC synoptic boundaries (`00/06/12/18 UTC`).
    #[cfg(feature = "server")]
    fn is_six_hour_aligned(start: OffsetDateTime, end: OffsetDateTime) -> bool {
        let s = start.to_offset(time::UtcOffset::UTC);
        let e = end.to_offset(time::UtcOffset::UTC);
        let len = e - s;
        len >= Duration::hours(6)
            && len.whole_seconds() % (6 * 3600) == 0
            && s.hour().is_multiple_of(6)
            && s.minute() == 0
            && s.second() == 0
            && s.nanosecond() == 0
            && e.hour().is_multiple_of(6)
            && e.minute() == 0
            && e.second() == 0
            && e.nanosecond() == 0
    }

    /// Whether `[start, end)` is a `ClimateDay` window (exact 24-hour multiples starting at
    /// `06:00:00 UTC`), required for RCC-ACIS / NWS CLI measured snowfall (`snow_amt`).
    #[cfg(feature = "server")]
    fn is_climate_day(start: OffsetDateTime, end: OffsetDateTime) -> bool {
        let s = start.to_offset(time::UtcOffset::UTC);
        let e = end.to_offset(time::UtcOffset::UTC);
        let len = e - s;
        len >= Duration::DAY
            && len.whole_seconds() % 86_400 == 0
            && s.hour() == 6
            && s.minute() == 0
            && s.second() == 0
            && s.nanosecond() == 0
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FullDay => "Full day",
            Self::Day => "Day (12:00–24:00 UTC)",
            Self::Night => "Night (00:00–12:00 UTC)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TicketStatus {
    Created,   // Initial state
    Reserved,  // Payment request generated
    Paid,      // HODL invoice accepted
    Settled,   // HODL invoice settled
    Used,      // Entry created with this ticket
    Expired,   // Payment time window expired
    Cancelled, // Competition cancelled
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LapsedTicket {
    pub ticket_id: Uuid,
    pub competition_id: Uuid,
}

/// A player's paid tickets that have no entry, in competitions still taking entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnenteredTickets {
    /// Those the player can still enter, without paying again (see [`PaidTicket`]).
    pub paid: Vec<PaidTicket>,
    /// Those that lapsed, whose entry fees are refunded.
    pub lapsed: Vec<LapsedTicket>,
    /// In the single competition asked about, a lapsed ticket keeps the player from paying for
    /// another seat: it counts as their entry, and they have made as many as one player may.
    pub pay_refused: bool,
}

/// A ticket the player paid for and has not entered yet, while its competition takes entries and
/// until `finish_by`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaidTicket {
    pub ticket_id: Uuid,
    pub competition_id: Uuid,
    /// The id the entry key is derived from, as the payout authorization the player signed
    /// before paying names it.
    pub entry_id: Uuid,
    /// The entry key the ticket was paid with.
    pub ephemeral_pubkey: Option<String>,
    /// When the entry can no longer be finished: an hour after `entry_id` was made. The ticket
    /// is refunded after that.
    #[serde(with = "time::serde::rfc3339")]
    pub finish_by: OffsetDateTime,
}

/// An unpaid ticket a player holds in a queued competition, which its Pay button resumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpaidTicket {
    pub ticket_id: Uuid,
    pub competition_id: Uuid,
    /// When its invoice stops being payable; `None` until the invoice is made.
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub invoice_expires_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PayoutTermsQuote {
    pub enabled: bool,
    pub relative_locktime_block_delta: u16,
    pub max_fee_rate_sat_vb: u64,
    /// Buy-ins wait in Arkade escrows, refunded to the entry's Lightning Address if the pool never starts.
    pub arkade: bool,
}

/// A competition's funded escrows, and how many of their players have been refunded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundProgress {
    /// Paid tickets whose escrow is funded and not written off: the entry fees to return.
    pub escrowed: u64,
    pub refunded: u64,
    /// Funded escrows an operator wrote off: no longer owed, so not in `escrowed`.
    #[serde(default)]
    pub written_off: u64,
    /// Paid tickets without a funded escrow, whose held Lightning payment is the entry fee to
    /// return. Only the pages ask for these.
    #[serde(default)]
    pub held: u64,
    /// Of `held`, those whose invoice was cancelled, so the payment went back to its payer.
    #[serde(default)]
    pub released: u64,
    /// Of `held`, those whose invoice was settled: the fee was taken and can't be released.
    #[serde(default)]
    pub settled: u64,
    /// When the first escrow not refunded yet can be: its refund locktime. Nothing can be
    /// refunded before. Only the pages ask for it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub opens_at: Option<OffsetDateTime>,
}

impl RefundProgress {
    /// Every paid entry fee counted here: escrowed, written off, or held by Lightning.
    pub fn paid(&self) -> u64 {
        self.escrowed + self.written_off + self.held
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown Arkade refund state {0}")]
pub struct UnknownArkRefundState(pub String);

/// Where a funded escrow's refund has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArkRefundState {
    Minted,
    Submitting,
    Submitted,
    Paid,
    Settled,
}

impl ArkRefundState {
    pub fn as_str(self) -> &'static str {
        match self {
            ArkRefundState::Minted => "minted",
            ArkRefundState::Submitting => "submitting",
            ArkRefundState::Submitted => "submitted",
            ArkRefundState::Paid => "paid",
            ArkRefundState::Settled => "settled",
        }
    }
}

impl std::str::FromStr for ArkRefundState {
    type Err = UnknownArkRefundState;

    fn from_str(state: &str) -> Result<Self, Self::Err> {
        Ok(match state {
            "minted" => ArkRefundState::Minted,
            "submitting" => ArkRefundState::Submitting,
            "submitted" => ArkRefundState::Submitted,
            "paid" => ArkRefundState::Paid,
            "settled" => ArkRefundState::Settled,
            other => return Err(UnknownArkRefundState(other.to_owned())),
        })
    }
}

/// The Arkade batch that funded a competition's pool.
#[derive(Debug, Clone)]
pub struct ArkCommitment {
    pub batch_id: String,
    /// Consensus hex of the commitment transaction.
    pub commitment_tx: String,
    pub funding_vout: u32,
}

/// What one entry cost, all in, and its parts. `total_sats` is the "Entry fee" players see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryPayment {
    /// The stake, which goes into the pot.
    pub entry_fee_sats: u64,
    pub service_fee_sats: u64,
    pub network_fee_sats: u64,
    pub total_sats: u64,
    pub paid_at: Option<OffsetDateTime>,
}

/// An entry's latest payout: the one that settled or is on its way, or else the last that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerPayout {
    pub id: String,
    pub sats: u64,
    pub initiated_at: Option<OffsetDateTime>,
    pub state: PayoutState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayoutState {
    /// Sent, and not settled yet.
    Pending,
    Settled(Option<OffsetDateTime>),
    /// Failed; it can be tried again.
    Failed,
}

/// A ticket's funded Arkade escrow, and its refund once one began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEscrow {
    pub sats: u64,
    /// When its refund opens: the escrow's refund locktime. Only read for an escrow not
    /// refunded yet.
    pub opens_at: Option<OffsetDateTime>,
    /// A batch spent it into its competition's funding, so there is nothing left to refund.
    pub spent_into_pool: bool,
    /// An operator wrote its refund off: it can never finish, and support settles it instead.
    pub written_off: bool,
    pub refund: Option<EscrowRefund>,
    /// The escrow's VTXO, `txid:vout`. Only its owner is shown it.
    pub vtxo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscrowRefund {
    pub id: String,
    /// The hash of the player's invoice it pays.
    pub payment_hash: String,
    pub fee_sats: u64,
    pub state: ArkRefundState,
    pub updated_at: Option<OffsetDateTime>,
    /// The Arkade transaction that moved the escrow into the refund's swap, once submitted.
    pub ark_txid: Option<String>,
}

/// The output that funded a competition's contract: on-chain, so public.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractFunding {
    pub txid: String,
    pub vout: u32,
}

impl ContractFunding {
    /// From an outpoint as the competitions table stores it, `txid:vout`.
    pub fn parse(outpoint: &str) -> Option<Self> {
        let (txid, vout) = outpoint.split_once(':')?;
        Some(Self {
            txid: txid.to_owned(),
            vout: vout.parse().ok()?,
        })
    }

    pub fn outpoint(&self) -> String {
        format!("{}:{}", self.txid, self.vout)
    }
}

/// One of a player's entries, with its money.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub entry_id: String,
    pub competition_id: String,
    /// The window's start, as stored, for a competition that can't be shown.
    pub start_time: String,
    /// The ticket's payment hash.
    pub payment_hash: String,
    /// None while the ticket isn't paid.
    pub payment: Option<EntryPayment>,
    /// Its hold invoice settled: the payment was taken.
    pub lightning_settled: bool,
    /// Its hold invoice was cancelled, which returns the payment.
    pub lightning_released_at: Option<OffsetDateTime>,
    pub escrow: Option<LedgerEscrow>,
    pub payout: Option<LedgerPayout>,
    /// The output that funded the competition's contract, once its funding was broadcast.
    pub funding: Option<ContractFunding>,
}

/// What came back for an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Returned {
    /// Nothing yet: the competition hasn't started, or is live.
    InPlay,
    AwaitingResult,
    /// It finished, and no payout is recorded for the entry.
    NoPayout,
    Payout(LedgerPayout),
    Refund(Refund),
    /// Its escrow's refund was written off: it can never finish on its own.
    RefundWrittenOff,
    /// It didn't run, and no refund is recorded or on its way.
    NoRefund,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refund {
    pub kind: RefundKind,
    /// What the player gets back: all they paid for a released hold invoice, the escrow less the
    /// refund's Lightning fee once that is known.
    pub sats: u64,
    pub state: RefundState,
    /// The refund's id and the hash of the invoice it pays, for an escrow refund under way.
    pub id: Option<String>,
    pub payment_hash: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefundKind {
    /// The hold invoice is cancelled, so the payment never leaves the player's wallet.
    Lightning,
    /// The Arkade escrow is paid back to the player's Lightning Address.
    Escrow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefundState {
    /// Nothing can be refunded before the escrow's refund locktime.
    Locked(OffsetDateTime),
    Refunding,
    Refunded(Option<OffsetDateTime>),
}

/// The competition was called off, or never filled: entry fees are owed back.
fn did_not_run(phase: Phase) -> bool {
    matches!(phase, Phase::Unfilled | Phase::Cancelled | Phase::Failed)
}

impl LedgerEntry {
    /// What came back for the entry, in a competition in `phase` (none when it can't be read).
    pub fn returned(&self, phase: Option<Phase>, now: OffsetDateTime) -> Returned {
        if let Some(payout) = &self.payout {
            return Returned::Payout(payout.clone());
        }
        let dead = phase.is_some_and(did_not_run);
        if let Some(escrow) = self
            .escrow
            .as_ref()
            .filter(|escrow| !escrow.spent_into_pool)
        {
            let refunded = escrow.refund.as_ref().is_some_and(|refund| {
                matches!(refund.state, ArkRefundState::Paid | ArkRefundState::Settled)
            });
            if escrow.written_off && !refunded {
                return Returned::RefundWrittenOff;
            }
            if let Some(refund) = &escrow.refund {
                let state = match refund.state {
                    ArkRefundState::Paid | ArkRefundState::Settled => {
                        RefundState::Refunded(refund.updated_at)
                    }
                    _ => RefundState::Refunding,
                };
                return Returned::Refund(Refund {
                    kind: RefundKind::Escrow,
                    sats: escrow.sats.saturating_sub(refund.fee_sats),
                    state,
                    id: Some(refund.id.clone()),
                    payment_hash: Some(refund.payment_hash.clone()),
                });
            }
            if dead {
                let state = match escrow.opens_at {
                    Some(at) if at > now => RefundState::Locked(at),
                    _ => RefundState::Refunding,
                };
                return Returned::Refund(Refund {
                    kind: RefundKind::Escrow,
                    sats: escrow.sats,
                    state,
                    id: None,
                    payment_hash: None,
                });
            }
        }
        if let (Some(payment), Some(at)) = (&self.payment, self.lightning_released_at) {
            return Returned::Refund(
                self.lightning_refund(payment, RefundState::Refunded(Some(at))),
            );
        }
        match phase {
            Some(phase) if did_not_run(phase) => match &self.payment {
                Some(payment) if !self.lightning_settled && self.escrow.is_none() => {
                    Returned::Refund(self.lightning_refund(payment, RefundState::Refunding))
                }
                _ => Returned::NoRefund,
            },
            Some(Phase::AwaitingResult) => Returned::AwaitingResult,
            Some(Phase::Scored | Phase::Expired) => Returned::NoPayout,
            _ => Returned::InPlay,
        }
    }

    fn lightning_refund(&self, payment: &EntryPayment, state: RefundState) -> Refund {
        Refund {
            kind: RefundKind::Lightning,
            sats: payment.total_sats,
            state,
            id: None,
            payment_hash: Some(self.payment_hash.clone()),
        }
    }
}

/// A player's money over all their entries. Only what settled counts as received; what is on
/// its way is counted apart, so the net isn't misread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LedgerTotals {
    /// Paid entries.
    pub entries: usize,
    pub paid_sats: u64,
    /// Settled payouts.
    pub won_sats: u64,
    /// Settled refunds.
    pub refunded_sats: u64,
    /// Payouts sent and not settled yet.
    pub pending_payouts: usize,
    pub pending_payout_sats: u64,
    /// Refunds owed, locked or under way.
    pub pending_refunds: usize,
    pub pending_refund_sats: u64,
    /// When the first locked refund opens.
    pub locked_until: Option<OffsetDateTime>,
}

impl LedgerTotals {
    pub fn add(&mut self, entry: &LedgerEntry, returned: &Returned) {
        if let Some(payment) = &entry.payment {
            self.entries += 1;
            self.paid_sats += payment.total_sats;
        }
        match returned {
            Returned::Payout(payout) => match payout.state {
                PayoutState::Settled(_) => self.won_sats += payout.sats,
                PayoutState::Pending => {
                    self.pending_payouts += 1;
                    self.pending_payout_sats += payout.sats;
                }
                PayoutState::Failed => {}
            },
            Returned::Refund(refund) => match refund.state {
                RefundState::Refunded(_) => self.refunded_sats += refund.sats,
                RefundState::Locked(at) => {
                    self.pending_refunds += 1;
                    self.pending_refund_sats += refund.sats;
                    self.locked_until = Some(self.locked_until.map_or(at, |first| first.min(at)));
                }
                RefundState::Refunding => {
                    self.pending_refunds += 1;
                    self.pending_refund_sats += refund.sats;
                }
            },
            _ => {}
        }
    }

    pub fn received_sats(&self) -> u64 {
        self.won_sats + self.refunded_sats
    }

    /// Received less paid: above zero, the player is up.
    pub fn net_sats(&self) -> i64 {
        self.received_sats() as i64 - self.paid_sats as i64
    }

    pub fn pending_sats(&self) -> u64 {
        self.pending_payout_sats + self.pending_refund_sats
    }
}

/// A winning entry's payout.
#[derive(Debug, Clone)]
pub struct EligiblePayout {
    pub competition_id: Uuid,
    pub entry_id: Uuid,
    /// The payout job's status, or else where the payout stands: "On-chain
    /// settlement", "Queued automatically" or "Awaiting invoice".
    pub status: String,
    pub amount_sats: u64,
    /// The Lightning Address the entry authorized for automatic payout.
    pub automatic_lightning_address: Option<String>,
    /// The winner may still collect with an invoice instead.
    pub allow_invoice_fallback: bool,
    /// The entry's payout is held in the Keymeld escrow.
    pub escrow_enabled: bool,
}

/// A winner the coordinator owes, or owed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedWinner {
    pub entry_id: Uuid,
    pub competition_id: Uuid,
    /// The winner's share of the pot, in sats, before any sweep's fee.
    pub amount_sats: u64,
    /// When the coordinator found the winner's Lightning payout window closed with them unpaid.
    pub owed_since: String,
    /// The first block at which the coordinator's reclaim path on the winner's output opens.
    pub sweepable_at_height: Option<u32>,
    /// When an operator approved sweeping the winner's output to the coordinator's key.
    pub sweep_approved_at: Option<String>,
    /// When the coordinator broadcast that sweep.
    pub swept_at: Option<String>,
    /// When the winner's output was found spent by the winner's own claim, and in which
    /// transaction.
    pub claimed_on_chain_at: Option<String>,
    pub claim_txid: Option<String>,
    /// When an operator recorded paying the winner, and how.
    pub settled_at: Option<String>,
    pub settled_note: Option<String>,
}

impl OwedWinner {
    /// Whether the coordinator still owes the winner: no operator recorded paying them, and they
    /// did not claim their output on chain.
    pub fn is_owed(&self) -> bool {
        self.settled_at.is_none() && self.claimed_on_chain_at.is_none()
    }

    /// Where the winner's output stands, for the operator.
    pub fn output_status(&self) -> String {
        if let Some(at) = &self.claimed_on_chain_at {
            return format!(
                "Claimed on chain by the winner at {at}{}",
                self.claim_txid
                    .as_deref()
                    .map(|txid| format!(" in {txid}"))
                    .unwrap_or_default()
            );
        }
        if let Some(at) = &self.swept_at {
            return format!("Swept to the coordinator at {at}");
        }
        let from = self
            .sweepable_at_height
            .map(|height| format!(" from block {height}"))
            .unwrap_or_default();
        if self.sweep_approved_at.is_some() {
            format!("Sweep approved; it is broadcast{from}")
        } else {
            format!("Held: sweeping it needs an operator's approval (possible{from})")
        }
    }
}

/// What the metrics report about owed winners.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OwedWinnerCounts {
    /// Winners still owed.
    pub owed: i64,
    /// What they are owed, in sats.
    pub owed_sats: i64,
    /// Owed winners whose output is not swept and whose sweep no operator has approved.
    pub sweeps_held: i64,
}

/// A station + metric pair that lacked a forecast or observation while settlement was blocked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompletePair {
    pub station: String,
    pub metric: String,
    pub no_forecast: bool,
    pub no_observation: bool,
}

/// One pre-attestation post-window change in an oracle reading (backfill or reviewed correction).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadingRevision {
    pub station: String,
    pub metric: String,
    pub prev_baseline: Option<f64>,
    pub new_baseline: Option<f64>,
    pub prev_observed: Option<f64>,
    pub new_observed: Option<f64>,
    pub recorded_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatorPayoutProgress {
    pub paid: usize,
    pub expected: usize,
}

impl OperatorPayoutProgress {
    pub fn all_paid(self) -> bool {
        self.expected > 0 && self.paid == self.expected
    }
}

/// The outbox's records of one kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryKindCount {
    /// `wallet`, `entry` or `competition`.
    pub kind: String,
    /// Records not retired: kept on the relays.
    pub live: i64,
    /// Live records whose money is settled, waiting out the grace period.
    pub settled: i64,
    /// Records retired by a deletion.
    pub retired: i64,
}

/// One configured relay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayStatus {
    pub url: String,
    /// Live records this relay has not taken: everything, for a relay just added.
    pub missing: i64,
}

/// Where the recovery records stand, as `coordinator admin recovery status` shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStatus {
    /// Recovery records are on (`[recovery].enabled`). Nothing else is filled in while off.
    pub enabled: bool,
    pub coordinator_pubkey: String,
    pub network: String,
    pub relays: Vec<RelayStatus>,
    /// Events not yet taken by every relay: records' versions and deletions.
    pub outbox_depth: i64,
    /// Records by kind: live, settled and waiting out the grace period, and retired.
    pub records: Vec<RecoveryKindCount>,
}

/// What a republish queued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepublishReport {
    /// The relays the records go to again.
    pub relays: Vec<String>,
    /// Live records queued.
    pub queued: u64,
    /// About how many seconds until the last of them is offered.
    pub seconds: i64,
}

/// One relay a player chose for their recovery records, with its last test or delivery outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerRecoveryRelay {
    pub url: String,
    pub created_at: i64,
    pub last_accepted_at: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryRecordSummary {
    pub has_entries: bool,
    pub latest_record_at: Option<i64>,
    pub latest_contract_at: Option<i64>,
}

/// Unless a competition says otherwise, each player enters it once.
#[cfg(feature = "server")]
pub const ONE_ENTRY_PER_PLAYER: u32 = 1;

#[cfg(feature = "server")]
fn one_entry_per_player() -> u32 {
    ONE_ENTRY_PER_PLAYER
}

#[cfg(feature = "server")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateEvent {
    /// Client needs to provide a valid Uuidv7
    pub id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    /// Time at which the attestation will be added to the event, needs to be after the end observation date
    pub signing_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    /// Time when the weather observations start, all entries must be made before this time, must be before the end observation date
    pub start_observation_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    /// Time when the weather observations ends, must be before the signing date
    pub end_observation_date: OffsetDateTime,
    /// NOAA observation stations used in this event
    pub locations: Vec<String>,
    /// How many picks each entry makes: 1 to the location count times the metrics the window
    /// scores (three for a full day: high, low and wind; two for a day or night half).
    pub number_of_values_per_entry: usize,
    /// The number of ranks that can win, 1st -> 40%, 2nd -> 35%, 3rd -> 25% (something like that from the prize pool)
    pub number_of_places_win: usize,
    /// Total number of allowed entries into the event
    pub total_allowed_entries: usize,
    /// Total sats required per entry for ticket
    pub entry_fee: usize,
    /// The coordinator's fee on each entry, added to the ticket price and not
    /// part of the pool. Stored in basis points; see [`crate::coordinator_fee::CoordinatorFee`].
    #[serde(flatten)]
    pub coordinator_fee: crate::coordinator_fee::CoordinatorFee,
    /// Total sats in competition pool to be won
    pub total_competition_pool: usize,
    /// Relative locktime block delta for this competition.
    /// Controls how many blocks to wait between outcome and delta transactions.
    /// If not set, uses the coordinator-level default from config.
    #[serde(default)]
    pub relative_locktime_block_delta: Option<u16>,
    /// Ask the oracle to keep the event off its public events list, as for the test
    /// competitions synth runs. It stays reachable by id. Defaults to false; oracles before
    /// 2.3.0 ignore it.
    #[serde(default)]
    pub unlisted: bool,
    /// How the oracle scores picks. New competitions use `lines` unless they ask for `fixed`;
    /// competitions stored before lines have none and were created with `fixed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_rules: Option<crate::oracle::ScoringRules>,
    /// The oracle metric ids the competition scores, set from its window when it is created
    /// (see [`WindowShape`]). Competitions stored before have none and score all three.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_fields: Option<Vec<String>>,
    /// How many entries one player (one Nostr key) may make. Competitions stored before this
    /// rule, and any that don't set it, allow one.
    #[serde(default = "one_entry_per_player")]
    pub max_entries_per_player: u32,
    /// The dlctix options the competition's contract is built with: outcome-bound splits and
    /// P2A anchors for competitions created since dlctix 0.2.0 (`ContractOptions::NEW`).
    /// Competitions stored before have none and build their contracts as dlctix 0.1.0 did; see
    /// [`Self::contract_options`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_options: Option<coordinator_escrow::contract_options::ContractOptions>,
    /// Multi-round schedule and elimination settings when `scoring_rules` is `streak`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak: Option<crate::oracle::StreakConfig>,
}

#[cfg(feature = "server")]
impl CreateEvent {
    /// The options the competition's contract is built with: none for a competition stored
    /// before contract options existed.
    pub fn contract_options(&self) -> coordinator_escrow::contract_options::ContractOptions {
        self.contract_options
            .unwrap_or(coordinator_escrow::contract_options::ContractOptions::LEGACY)
    }

    /// The rules the oracle scores this competition's picks with.
    pub fn scoring_rules(&self) -> crate::oracle::ScoringRules {
        self.scoring_rules.unwrap_or_default()
    }

    /// The shape of the observation window, or `None` for one NOAA Oracle cannot attest.
    pub fn window_shape(&self) -> Option<WindowShape> {
        if let Some(streak) = self.streak {
            let round1_end =
                self.start_observation_date + Duration::seconds(streak.round_interval_secs as i64);
            let round1_start =
                round1_end - Duration::seconds(streak.observation_window_secs as i64);
            return WindowShape::of(round1_start, round1_end);
        }
        WindowShape::of(self.start_observation_date, self.end_observation_date)
    }

    /// The metrics the competition scores, in [`Metric::ALL`] order.
    pub fn metrics(&self) -> Vec<Metric> {
        match &self.scoring_fields {
            Some(fields) => Metric::ALL
                .into_iter()
                .filter(|metric| fields.iter().any(|field| field == metric.id()))
                .collect(),
            None => Metric::DEFAULT.to_vec(),
        }
    }

    /// Checks the window is one the oracle attests and records or validates the metrics it holds.
    /// Called when a competition is created.
    pub fn fix_window_metrics(&mut self) -> Result<WindowShape, &'static str> {
        let shape = self.window_shape().ok_or(WindowShape::RULE)?;
        let requested = match self.scoring_fields.as_deref() {
            None | Some([]) => {
                self.scoring_fields = Some(
                    shape
                        .metrics()
                        .iter()
                        .map(|metric| metric.id().to_owned())
                        .collect(),
                );
                return Ok(shape);
            }
            Some(fields) => fields,
        };

        let mut parsed = Vec::with_capacity(requested.len());
        for field in requested {
            let metric = Metric::from_id(field)
                .ok_or("scoring_fields contains an unsupported weather metric")?;
            if !parsed.contains(&metric) {
                parsed.push(metric);
            }
        }
        if parsed.is_empty() {
            return Err("scoring_fields must include at least one weather metric");
        }
        // Canonicalize in Metric::ALL order.
        let canonical: Vec<Metric> = Metric::ALL
            .into_iter()
            .filter(|metric| parsed.contains(metric))
            .collect();

        for &metric in &canonical {
            match (shape, metric) {
                (WindowShape::Day, Metric::TempLow) => {
                    return Err("temp_low cannot be scored in a daytime (12:00–24:00 UTC) window");
                }
                (WindowShape::Night, Metric::TempHigh) => {
                    return Err(
                        "temp_high cannot be scored in a nighttime (00:00–12:00 UTC) window",
                    );
                }
                _ => {}
            }
        }

        let has_precip_or_snow = canonical.iter().any(|m| m.is_precip_or_snow());
        if has_precip_or_snow {
            let rules = self
                .scoring_rules
                .unwrap_or(crate::oracle::ScoringRules::Fixed);
            if rules.is_streak() && canonical.contains(&Metric::PrecipPhase) {
                return Err(
                    "precip_phase is categorical and cannot be used with Streak scoring rules",
                );
            }
            let (check_start, check_end) = match self.streak {
                Some(streak) => (
                    self.start_observation_date,
                    self.start_observation_date
                        + Duration::seconds(streak.observation_window_secs as i64),
                ),
                None => (self.start_observation_date, self.end_observation_date),
            };
            if canonical.iter().any(|m| {
                matches!(
                    m,
                    Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt | Metric::PrecipPhase
                )
            }) {
                let interval_ok = self
                    .streak
                    .is_none_or(|streak| streak.round_interval_secs % (6 * 3600) == 0);
                if !WindowShape::is_six_hour_aligned(check_start, check_end) || !interval_ok {
                    return Err(
                        "precipitation and phase metrics require 6-hour-aligned UTC boundaries (00/06/12/18 UTC)",
                    );
                }
                if self.signing_date < self.end_observation_date + Duration::hours(2) {
                    return Err(
                        "precipitation and phase metrics require signing_date at least 2 hours after window end",
                    );
                }
            }
            if canonical.contains(&Metric::SnowAmt) {
                let interval_ok = self
                    .streak
                    .is_none_or(|streak| streak.round_interval_secs % 86_400 == 0);
                if !WindowShape::is_climate_day(check_start, check_end) || !interval_ok {
                    return Err(
                        "snow_amt requires a ClimateDay window (24-hour multiples starting at 06:00 UTC)",
                    );
                }
                if self.signing_date < self.end_observation_date + Duration::hours(6) {
                    return Err(
                        "snow_amt requires signing_date at least 6 hours after window end (12:00 UTC)",
                    );
                }
            }
        }

        self.scoring_fields = Some(
            canonical
                .iter()
                .map(|metric| metric.id().to_owned())
                .collect(),
        );
        Ok(shape)
    }

    fn supports_adjusted_showdown(&self) -> bool {
        self.locations.len() == 5
            && (3..=6).contains(&self.metrics().len())
            && self.number_of_values_per_entry == 9
    }

    /// Select the announced outage policy during creation of eligible competitions.
    pub fn select_new_showdown_rules(&mut self) {
        use crate::oracle::ScoringRules;
        if self.scoring_rules == Some(ScoringRules::Showdown) && self.supports_adjusted_showdown() {
            self.scoring_rules = Some(ScoringRules::ShowdownAdjusted);
        }
    }

    /// Mirror NOAA Oracle 2.0's event bounds before allocating tickets, signer
    /// subsets, or funds. The coordinator uses NOAA's three default weather metrics.
    pub fn validate_oracle_settings(&self) -> Result<(), &'static str> {
        if self.scoring_rules == Some(crate::oracle::ScoringRules::ShowdownAdjusted)
            && !self.supports_adjusted_showdown()
        {
            return Err(
                "adjusted Showdown requires five stations, three to six metrics, and nine picks per entry",
            );
        }
        if self.id.get_version_num() != 7 {
            return Err("event id must be a UUIDv7");
        }
        if self.start_observation_date >= self.end_observation_date
            || self.end_observation_date > self.signing_date
        {
            return Err(
                "observation start must precede its end, and the end must not follow signing",
            );
        }
        if self
            .signing_date
            .checked_add(Duration::DAY)
            .and_then(|expiry| u32::try_from(expiry.unix_timestamp()).ok())
            .is_none()
        {
            return Err("signing date is outside the oracle's DLC expiry range");
        }
        let entries = self.total_allowed_entries;
        let places = self.number_of_places_win;
        if !(2..=25).contains(&entries) {
            return Err("total_allowed_entries must be between 2 and 25");
        }
        // One place for up to 25 entries, or two for up to 20: the shapes the game offers.
        if places >= entries || !coordinator_escrow::capacity::supported_shape(entries, places) {
            return Err(
                "a competition pays one winning place, or two winning places with at most 20 \
                 entries, and fewer places than entries",
            );
        }
        if !(1..=50).contains(&self.locations.len()) {
            return Err("an event must contain between 1 and 50 locations");
        }
        if self.max_entries_per_player == 0 {
            return Err("max_entries_per_player must be at least 1");
        }
        let mut distinct = std::collections::HashSet::new();
        for location in &self.locations {
            if location.is_empty()
                || location.len() > 16
                || !location
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            {
                return Err(
                    "station IDs must contain 1–16 ASCII letters, digits, hyphens, or underscores",
                );
            }
            if !distinct.insert(location) {
                return Err("event locations must be distinct");
            }
        }
        if !(1..=self.locations.len() * self.metrics().len())
            .contains(&self.number_of_values_per_entry)
        {
            return Err(
                "number_of_values_per_entry must be between 1 and the location count times the metrics scored",
            );
        }
        if self.scoring_rules().is_streak() {
            let Some(streak) = self.streak else {
                return Err("streak scoring rules require a streak configuration");
            };
            if !(2..=52).contains(&streak.total_rounds) {
                return Err("streak total_rounds must be between 2 and 52");
            }
            if !(43_200..=1_209_600).contains(&streak.round_interval_secs) {
                return Err("streak round_interval_secs must be between 12 hours and 14 days");
            }
            if streak.observation_window_secs == 0
                || streak.observation_window_secs > streak.round_interval_secs
            {
                return Err(
                    "streak observation_window_secs must be positive and no longer than round_interval_secs",
                );
            }
            if streak.strikes_allowed > 3 {
                return Err("streak strikes_allowed must be at most 3");
            }
            let expected = i64::from(streak.total_rounds)
                .checked_mul(i64::try_from(streak.round_interval_secs).unwrap_or(i64::MAX));
            if expected
                != Some((self.end_observation_date - self.start_observation_date).whole_seconds())
            {
                return Err(
                    "streak end_observation_date - start_observation_date must equal total_rounds * round_interval_secs",
                );
            }
            if self.number_of_values_per_entry != 1 {
                return Err("streak competitions must have number_of_values_per_entry = 1");
            }
        } else if self.streak.is_some() {
            return Err("streak configuration is only valid with streak scoring rules");
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "keymeld"))]
mod tests {
    use super::*;

    #[test]
    fn pool_constants_and_places_match_coordinator_escrow() {
        assert_eq!(
            MAX_POOL_PLAYERS,
            coordinator_escrow::pools::MAX_POOL_PLAYERS as u64
        );
        assert_eq!(
            MULTI_PLACE_MIN_PLAYERS,
            coordinator_escrow::queued::MULTI_PLACE_MIN_PLAYERS
        );
        for players in 0..=25 {
            for places in 1..=3 {
                assert_eq!(
                    pool_places(places, players),
                    coordinator_escrow::queued::pool_places(places, players)
                );
            }
        }
    }
}
