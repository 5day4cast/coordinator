pub mod admin_funds;
pub mod admin_payments;
pub mod admin_scorecard;
pub mod admin_stats;
pub mod admin_ux;
pub mod admin_wallet;
mod admission;
#[cfg(test)]
mod admission_tests;
mod ark_kickoff;
mod ark_refund;
pub mod oracle_snapshots;
pub use ark_refund::{RefusedWriteOff, TicketRefund, WriteOffReport, WriteOffTarget};
mod ark_store;
#[cfg(test)]
mod ark_tests;
mod arkade_health;
pub use arkade_health::{arkade_unavailable, ArkadeHealth, DEFAULT_ARKADE_OUTAGE_SECS};
mod automatic_store;
mod coordinator;
mod coordinator_fee;
mod eligible_payouts;
mod lease_store;
mod names;
pub use names::{competition_name, COMPETITION_NAME_LENGTH};
mod ledger;
mod list_api;
#[cfg(test)]
mod list_store_tests;
mod metrics_store;
pub use list_api::ListPage;
mod operator_payouts;
mod payout;
#[cfg(test)]
mod queue_details_tests;
mod queued;
#[cfg(test)]
mod queued_admission_tests;
mod queued_store;
#[cfg(test)]
mod queued_tests;
mod recovery_store;
mod reported;
mod runners;
pub mod states;
mod store;
mod ticket_preimage;
pub use ticket_preimage::{TicketCipher, TicketPreimageError, TICKET_PREIMAGE_BATCH};
mod ticket_registration;
use crate::infra::{
    db::{
        parse_optional_blob_json, parse_optional_datetime, parse_optional_sqlite_datetime,
        parse_required_blob_json, parse_required_datetime,
    },
    oracle::{AddEventEntry, ScoringRules, StreakConfig, WeatherChoices},
};
use anyhow::anyhow;
pub use ark_kickoff::*;
pub use ark_store::*;
pub use automatic_store::*;
pub use coordinator::*;
pub use coordinator_escrow::contract_options::ContractOptions;
pub use coordinator_fee::*;
use dlctix::{
    bitcoin::{hex::DisplayHex, OutPoint, Transaction},
    hashlock,
    musig2::{AggNonce, PartialSignature, PubNonce},
    secp::MaybeScalar,
    ContractParameters, EventLockingConditions, Outcome, SigMap, SignedContract,
};
pub use eligible_payouts::*;
use keymeld_sdk::types::{RegistrationContext, SignedSessionManifest};
pub use lease_store::*;
pub use ledger::*;
use log::{debug, error};
pub use metrics_store::*;
pub use operator_payouts::OperatorPayoutProgress;
pub use payout::*;
pub use queued::{
    CompetitionKind, CreateQueuedCompetition, PoolSummary, QueueSummary, UnpaidTicket,
    DEFAULT_MAX_ENTRIES, DEFAULT_MIN_PLAYERS,
};
pub use queued_store::{PoolRecord, QueueDetails, QueueSettings};
pub use recovery_store::*;
pub(crate) use reported::Reported;
pub use runners::*;
use serde::{Deserialize, Serialize};
use sqlx::{sqlite::SqliteRow, FromRow, Row};
use std::fmt;
pub use store::*;
pub use ticket_registration::*;
use time::{Duration, OffsetDateTime};

use crate::domain::leaderboard::Metric;
use uuid::Uuid;

use super::Error;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddEntry {
    /// Client needs to provide a valid Uuidv7
    pub id: Uuid,
    /// ID that matches a ticket in this competition that the user paid
    pub ticket_id: Uuid,
    pub ephemeral_pubkey: String,
    /// A hash used for unlocking the split TX output early. To allow winning
    /// players to receive off-chain payouts, they must provide this `payout_hash`,
    /// for which they know the preimage. By selling the preimage to the market maker,
    /// they allow the market maker to reclaim the on-chain funds. Expects the hash in hex.
    pub payout_hash: String,
    pub event_id: Uuid,
    pub expected_observations: Vec<WeatherChoices>,
    /// Required 2× Captain pick under `showdown` scoring rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain: Option<crate::infra::oracle::CaptainPick>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening_pick: Option<crate::infra::oracle::OpeningPick>,
    /// User's ephemeral private key encrypted to the keymeld enclave's public key.
    /// Required for authorized server-side registration when Keymeld is enabled.
    #[serde(default)]
    pub encrypted_keymeld_private_key: Option<String>,
    /// User's auth public key derived from their ephemeral private key for keymeld session auth.
    /// This is computed client-side as: derive_session_auth_pubkey(session_id)
    /// Required when encrypted_keymeld_private_key is provided.
    #[serde(default)]
    pub keymeld_auth_pubkey: Option<String>,
    /// Exact context bound to the participant possession proof.
    #[serde(default)]
    pub keymeld_registration_context: Option<RegistrationContext>,
    /// Fresh participant-signed generic escrow consent, private to the application.
    #[serde(default)]
    pub keymeld_escrow_policy: Option<coordinator_escrow::escrow::SignedEscrowPolicy>,
}

pub enum EntryStatus {
    Paid,
    Signed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPayout {
    /// Client needs to provide a valid Uuidv7
    pub id: Uuid,
    pub entry_id: Uuid,
    pub payout_status: PayoutStatus,
    // User provide invoice to pay out user via lightning
    pub payout_payment_request: String,
    //  Amount paid out to user in sats via lightning
    pub payout_amount_sats: u64,
    /// Preimage returned by the settled payment: proof the invoice was paid.
    pub payment_preimage: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    /// Time at which the payout initiated to the user
    pub initiated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    /// Time at which the payout completed
    pub succeed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    /// Time at which the payout failed
    pub failed_at: Option<OffsetDateTime>,
    /// Why the payout failed
    pub error: Option<PayoutError>,
}

impl FromRow<'_, SqliteRow> for EntryPayout {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let succeed_at: Option<OffsetDateTime> = parse_optional_datetime(row, "succeed_at")?;
        let failed_at: Option<OffsetDateTime> = parse_optional_datetime(row, "failed_at")?;

        let payout_status = if succeed_at.is_some() {
            PayoutStatus::Succeeded
        } else if failed_at.is_some() {
            PayoutStatus::Failed
        } else {
            PayoutStatus::Pending
        };

        Ok(EntryPayout {
            id: Uuid::parse_str(&row.get::<String, _>("id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "id".to_string(),
                    source: Box::new(e),
                }
            })?,
            entry_id: Uuid::parse_str(&row.get::<String, _>("entry_id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "entry_id".to_string(),
                    source: Box::new(e),
                }
            })?,
            payout_status,
            payout_payment_request: row.try_get("payout_payment_request")?,
            payout_amount_sats: parse_required_u64(row, "payout_amount_sats")?,
            payment_preimage: row.try_get("payment_preimage")?,
            initiated_at: parse_required_datetime(row, "initiated_at")?,
            succeed_at,
            failed_at,
            error: parse_optional_blob_json(row, "error")?.unwrap_or_default(),
        })
    }
}

#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayoutStatus {
    Pending,
    Succeeded,
    Failed,
}

#[derive(thiserror::Error, Debug, Serialize, Clone, Deserialize)]
pub enum PayoutError {
    #[error("Failed to pay out user: {0}")]
    FailedToPayOut(String),
}

/// `Debug` omits the sold payout secrets and they are never serialized: the
/// browser re-derives them, and no client needs them back.
#[derive(Clone, Serialize, Deserialize)]
pub struct UserEntry {
    pub id: Uuid,
    /// The id used by the oracle to assoicate the event with this entry
    pub event_id: Uuid,
    /// The id used for the ticket the user needs to have paid for entry to be valid
    pub ticket_id: Uuid,
    /// The user's nostr pubkey
    pub pubkey: String,
    /// Pubkey created for this entry for the user
    pub ephemeral_pubkey: String,
    /// A hash used for unlocking the split TX output early. To allow winning
    /// players to receive off-chain payouts, they must provide this `payout_hash`,
    /// for which they know the preimage. By selling the preimage to the market maker,
    /// they allow the market maker to reclaim the on-chain funds. Expects the hash in hex.
    pub payout_hash: String,
    /// User's entry submission data (should be able to update until all entries have been collected)
    pub entry_submission: AddEventEntry,
    /// Sold to the coordinator at payout, plaintext; used to sign the reclaim.
    #[serde(default, skip_serializing)]
    pub ephemeral_privatekey: Option<String>,
    /// Sold to the coordinator at payout, plaintext; opens the payout hash.
    #[serde(default, skip_serializing)]
    pub payout_preimage: Option<String>,
    /// User's ephemeral private key encrypted to the keymeld enclave's public key.
    /// Used for server-side keymeld registration.
    pub encrypted_keymeld_private_key: Option<String>,
    /// User's auth public key for keymeld session authentication.
    /// Derived client-side from their ephemeral private key.
    pub keymeld_auth_pubkey: Option<String>,
    /// Exact context bound to the participant possession proof.
    #[serde(default)]
    pub keymeld_registration_context: Option<RegistrationContext>,
    /// Fresh participant-signed generic escrow consent, private to the application.
    #[serde(default, skip_serializing)]
    pub keymeld_escrow_policy: Option<coordinator_escrow::escrow::SignedEscrowPolicy>,
    pub public_nonces: Option<SigMap<PubNonce>>,
    /// User signed funding psbt
    pub funding_psbt_base64: Option<String>,
    pub partial_signatures: Option<SigMap<PartialSignature>>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub signed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub paid_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub sellback_broadcasted_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub reclaimed_broadcasted_at: Option<OffsetDateTime>,
    /// When the coordinator left this entry's split output on chain because sweeping it would
    /// leave less than the dust limit. Settlement treats the output as handled.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub sweep_uneconomic_at: Option<OffsetDateTime>,
    /// When the coordinator found this entry's split output spent by a transaction it has no
    /// record of making: the winner's own claim, or the coordinator's own sweep whose record was
    /// lost. Settlement treats the output as handled instead of retrying a sweep that can never
    /// confirm.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub split_output_spent_at: Option<OffsetDateTime>,
    // If we have any pending/completed paid out lightning payments, this should be their latest one
    #[serde(with = "time::serde::rfc3339::option")]
    pub paid_out_at: Option<OffsetDateTime>,
    pub payout_ln_invoice: Option<String>,
}

impl std::fmt::Debug for UserEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserEntry")
            .field("id", &self.id)
            .field("event_id", &self.event_id)
            .field("ticket_id", &self.ticket_id)
            .field("pubkey", &self.pubkey)
            .field("ephemeral_pubkey", &self.ephemeral_pubkey)
            .field("payout_hash", &self.payout_hash)
            .field("signed_at", &self.signed_at)
            .field("paid_at", &self.paid_at)
            .field("paid_out_at", &self.paid_out_at)
            .finish_non_exhaustive()
    }
}

impl FromRow<'_, SqliteRow> for UserEntry {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(UserEntry {
            id: Uuid::parse_str(&row.get::<String, _>("id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "id".to_string(),
                    source: Box::new(e),
                }
            })?,
            event_id: Uuid::parse_str(&row.get::<String, _>("event_id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "event_id".to_string(),
                    source: Box::new(e),
                }
            })?,
            ticket_id: Uuid::parse_str(&row.get::<String, _>("ticket_id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "ticket_id".to_string(),
                    source: Box::new(e),
                }
            })?,
            pubkey: row.get("pubkey"),
            ephemeral_pubkey: row.get("ephemeral_pubkey"),
            payout_hash: row.get("payout_hash"),
            entry_submission: parse_required_blob_json(row, "entry_submission")?,
            ephemeral_privatekey: row.get("ephemeral_privatekey"),
            payout_preimage: row.get("payout_preimage"),
            encrypted_keymeld_private_key: row.get("encrypted_keymeld_private_key"),
            keymeld_auth_pubkey: row.get("keymeld_auth_pubkey"),
            keymeld_registration_context: row
                .try_get::<Option<String>, _>("keymeld_registration_context")?
                .map(|json| {
                    serde_json::from_str(&json).map_err(|error| sqlx::Error::ColumnDecode {
                        index: "keymeld_registration_context".into(),
                        source: Box::new(error),
                    })
                })
                .transpose()?,
            keymeld_escrow_policy: row
                .try_get::<Option<String>, _>("keymeld_escrow_policy")?
                .map(|json| {
                    serde_json::from_str(&json).map_err(|error| sqlx::Error::ColumnDecode {
                        index: "keymeld_escrow_policy".into(),
                        source: Box::new(error),
                    })
                })
                .transpose()?,
            public_nonces: parse_optional_blob_json(row, "public_nonces")?,
            funding_psbt_base64: row.get("funding_psbt_base64"),
            partial_signatures: parse_optional_blob_json(row, "partial_signatures")?,
            signed_at: parse_optional_sqlite_datetime(row, "signed_at")?,
            paid_at: parse_optional_sqlite_datetime(row, "paid_at")?,
            sellback_broadcasted_at: parse_optional_datetime(row, "sellback_broadcasted_at")?,
            reclaimed_broadcasted_at: parse_optional_datetime(row, "reclaimed_broadcasted_at")?,
            sweep_uneconomic_at: parse_optional_datetime(row, "sweep_uneconomic_at")?,
            split_output_spent_at: parse_optional_datetime(row, "split_output_spent_at")?,
            paid_out_at: parse_optional_datetime(row, "paid_out_at")?,
            payout_ln_invoice: row.get("payout_ln_invoice"),
        })
    }
}

/// Lightweight view of a user's entry joined with competition dates.
/// Used for the entries list page to avoid fetching full Competition objects.
#[derive(Debug, Clone)]
pub struct UserEntryView {
    pub entry_id: String,
    pub competition_id: String,
    pub start_time: String,
    pub end_time: String,
    pub status: String,
}

impl FromRow<'_, SqliteRow> for UserEntryView {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        let signed_at: Option<String> = row.get("signed_at");
        let paid_at: Option<String> = row.get("paid_at");
        let paid_out_at: Option<String> = row.get("paid_out_at");

        let status = if paid_out_at.is_some() {
            "Paid Out"
        } else if paid_at.is_some() {
            "Entry Paid"
        } else if signed_at.is_some() {
            "Signed"
        } else {
            "Pending"
        }
        .to_string();

        Ok(UserEntryView {
            entry_id: row.get("entry_id"),
            competition_id: row.get("competition_id"),
            start_time: row
                .get::<Option<String>, _>("start_time")
                .unwrap_or_default(),
            end_time: row.get::<Option<String>, _>("end_time").unwrap_or_default(),
            status,
        })
    }
}

impl AddEntry {
    fn into_user_entry(self, pubkey: String) -> UserEntry {
        let entry_submission = self.clone().into();
        UserEntry {
            id: self.id,
            event_id: self.event_id,
            ticket_id: self.ticket_id,
            pubkey,
            ephemeral_pubkey: self.ephemeral_pubkey,
            payout_hash: self.payout_hash,
            entry_submission,
            signed_at: None,
            funding_psbt_base64: None,
            partial_signatures: None,
            public_nonces: None,
            ephemeral_privatekey: None,
            payout_preimage: None,
            encrypted_keymeld_private_key: self.encrypted_keymeld_private_key,
            keymeld_auth_pubkey: self.keymeld_auth_pubkey,
            keymeld_registration_context: self.keymeld_registration_context,
            keymeld_escrow_policy: self.keymeld_escrow_policy,
            paid_at: None,
            sellback_broadcasted_at: None,
            reclaimed_broadcasted_at: None,
            sweep_uneconomic_at: None,
            split_output_spent_at: None,
            paid_out_at: None,
            payout_ln_invoice: None,
        }
    }
}

/// Not `Clone`/`Serialize`, and `Debug` is redacted: the body carries the
/// entry's private key and payout preimage.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayoutInfo {
    pub ticket_id: Uuid,
    /// We are providing the payout preimage & ephemeral private key before being paid,
    /// At this point we are trusting that the coordinator will not sweep our funds
    /// prior to paying us out via the ln invoice (the funds are still controlled by us,
    /// but now we're also giving access to the coordinator). If the coordinator is
    /// malicious we would need to broadcast the split transaction before them to get paid.
    ///
    /// Key point: The coordinator DOES NOT have unilateral control over the funds
    /// (since we can still broadcast the split transaction before them)
    ///
    /// The coordinator is incentivized to wait until all users have paid out as their reclaim/closing
    /// transaction becomes much cheaper. In a perfect world we would encrypt this preimage & ephemeral private key
    /// via AES with the ln_invoice's preimage and add a zkproof to allow the coordinator to
    /// validate the data before paying the invoice. We are skipping that here for simplicity
    /// and leaning on the incentives of the coordinator to run a fair game and not steal the funds.
    /// This allows us to support far more payment methods for playing in the game and seems "good enough".
    /// If we find in actual practice that this is not the case, we can implement the more secure solution.
    pub payout_preimage: String,
    pub ephemeral_private_key: String,
    pub ln_invoice: String,
}

impl std::fmt::Debug for PayoutInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PayoutInfo")
            .field("ticket_id", &self.ticket_id)
            .field("ln_invoice", &self.ln_invoice)
            .finish_non_exhaustive()
    }
}

/// One-click payout body: the entry's key and payout preimage, paid to the
/// account's Lightning Address. The same trust as `PayoutInfo`, minus the
/// invoice, which the coordinator fetches from the address itself.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PayoutClaimInfo {
    pub ticket_id: Uuid,
    pub payout_preimage: String,
    pub ephemeral_private_key: String,
}

impl std::fmt::Debug for PayoutClaimInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PayoutClaimInfo")
            .field("ticket_id", &self.ticket_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PayoutClaimReceipt {
    pub payout_id: Uuid,
    pub lightning_address: String,
    pub amount_sats: u64,
}

/// `Debug` omits the preimage; `Ticket` is never serialized to clients.
#[derive(Clone)]
pub struct Ticket {
    pub id: Uuid,
    pub competition_id: Uuid,
    pub entry_id: Option<Uuid>,
    /// The `encrypted_preimage` column: empty once the preimage is sealed, else the preimage as
    /// plaintext hex, despite the column's name. Read the preimage with `Ticket::preimage`, never
    /// from here.
    /// It settles the ticket's HODL invoice, so it must not reach logs or responses.
    pub legacy_preimage_hex: String,
    /// The preimage sealed with the coordinator's ticket key; see `ticket_preimage.rs`.
    pub preimage_ciphertext: Option<Vec<u8>>,
    pub hash: String,
    pub payment_request: Option<String>,
    pub invoice_expires_at: Option<OffsetDateTime>,
    pub expiry: OffsetDateTime,
    /// Pubkey created for this entry for the user
    pub ephemeral_pubkey: Option<String>,
    pub reserved_by: Option<String>,
    pub reserved_at: Option<OffsetDateTime>,
    pub paid_at: Option<OffsetDateTime>,
    pub settled_at: Option<OffsetDateTime>,
    pub escrow_transaction: Option<String>, // Hex-encoded escrow transaction
}

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket")
            .field("id", &self.id)
            .field("competition_id", &self.competition_id)
            .field("entry_id", &self.entry_id)
            .field("hash", &self.hash)
            .field("reserved_by", &self.reserved_by)
            .field("reserved_at", &self.reserved_at)
            .field("paid_at", &self.paid_at)
            .field("settled_at", &self.settled_at)
            .finish_non_exhaustive()
    }
}

impl FromRow<'_, SqliteRow> for Ticket {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Ticket {
            id: Uuid::parse_str(&row.get::<String, _>("id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "id".to_string(),
                    source: Box::new(e),
                }
            })?,
            competition_id: Uuid::parse_str(&row.get::<String, _>("competition_id")).map_err(
                |e| sqlx::Error::ColumnDecode {
                    index: "competition_id".to_string(),
                    source: Box::new(e),
                },
            )?,
            entry_id: row
                .get::<Option<String>, _>("entry_id")
                .map(|s| Uuid::parse_str(&s))
                .transpose()
                .map_err(|e| sqlx::Error::ColumnDecode {
                    index: "entry_id".to_string(),
                    source: Box::new(e),
                })?,
            legacy_preimage_hex: row.get("encrypted_preimage"),
            preimage_ciphertext: row.get("preimage_ciphertext"),
            hash: row.get("hash"),
            payment_request: row.get("payment_request"),
            invoice_expires_at: parse_optional_sqlite_datetime(row, "invoice_expires_at")?,
            expiry: row
                .get::<Option<String>, _>("expiry")
                .and_then(|s| {
                    OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339).ok()
                })
                .unwrap_or_else(|| OffsetDateTime::now_utc() + time::Duration::minutes(60)),
            ephemeral_pubkey: row.get("ephemeral_pubkey"),
            reserved_by: row.get("reserved_by"),
            reserved_at: parse_optional_sqlite_datetime(row, "reserved_at")?,
            paid_at: parse_optional_sqlite_datetime(row, "paid_at")?,
            settled_at: parse_optional_sqlite_datetime(row, "settled_at")?,
            escrow_transaction: row.get("escrow_transaction"),
        })
    }
}

impl Ticket {
    pub fn get_status(&self) -> TicketStatus {
        let now = OffsetDateTime::now_utc();

        if self.entry_id.is_some() {
            return TicketStatus::Used;
        }

        if now > self.expiry {
            return TicketStatus::Expired;
        }

        if self.settled_at.is_some() {
            return TicketStatus::Settled;
        }

        if self.paid_at.is_some() {
            return TicketStatus::Paid;
        }

        if let Some(reserved_at) = self.reserved_at {
            // If reservation is older than 10 minutes and not paid, consider it expired
            if now - reserved_at > Duration::minutes(10) {
                return TicketStatus::Expired;
            }
            return TicketStatus::Reserved;
        }

        TicketStatus::Created
    }

    pub fn is_paid(&self) -> bool {
        matches!(self.get_status(), TicketStatus::Paid)
    }

    pub fn is_reserved(&self) -> bool {
        matches!(self.get_status(), TicketStatus::Reserved)
    }

    pub fn is_used(&self) -> bool {
        matches!(self.get_status(), TicketStatus::Used)
    }

    pub fn is_expired(&self) -> bool {
        matches!(self.get_status(), TicketStatus::Expired)
    }

    pub fn can_be_used(&self) -> bool {
        matches!(self.get_status(), TicketStatus::Paid)
    }

    pub fn can_be_reserved(&self) -> bool {
        matches!(self.get_status(), TicketStatus::Created)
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

//TODO: add pagination when it's needed
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchBy {
    /// Optionally add event_ids
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_ids: Option<Vec<Uuid>>,
}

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
    /// part of the pool. Stored in basis points; see [`CoordinatorFee`].
    #[serde(flatten)]
    pub coordinator_fee: CoordinatorFee,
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
    /// How the oracle scores picks. New competitions use `lines` unless they ask for `fixed`
    /// (see [`crate::domain::Coordinator::create_competition`]); competitions stored before
    /// lines have none and were created with `fixed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_rules: Option<ScoringRules>,
    /// The oracle metric ids the competition scores, set from its window when it is created
    /// (see [`WindowShape`]). Competitions stored before have none and score all three.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_fields: Option<Vec<String>>,
    /// How many entries one player (one Nostr key) may make. Competitions stored before this
    /// rule, and any that don't set it, allow one.
    #[serde(default = "one_entry_per_player")]
    pub max_entries_per_player: u32,
    /// The dlctix options the competition's contract is built with: outcome-bound splits and
    /// P2A anchors for competitions created since dlctix 0.2.0 ([`ContractOptions::NEW`], set
    /// by [`crate::domain::Coordinator::create_competition`] when the request leaves them out).
    /// Competitions stored before have none and build their contracts as dlctix 0.1.0 did; see
    /// [`Self::contract_options`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_options: Option<ContractOptions>,
    /// Multi-round schedule and elimination settings when `scoring_rules` is `streak`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak: Option<StreakConfig>,
}

/// Unless a competition says otherwise, each player enters it once.
pub const ONE_ENTRY_PER_PLAYER: u32 = 1;

fn one_entry_per_player() -> u32 {
    ONE_ENTRY_PER_PLAYER
}

impl CreateEvent {
    /// The options the competition's contract is built with: none for a competition stored
    /// before contract options existed.
    pub fn contract_options(&self) -> ContractOptions {
        self.contract_options.unwrap_or(ContractOptions::LEGACY)
    }

    /// The rules the oracle scores this competition's picks with.
    pub fn scoring_rules(&self) -> ScoringRules {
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
            None => Metric::ALL.to_vec(),
        }
    }

    /// Checks the window is one the oracle attests and records the metrics it holds. Called
    /// when a competition is created.
    pub(crate) fn fix_window_metrics(&mut self) -> Result<WindowShape, &'static str> {
        let shape = self.window_shape().ok_or(WindowShape::RULE)?;
        self.scoring_fields = Some(
            shape
                .metrics()
                .iter()
                .map(|metric| metric.id().to_owned())
                .collect(),
        );
        Ok(shape)
    }
}

/// What a competition's window holds, as NOAA Oracle attests it (2.5.0 and later). NOAA
/// forecasts one daytime high and one overnight low a day, and the oracle counts a forecast
/// period in the window holding its midpoint. For every US state, highs are centred between
/// 17:00 and 23:00 UTC and lows between 05:30 and 11:30 UTC.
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
            Self::FullDay => &Metric::ALL,
            Self::Day => &[Metric::TempHigh, Metric::WindSpeed],
            Self::Night => &[Metric::TempLow, Metric::WindSpeed],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FullDay => "Full day",
            Self::Day => "Day (12:00–24:00 UTC)",
            Self::Night => "Night (00:00–12:00 UTC)",
        }
    }
}

impl CreateEvent {
    /// Mirror NOAA Oracle 2.0's event bounds before allocating tickets, signer
    /// subsets, or funds. The coordinator uses NOAA's three default weather metrics.
    pub(crate) fn validate_oracle_settings(&self) -> Result<(), &'static str> {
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

#[cfg(test)]
mod oracle_event_validation_tests {
    use super::*;

    fn event() -> CreateEvent {
        let start = OffsetDateTime::from_unix_timestamp(1_900_000_000).unwrap();
        CreateEvent {
            id: Uuid::now_v7(),
            signing_date: start + Duration::days(2),
            start_observation_date: start,
            end_observation_date: start + Duration::DAY,
            locations: vec!["KORD".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee: 1_000,
            coordinator_fee: crate::domain::CoordinatorFee::whole_percent(10),
            total_competition_pool: 1_800,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        }
    }

    /// Events stored before contract options load without them and build dlctix 0.1.0
    /// contracts; options set at creation survive a round trip.
    #[test]
    fn stored_events_keep_their_contract_options() {
        let stored = serde_json::to_value(event()).unwrap();
        assert!(stored.get("contract_options").is_none());
        let loaded: CreateEvent = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.contract_options(), ContractOptions::LEGACY);
        let new = CreateEvent {
            contract_options: Some(ContractOptions::NEW),
            ..event()
        };
        let loaded: CreateEvent =
            serde_json::from_value(serde_json::to_value(&new).unwrap()).unwrap();
        assert_eq!(loaded.contract_options(), ContractOptions::NEW);
    }

    #[test]
    fn stored_whole_percent_events_still_load() {
        // An event stored before basis points carries only a whole percent.
        let mut stored = serde_json::to_value(event()).unwrap();
        let fields = stored.as_object_mut().unwrap();
        fields.remove("coordinator_fee_basis_points");
        fields.insert("coordinator_fee_percentage".into(), 10.into());
        let loaded: CreateEvent = serde_json::from_value(stored).unwrap();
        assert_eq!(loaded.coordinator_fee.basis_points(), 1000);
        let written = serde_json::to_value(&loaded).unwrap();
        assert_eq!(written["coordinator_fee_basis_points"], 1000);
        assert_eq!(written["coordinator_fee_percentage"], 10);
    }

    #[test]
    fn windows_are_full_days_or_day_and_night_halves() {
        use time::macros::datetime;
        let noon = datetime!(2030-03-01 12:00 UTC);
        let midnight = datetime!(2030-03-01 00:00 UTC);
        let shape =
            |start: OffsetDateTime, hours| WindowShape::of(start, start + Duration::hours(hours));
        assert_eq!(
            shape(datetime!(2030-03-01 05:17 UTC), 24),
            Some(WindowShape::FullDay)
        );
        assert_eq!(shape(midnight, 72), Some(WindowShape::FullDay));
        assert_eq!(shape(noon, 12), Some(WindowShape::Day));
        assert_eq!(shape(midnight, 12), Some(WindowShape::Night));
        assert_eq!(
            WindowShape::of(
                datetime!(2030-03-01 08:00 -4),
                datetime!(2030-03-01 20:00 -4)
            ),
            Some(WindowShape::Day),
            "the halves are UTC"
        );
        for (start, hours) in [(datetime!(2030-03-01 13:00 UTC), 12), (noon, 13), (noon, 2)] {
            assert_eq!(shape(start, hours), None, "{start} for {hours} h");
        }

        let mut day = event();
        day.start_observation_date = noon;
        day.end_observation_date = noon + Duration::hours(12);
        day.signing_date = day.end_observation_date + Duration::hours(1);
        assert_eq!(
            day.metrics(),
            Metric::ALL,
            "stored competitions score all three"
        );
        assert_eq!(day.fix_window_metrics(), Ok(WindowShape::Day));
        assert_eq!(
            day.scoring_fields.as_deref(),
            Some(&["temp_high".to_owned(), "wind_speed".to_owned()][..])
        );
        assert_eq!(day.metrics(), [Metric::TempHigh, Metric::WindSpeed]);
        day.number_of_values_per_entry = 2;
        assert_eq!(day.validate_oracle_settings(), Ok(()));
        day.number_of_values_per_entry = 3;
        assert!(
            day.validate_oracle_settings().is_err(),
            "one station, two metrics"
        );

        let mut short = event();
        short.end_observation_date = short.start_observation_date + Duration::hours(2);
        assert_eq!(short.fix_window_metrics(), Err(WindowShape::RULE));
    }

    #[test]
    fn ticket_price_adds_a_fractional_percent_fee() {
        let mut create = event();
        create.coordinator_fee = CoordinatorFee::parse_percent("2.5").unwrap();
        assert_eq!(Competition::new(&create).calculate_invoice_amount(), 1_025);
        create.coordinator_fee = CoordinatorFee::whole_percent(10);
        assert_eq!(Competition::new(&create).calculate_invoice_amount(), 1_100);
    }

    #[test]
    fn rejects_oracle_incompatible_events_before_resource_allocation() {
        type InvalidCase = (&'static str, fn(&mut CreateEvent));
        let cases: &[InvalidCase] = &[
            ("non-v7 id", |event| event.id = Uuid::nil()),
            ("zero entries", |event| event.total_allowed_entries = 0),
            ("one entry", |event| event.total_allowed_entries = 1),
            ("too many entries", |event| event.total_allowed_entries = 26),
            ("unbounded entries", |event| {
                event.total_allowed_entries = usize::MAX
            }),
            ("zero places", |event| event.number_of_places_win = 0),
            ("all entries win", |event| event.number_of_places_win = 2),
            ("three places", |event| {
                event.total_allowed_entries = 10;
                event.number_of_places_win = 3;
            }),
            ("two places over 21 entries", |event| {
                event.total_allowed_entries = 21;
                event.number_of_places_win = 2;
            }),
            ("two places over 25 entries", |event| {
                event.total_allowed_entries = 25;
                event.number_of_places_win = 2;
            }),
            ("empty window", |event| {
                event.start_observation_date = event.end_observation_date
            }),
            ("signing before end", |event| {
                event.signing_date = event.start_observation_date
            }),
            ("expiry overflow", |event| {
                event.signing_date =
                    OffsetDateTime::from_unix_timestamp(i64::from(u32::MAX)).unwrap()
            }),
            ("no locations", |event| event.locations.clear()),
            ("too many locations", |event| {
                event.locations = (0..51).map(|index| format!("S{index}")).collect()
            }),
            ("duplicate location", |event| {
                event.locations.push("KORD".into())
            }),
            ("no picks", |event| event.number_of_values_per_entry = 0),
            ("too many picks", |event| {
                event.number_of_values_per_entry = 4
            }),
        ];
        for (name, invalidate) in cases {
            let mut candidate = event();
            invalidate(&mut candidate);
            assert!(candidate.validate_oracle_settings().is_err(), "{name}");
        }
        for station in [
            "",
            "ABCDEFGHIJKLMNOPQ",
            "K ORD",
            "KORD'",
            "é",
            "K/ORD",
            "K;ORD",
        ] {
            let mut candidate = event();
            candidate.locations = vec![station.into()];
            assert!(candidate.validate_oracle_settings().is_err(), "{station:?}");
        }
    }

    #[test]
    fn accepts_oracle_boundary_configurations() {
        for (entries, places) in [(2, 1), (25, 1), (3, 2), (20, 2)] {
            let mut candidate = event();
            candidate.total_allowed_entries = entries;
            candidate.number_of_places_win = places;
            candidate.signing_date = candidate.end_observation_date;
            assert_eq!(candidate.validate_oracle_settings(), Ok(()));
        }
        let mut candidate = event();
        candidate.locations = (0..50)
            .map(|index| format!("station-{index}_test"))
            .collect();
        candidate.number_of_values_per_entry = 150;
        assert_eq!(candidate.validate_oracle_settings(), Ok(()));
        candidate.locations = vec!["ABCDEFGHIJKLMNOP".into()];
        candidate.number_of_values_per_entry = 1;
        candidate.signing_date =
            OffsetDateTime::from_unix_timestamp(i64::from(u32::MAX) - 86_400).unwrap();
        assert_eq!(candidate.validate_oracle_settings(), Ok(()));
    }

    /// Only the contract's refund outcome, which weights every player equally, counts as
    /// refunding every entry; a ranking that pays a winner does not.
    #[test]
    fn only_the_refund_outcome_refunds_every_entry() {
        use dlctix::{
            bitcoin::{Amount, FeeRate},
            secp::Scalar,
            MarketMaker, PayoutWeights, Player,
        };
        let attestation = |byte: u8| Scalar::from_slice(&[byte; 32]).unwrap();
        let point = |byte: u8| attestation(byte).base_point_mul();
        let players: Vec<Player> = [1u8, 3]
            .into_iter()
            .map(|key| Player {
                pubkey: point(key),
                ticket_hash: hashlock::sha256(&[key + 10; 32]),
                payout_hash: hashlock::sha256(&[key + 1; 32]),
            })
            .collect();
        let locking = EventLockingConditions {
            locking_points: vec![point(20).into(), point(21).into()],
            expiry: None,
        };
        let params = ContractParameters {
            market_maker: MarketMaker { pubkey: point(5) },
            players,
            event: locking.clone(),
            outcome_payouts: [
                (Outcome::Attestation(0), PayoutWeights::from([(0, 100)])),
                (
                    Outcome::Attestation(1),
                    PayoutWeights::from([(0, 50), (1, 50)]),
                ),
            ]
            .into(),
            fee_rate: FeeRate::from_sat_per_vb_u32(1),
            funding_value: Amount::from_sat(2_000),
            relative_locktime_block_delta: 72,
            anchor: None,
            outcome_bound_splits: false,
        };
        let mut competition = Competition::new(&event());
        assert!(!competition.refunds_every_entry(), "no contract yet");
        competition.contract_parameters = Some(params);
        competition.event_announcement = Some(locking);
        assert!(!competition.refunds_every_entry(), "not attested yet");

        competition.attestation = Some(attestation(20).into());
        assert!(!competition.refunds_every_entry(), "a winner takes the pot");
        competition.attestation = Some(attestation(21).into());
        assert!(competition.refunds_every_entry());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordinatorInfo {
    /// The pubkey of the coordinator
    pub pubkey: String,
    /// The values of the payload signed by the coordinator
    pub signature: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Competition {
    pub id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub event_submission: CreateEvent,
    pub total_entries: u64,
    pub total_entry_nonces: u64,
    pub total_signed_entries: u64,
    pub total_paid_entries: u64,
    pub total_paid_out_entries: u64,
    pub event_announcement: Option<EventLockingConditions>,
    pub funding_outpoint: Option<OutPoint>,
    pub funding_psbt_base64: Option<String>,
    pub funding_transaction: Option<Transaction>,
    pub outcome_transaction: Option<Transaction>,
    pub contract_parameters: Option<ContractParameters>,
    pub public_nonces: Option<SigMap<PubNonce>>,
    pub aggregated_nonces: Option<SigMap<AggNonce>>,
    pub partial_signatures: Option<SigMap<PartialSignature>>,
    pub signed_contract: Option<SignedContract>,
    /// Oracle attestation checked for and added once oracle announces
    pub attestation: Option<MaybeScalar>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub cancelled_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub contracted_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub signed_at: Option<OffsetDateTime>,
    /// Escrow transactions are considered settled after 1 confirmation by default
    #[serde(with = "time::serde::rfc3339::option")]
    pub escrow_funds_confirmed_at: Option<OffsetDateTime>,
    /// When the coordinator successfully creates event on the oracle
    #[serde(with = "time::serde::rfc3339::option")]
    pub event_created_at: Option<OffsetDateTime>,
    /// When the coordinator successfully batch sends all entries to the oracle
    #[serde(with = "time::serde::rfc3339::option")]
    pub entries_submitted_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub funding_broadcasted_at: Option<OffsetDateTime>,
    /// Funding transaction is considered settled after 1 confirmation by default
    #[serde(with = "time::serde::rfc3339::option")]
    pub funding_confirmed_at: Option<OffsetDateTime>,
    /// When hold invoices were settled (funds released to coordinator)
    #[serde(with = "time::serde::rfc3339::option")]
    pub invoices_settled_at: Option<OffsetDateTime>,
    /// Funding transaction is considered settled after all hold invoices have been closed
    #[serde(with = "time::serde::rfc3339::option")]
    pub funding_settled_at: Option<OffsetDateTime>,
    /// When the competition started waiting for oracle attestation
    #[serde(with = "time::serde::rfc3339::option")]
    pub awaiting_attestation_at: Option<OffsetDateTime>,
    /// Expiry transaction is broadcasted after event has expired
    #[serde(with = "time::serde::rfc3339::option")]
    pub expiry_broadcasted_at: Option<OffsetDateTime>,
    /// Outcome transaction is broadcasted after the attestation is provided
    #[serde(with = "time::serde::rfc3339::option")]
    pub outcome_broadcasted_at: Option<OffsetDateTime>,
    /// First delta transactions have been broadcasted via the coordinator
    #[serde(with = "time::serde::rfc3339::option")]
    pub delta_broadcasted_at: Option<OffsetDateTime>,
    /// All reclaim transaction have been broadcasted if needed, otherwise marked as completed
    #[serde(with = "time::serde::rfc3339::option")]
    pub completed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub failed_at: Option<OffsetDateTime>,
    /// When keymeld keygen completed (aggregate key generated)
    #[serde(with = "time::serde::rfc3339::option")]
    pub keymeld_keygen_completed_at: Option<OffsetDateTime>,
    pub errors: Vec<CompetitionError>,
    /// A single competition, a queued competition that takes entries without a seat count, or
    /// one of the pools a queued competition formed. See `queued.rs`.
    #[serde(default)]
    pub kind: CompetitionKind,
    /// A pool's queued competition.
    #[serde(default)]
    pub parent_id: Option<Uuid>,
    /// A pool's index among its queued competition's pools.
    #[serde(default)]
    pub pool_index: Option<u32>,
    /// When a queued competition formed its pools. It has no lifecycle of its own after that.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub pools_formed_at: Option<OffsetDateTime>,
    /// When every pool a queued competition formed had finished.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub pools_finished_at: Option<OffsetDateTime>,
    /// Shown in place of its cities; none for competitions from before names.
    #[serde(default)]
    pub name: Option<String>,
    /// A queued competition's settings, entries and pools. Not stored on the row; the
    /// coordinator fills it in for the API.
    #[serde(flatten)]
    pub queue: Option<QueueSummary>,
    /// An Arkade competition's latest kickoff check. Not stored on the row; the coordinator
    /// fills it in for the API.
    #[serde(default)]
    pub kickoff_check: Option<KickoffCheck>,
    /// The fewest players it would start with at the current network fee estimate, while it
    /// still takes entries. Not stored on the row; the coordinator fills it in for the API.
    #[serde(default)]
    pub min_players_now: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtendCompetition {
    pub id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub event_submission: CreateEvent,
    pub total_entries: u64,
    pub total_entry_nonces: u64,
    pub total_signed_entries: u64,
    pub total_paid_entries: u64,
    pub total_paid_out_entries: u64,
    pub event_announcement: Option<EventLockingConditions>,
    pub funding_transaction: Option<Transaction>,
    pub funding_outpoint: Option<OutPoint>,
    pub funding_psbt_base64: Option<String>,
    pub outcome_transaction: Option<Transaction>,
    pub contract_parameters: Option<ContractParameters>,
    pub public_nonces: Option<SigMap<PubNonce>>,
    pub aggregated_nonces: Option<SigMap<AggNonce>>,
    pub partial_signatures: Option<SigMap<PartialSignature>>,
    pub signed_contract: Option<SignedContract>,
    /// Oracle attestation checked for and added once oracle announces
    pub attestation: Option<MaybeScalar>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub cancelled_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub contracted_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub signed_at: Option<OffsetDateTime>,
    /// When the coordinator successfully creates event on the oracle
    #[serde(with = "time::serde::rfc3339::option")]
    pub event_created_at: Option<OffsetDateTime>,
    /// When the coordinator successfully batch sends all entries to the oracle
    #[serde(with = "time::serde::rfc3339::option")]
    pub entries_submitted_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub escrow_funds_confirmed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub funding_broadcasted_at: Option<OffsetDateTime>,
    /// Funding transaction is considered settled after 1 confirmation by default
    #[serde(with = "time::serde::rfc3339::option")]
    pub funding_confirmed_at: Option<OffsetDateTime>,
    /// Funding transaction is considered settled after all hold invoices have been closed
    #[serde(with = "time::serde::rfc3339::option")]
    pub funding_settled_at: Option<OffsetDateTime>,
    /// When the competition started waiting for oracle attestation
    #[serde(with = "time::serde::rfc3339::option")]
    pub awaiting_attestation_at: Option<OffsetDateTime>,
    /// Expiry transaction is broadcasted after event has expired
    #[serde(with = "time::serde::rfc3339::option")]
    pub expiry_broadcasted_at: Option<OffsetDateTime>,
    /// Outcome transaction is broadcasted after the attestation is provided
    #[serde(with = "time::serde::rfc3339::option")]
    pub outcome_broadcasted_at: Option<OffsetDateTime>,
    /// First delta transactions have been broadcasted via the coordinator
    #[serde(with = "time::serde::rfc3339::option")]
    pub delta_broadcasted_at: Option<OffsetDateTime>,
    /// All reclaim transaction have been broadcasted if needed, otherwise marked as completed
    #[serde(with = "time::serde::rfc3339::option")]
    pub completed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub failed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub keymeld_keygen_completed_at: Option<OffsetDateTime>,
    pub errors: Vec<CompetitionError>,
    pub state: String,
    /// `single`, `queued` or `pool`.
    #[serde(default)]
    pub kind: CompetitionKind,
    /// A pool's queued competition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
    /// A pool's index among its queued competition's pools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_index: Option<u32>,
    /// When a queued competition formed its pools.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub pools_formed_at: Option<OffsetDateTime>,
    /// When every pool a queued competition formed had finished.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub pools_finished_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A queued competition's `pool_rules`, `entries`, `max_entries`, `stake_sats` and `pools`.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueSummary>,
    /// Why an Arkade competition was built or cancelled at kickoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kickoff_check: Option<KickoffCheck>,
    /// The fewest players it would start with at the current network fee estimate; only while
    /// it takes entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_players_now: Option<u64>,
}

impl From<Competition> for ExtendCompetition {
    fn from(competition: Competition) -> Self {
        let state = competition.get_state().to_string();
        Self {
            id: competition.id,
            created_at: competition.created_at,
            event_submission: competition.event_submission,
            event_announcement: competition.event_announcement,
            total_entries: competition.total_entries,
            total_entry_nonces: competition.total_entry_nonces,
            total_signed_entries: competition.total_signed_entries,
            total_paid_entries: competition.total_paid_entries,
            total_paid_out_entries: competition.total_paid_out_entries,
            funding_transaction: competition.funding_transaction,
            funding_outpoint: competition.funding_outpoint,
            outcome_transaction: competition.outcome_transaction,
            contract_parameters: competition.contract_parameters,
            public_nonces: competition.public_nonces,
            aggregated_nonces: competition.aggregated_nonces,
            partial_signatures: competition.partial_signatures,
            signed_contract: competition.signed_contract,
            attestation: competition.attestation,
            cancelled_at: competition.cancelled_at,
            contracted_at: competition.contracted_at,
            signed_at: competition.signed_at,
            event_created_at: competition.event_created_at,
            entries_submitted_at: competition.entries_submitted_at,
            funding_psbt_base64: competition.funding_psbt_base64,
            escrow_funds_confirmed_at: competition.escrow_funds_confirmed_at,
            funding_broadcasted_at: competition.funding_broadcasted_at,
            funding_confirmed_at: competition.funding_confirmed_at,
            funding_settled_at: competition.funding_settled_at,
            awaiting_attestation_at: competition.awaiting_attestation_at,
            expiry_broadcasted_at: competition.expiry_broadcasted_at,
            outcome_broadcasted_at: competition.outcome_broadcasted_at,
            delta_broadcasted_at: competition.delta_broadcasted_at,
            completed_at: competition.completed_at,
            failed_at: competition.failed_at,
            keymeld_keygen_completed_at: competition.keymeld_keygen_completed_at,
            errors: competition.errors,
            state,
            kind: competition.kind,
            parent_id: competition.parent_id,
            pool_index: competition.pool_index,
            pools_formed_at: competition.pools_formed_at,
            pools_finished_at: competition.pools_finished_at,
            name: competition.name,
            queue: competition.queue,
            kickoff_check: competition.kickoff_check,
            min_players_now: competition.min_players_now,
        }
    }
}

impl Serialize for Competition {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let ext: ExtendCompetition = self.to_owned().into();
        // Serialize the modified map
        ext.serialize(serializer)
    }
}

const TICKET_EXPIRY_BUFFER: Duration = Duration::minutes(1);

/// How long keygen and signing may take after the contract is built before the competition
/// expires.
const SIGNING_TIMEOUT: Duration = Duration::hours(2);

impl Competition {
    async fn generate_competition_tickets(
        &self,
        total_tickets: usize,
    ) -> Result<Vec<Ticket>, Error> {
        let expiry_time = self.calculate_ticket_expiry()?;
        let mut tickets = Vec::with_capacity(total_tickets);
        for i in 0..total_tickets {
            let ticket = self.create_ticket(expiry_time).await?;

            tickets.push(ticket);

            if i < total_tickets - 1 {
                tokio::time::sleep(std::time::Duration::from_micros(1)).await;
            }
        }

        Ok(tickets)
    }

    fn calculate_ticket_expiry(&self) -> Result<OffsetDateTime, Error> {
        let now = OffsetDateTime::now_utc();

        let latest_signing_end =
            self.event_submission.start_observation_date - TICKET_EXPIRY_BUFFER;

        if now >= latest_signing_end {
            return Err(Error::TooLateToSign(latest_signing_end, now));
        }

        Ok(latest_signing_end)
    }

    /// The attested outcome pays every entry the same share. That is the contract's refund
    /// outcome, which the oracle attests when no station reported inside the window: no
    /// ranking of the paid places gives every player an equal weight.
    pub fn refunds_every_entry(&self) -> bool {
        let Some(params) = self.contract_parameters.as_ref() else {
            return false;
        };
        let Ok(outcome) = self.get_current_outcome() else {
            return false;
        };
        params.players.len() > 1
            && params.outcome_payouts.get(&outcome).is_some_and(|weights| {
                weights.len() == params.players.len()
                    && weights
                        .values()
                        .max()
                        .zip(weights.values().min())
                        .is_some_and(|(max, min)| max - min <= 1)
            })
    }

    /// Whether the public lists show it. An unlisted competition is reached by its link, and
    /// is in the API. A queued competition's reference event is always off the oracle's list
    /// and its pools are on it, so for them the flag says nothing: they are listed.
    pub fn is_listed(&self) -> bool {
        self.kind != CompetitionKind::Single || !self.event_submission.unlisted
    }

    /// What the outcome the contract settles on owes the entry with `entry_pubkey` (hex): 0 for
    /// an entry it pays nothing. None while the outcome or the entry's key is not known.
    pub fn owed_to_entry(&self, entry_pubkey: &str) -> Option<u64> {
        let params = self
            .contract_parameters
            .as_ref()
            .or_else(|| self.signed_contract.as_ref().map(|signed| signed.params()))?;
        let outcome = self.get_current_outcome().ok()?;
        let key = entry_pubkey.parse::<dlctix::secp::Point>().ok()?;
        Some(winner_payout_sats(params, &outcome, &key).unwrap_or(0))
    }

    pub(crate) fn get_current_outcome(&self) -> Result<Outcome, anyhow::Error> {
        if self.settled_by_expiry() {
            return Ok(Outcome::Expiry);
        }
        let Some(attestation) = self.attestation else {
            return Err(anyhow!("No attestation found for competition {}", self.id));
        };
        debug!("Found attestation: {:?}", attestation);

        let Some(ref event_announcement) = self.event_announcement else {
            return Err(anyhow!(
                "Event announcement not found for competition {}",
                self.id,
            ));
        };

        let locking_point = attestation.base_point_mul();
        debug!("Found event_announcement: {:?}", event_announcement);

        let outcome = event_announcement
            .all_outcomes()
            .into_iter()
            .find(|outcome| {
                match outcome {
                    Outcome::Attestation(i) => {
                        // Check if this outcome's locking point matches our attestation point
                        event_announcement.locking_points[*i] == locking_point
                    }
                    Outcome::Expiry => false,
                }
            })
            .ok_or_else(|| anyhow!("No matching outcome found for attestation"))?;
        debug!("Found outcome: {:?}", outcome);
        Ok(outcome)
    }

    pub fn verify_event_attestation(&self, attestation: &MaybeScalar) -> Result<Outcome, Error> {
        let Some(ref event_announcement) = self.event_announcement else {
            return Err(Error::BadRequest("Event announcement not found".into()));
        };

        let Some(_) = self.signed_contract else {
            return Err(Error::BadRequest("Signed contract not found".into()));
        };

        // The clock is not consulted: past the contract's expiry an attestation is still only
        // good if it opens one of the event's locking points. Accepting any attestation then
        // stored one that matched no outcome, and a stored attestation stops the expiry
        // transaction from ever being broadcast.
        let attestation_point = attestation.base_point_mul();
        debug!("Calculated attestation point: {:?}", attestation_point);

        // Log all locking points for debugging
        debug!(
            "Event announcement has {} locking points",
            event_announcement.locking_points.len()
        );
        for (idx, locking_point) in event_announcement.locking_points.iter().enumerate() {
            debug!("Locking point[{}]: {:?}", idx, locking_point);
            debug!(
                "Match with attestation: {}",
                locking_point == &attestation_point
            );
        }

        // Get all outcomes and log them
        let outcome_count = event_announcement.locking_points.len()
            + if event_announcement.expiry.is_some() {
                1
            } else {
                0
            };
        debug!("Total outcomes: {}", outcome_count);

        let all_outcomes = event_announcement.all_outcomes();
        // Find which outcome this attestation corresponds to
        let outcome = all_outcomes
            .into_iter()
            .find(|outcome| {
                match outcome {
                    Outcome::Attestation(i) => {
                        debug!("Checking outcome index {}", i);
                        // Check bounds first
                        if *i >= event_announcement.locking_points.len() {
                            error!(
                                "Outcome index {} is out of bounds for locking_points (len: {})",
                                i,
                                event_announcement.locking_points.len()
                            );
                            return false;
                        }

                        let matches = event_announcement.locking_points[*i] == attestation_point;
                        debug!("Outcome {} matches attestation: {}", i, matches);
                        matches
                    }
                    Outcome::Expiry => {
                        debug!("Skipping expiry outcome");
                        false
                    }
                }
            })
            .ok_or_else(|| {
                error!("No outcome matched the attestation point");
                Error::BadRequest("Attestation doesn't match any valid outcome".into())
            })?;

        if !event_announcement.is_valid_outcome(&outcome) {
            return Err(Error::BadRequest("Invalid outcome for this event".into()));
        }

        debug!("Found matching outcome: {:?}", outcome);
        Ok(outcome)
    }

    pub fn calculate_invoice_amount(&self) -> u64 {
        let entry_fee = self.event_submission.entry_fee as u64;
        entry_fee + self.event_submission.coordinator_fee.fee_for(entry_fee)
    }

    // We add the fee for the coordinator's service at this point in the process,
    // A user can not enter into the competition without paying the fee
    async fn create_ticket(&self, expiry_time: OffsetDateTime) -> Result<Ticket, Error> {
        let ticket_preimage = hashlock::preimage_random(&mut rand::rng());
        let ticket_hash = hashlock::sha256(&ticket_preimage);

        Ok(Ticket {
            id: Uuid::now_v7(),
            competition_id: self.id,
            entry_id: None,
            ephemeral_pubkey: None,
            // The store seals it when it writes the ticket.
            legacy_preimage_hex: ticket_preimage.to_lower_hex_string(),
            preimage_ciphertext: None,
            hash: ticket_hash.to_lower_hex_string(),
            payment_request: None,
            invoice_expires_at: None,
            expiry: expiry_time,
            reserved_by: None,
            reserved_at: None,
            paid_at: None,
            settled_at: None,
            escrow_transaction: None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FundedContract {
    pub contract_params: ContractParameters,
    pub funding_outpoint: OutPoint,
    /// The wallet's funding PSBT. An Arkade pool has none: its batch pays the funding output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_psbt_base64: Option<String>,
    /// Keymeld signing info (present when keymeld is enabled and user has entry)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keymeld: Option<KeymeldSigningInfo>,
}

/// Keymeld signing information included in contract response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeymeldSigningInfo {
    /// Whether keymeld signing is enabled
    pub enabled: bool,
    /// Keymeld gateway URL
    pub gateway_url: String,
    /// Session ID for the keygen session
    pub session_id: String,
    /// Session secret encrypted with NIP-44 for the user (hex encoded)
    pub encrypted_session_secret: String,
    /// Pinned manifest for participant session reads; private authority credentials are never shared.
    pub authorization_manifest: SignedSessionManifest,
    /// User ID assigned to this participant
    pub user_id: String,
}

/// Keymeld registration info returned when requesting a ticket.
/// This provides the information needed for users to derive their auth_pubkey
/// before submitting their entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeymeldRegistrationInfo {
    /// Keymeld gateway URL
    pub gateway_url: String,
    /// Session ID for the keygen session - used to derive auth_pubkey
    pub session_id: String,
    /// User ID (ticket_id) assigned to this participant
    pub user_id: String,
    /// Enclave public key for encrypting the user's private key
    pub enclave_public_key: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CompetitionState {
    Created,
    EntriesCollected,
    /// Verify escrow transactions have confirmed at least once (default), needed to broadcast funding transaction
    EscrowFundsConfirmed,
    EventCreated,
    EntriesSubmitted,
    ContractCreated,
    /// Keymeld keygen completed, awaiting signing
    AwaitingSignatures,
    SigningComplete,
    FundingBroadcasted,
    /// Once funding transaction has been confirmed at least once (default)
    FundingConfirmed,
    /// Once all hold invoices have settled/tickets have been paid
    FundingSettled,
    /// Waiting for oracle to attest to the results
    AwaitingAttestation,
    /// Oracle has attested to the results
    Attested,
    /// The contract expired before an attestation; the expiry transaction was broadcast.
    /// Rows recorded before the expiry transaction became the outcome transaction load here
    /// and move on to OutcomeBroadcasted; newer ones load as OutcomeBroadcasted directly.
    ExpiryBroadcasted,
    /// Outcome transaction has been broadcasted
    OutcomeBroadcasted,
    /// First Delta transactions have been broadcasted
    DeltaBroadcasted,
    /// Closing transactions (second delta) have been broadcasted
    Completed,
    Failed,
    Cancelled,
    /// A queued competition split its entries into pools, which each run on their own.
    PoolsFormed,
    /// Every pool a queued competition formed has finished. Its leftover tickets' refunds
    /// still run in cleanup.
    PoolsFinished,
}

impl fmt::Display for CompetitionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompetitionState::Created => write!(f, "created"),
            CompetitionState::EventCreated => write!(f, "event_created"),
            CompetitionState::EntriesSubmitted => write!(f, "entries_submitted"),
            CompetitionState::EscrowFundsConfirmed => write!(f, "escrow_funds_confirmed"),
            CompetitionState::EntriesCollected => write!(f, "entries_collected"),
            CompetitionState::ContractCreated => write!(f, "contract_created"),
            CompetitionState::AwaitingSignatures => write!(f, "awaiting_signatures"),
            CompetitionState::SigningComplete => write!(f, "signing_complete"),
            CompetitionState::FundingBroadcasted => write!(f, "funding_broadcasted"),
            CompetitionState::FundingConfirmed => write!(f, "funding_confirmed"),
            CompetitionState::FundingSettled => write!(f, "funding_settled"),
            CompetitionState::AwaitingAttestation => write!(f, "awaiting_attestation"),
            CompetitionState::Attested => write!(f, "attested"),
            CompetitionState::ExpiryBroadcasted => write!(f, "expiry_broadcasted"),
            CompetitionState::OutcomeBroadcasted => write!(f, "outcome_broadcasted"),
            CompetitionState::DeltaBroadcasted => write!(f, "delta_broadcasted"),
            CompetitionState::Completed => write!(f, "completed"),
            CompetitionState::Failed => write!(f, "failed"),
            CompetitionState::Cancelled => write!(f, "cancelled"),
            CompetitionState::PoolsFormed => write!(f, "pools_formed"),
            CompetitionState::PoolsFinished => write!(f, "pools_finished"),
        }
    }
}

impl Competition {
    pub fn new(create_event: &CreateEvent) -> Self {
        Self {
            id: create_event.id,
            created_at: OffsetDateTime::now_utc(),
            event_submission: create_event.clone(),
            total_entries: 0,
            total_entry_nonces: 0,
            total_signed_entries: 0,
            total_paid_entries: 0,
            total_paid_out_entries: 0,
            event_announcement: None,
            funding_transaction: None,
            outcome_transaction: None,
            funding_outpoint: None,
            funding_psbt_base64: None,
            contract_parameters: None,
            public_nonces: None,
            aggregated_nonces: None,
            attestation: None,
            cancelled_at: None,
            contracted_at: None,
            signed_at: None,
            signed_contract: None,
            partial_signatures: None,
            event_created_at: None,
            entries_submitted_at: None,
            escrow_funds_confirmed_at: None,
            funding_broadcasted_at: None,
            funding_confirmed_at: None,
            invoices_settled_at: None,
            funding_settled_at: None,
            awaiting_attestation_at: None,
            expiry_broadcasted_at: None,
            outcome_broadcasted_at: None,
            delta_broadcasted_at: None,
            completed_at: None,
            failed_at: None,
            keymeld_keygen_completed_at: None,
            errors: vec![],
            kind: CompetitionKind::Single,
            parent_id: None,
            pool_index: None,
            pools_formed_at: None,
            pools_finished_at: None,
            name: None,
            queue: None,
            kickoff_check: None,
            min_players_now: None,
        }
    }
    pub fn has_full_entries(&self) -> bool {
        (self.total_entries > 0)
            && self.total_entries as usize >= self.event_submission.total_allowed_entries
    }

    pub fn is_contract_created(&self) -> bool {
        self.contracted_at.is_some()
    }

    pub fn has_all_entry_nonces(&self) -> bool {
        (self.total_entries > 0) && (self.total_entry_nonces >= self.total_entries)
    }

    pub fn has_all_entry_partial_signatures(&self) -> bool {
        (self.total_entries > 0) && (self.total_signed_entries >= self.total_entries)
    }

    pub fn has_all_entries_paid(&self) -> bool {
        (self.total_entries > 0) && (self.total_paid_entries >= self.total_entries)
    }

    pub fn is_contract_signed(&self) -> bool {
        self.signed_at.is_some()
    }

    pub fn is_delta_broadcasted(&self) -> bool {
        self.delta_broadcasted_at.is_some()
    }

    pub fn is_funding_broadcasted(&self) -> bool {
        self.funding_broadcasted_at.is_some()
    }

    pub fn skip_competition(&self) -> bool {
        self.is_failed() || self.is_cancelled() || self.is_completed()
    }

    pub fn is_expiry_broadcasted(&self) -> bool {
        self.expiry_broadcasted_at.is_some()
    }

    pub fn is_outcome_broadcasted(&self) -> bool {
        self.outcome_broadcasted_at.is_some()
    }

    pub fn is_completed(&self) -> bool {
        self.completed_at.is_some()
    }

    pub fn has_all_entries_paid_out(&self) -> bool {
        self.total_paid_out_entries >= self.event_submission.number_of_places_win as u64
    }

    pub fn is_attested(&self) -> bool {
        self.attestation.is_some()
    }

    pub fn is_signed(&self) -> bool {
        self.signed_at.is_some()
    }

    pub fn is_entries_submitted(&self) -> bool {
        self.entries_submitted_at.is_some()
    }

    pub fn is_event_created(&self) -> bool {
        self.event_created_at.is_some()
    }

    pub fn is_funding_settled(&self) -> bool {
        self.funding_settled_at.is_some()
    }

    pub fn is_funding_confirmed(&self) -> bool {
        self.funding_confirmed_at.is_some()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled_at.is_some()
    }

    pub fn is_escrow_funds_confirmed(&self) -> bool {
        self.escrow_funds_confirmed_at.is_some()
    }

    pub fn is_failed(&self) -> bool {
        self.failed_at.is_some()
    }

    /// The contract's funding has confirmed and the contract is not settled yet: the pot is
    /// on-chain, and only settling the contract (outcome, then delta transactions, or the
    /// expiry transaction) moves it. Such a competition must never be abandoned as failed or
    /// cancelled.
    pub fn is_settling_on_chain(&self) -> bool {
        self.funding_confirmed_at.is_some() && self.completed_at.is_none()
    }

    /// Whether the contract settles on its expiry outcome: the coordinator broadcast the
    /// expiry transaction and it is the transaction the settlement follows. Rows from before
    /// the expiry transaction was recorded as the outcome transaction have none recorded.
    pub fn settled_by_expiry(&self) -> bool {
        if self.expiry_broadcasted_at.is_none() {
            return false;
        }
        let expiry_txid = self
            .signed_contract
            .as_ref()
            .and_then(|contract| contract.expiry_tx())
            .map(|tx| tx.compute_txid());
        match &self.outcome_transaction {
            Some(outcome) => Some(outcome.compute_txid()) == expiry_txid,
            None => self.attestation.is_none(),
        }
    }

    /// Undo a failure or cancellation that stopped a competition while its contract held the
    /// pot on-chain, as earlier versions did after a single settlement error. Returns
    /// whether it resumed.
    pub fn resume_stranded_settlement(&mut self) -> bool {
        if !self.is_settling_on_chain() || (self.failed_at.is_none() && self.cancelled_at.is_none())
        {
            return false;
        }
        self.failed_at = None;
        self.cancelled_at = None;
        true
    }

    /// Undo a failure or cancellation that stopped a competition while the batch that funded
    /// its contract confirmed. The caller checks that an Arkade batch did fund it: its commitment
    /// is stored. Returns whether it resumed.
    pub fn resume_funded_kickoff(&mut self) -> bool {
        if self.funding_broadcasted_at.is_none()
            || self.funding_confirmed_at.is_some()
            || self.completed_at.is_some()
            || (self.failed_at.is_none() && self.cancelled_at.is_none())
        {
            return false;
        }
        self.failed_at = None;
        self.cancelled_at = None;
        true
    }

    /// How many of the latest steps could not read the funding's confirmation from the chain:
    /// the funding-confirmation errors at the end of the kept errors.
    pub fn failed_funding_checks(&self) -> usize {
        self.errors
            .iter()
            .rev()
            .take_while(|error| matches!(error, CompetitionError::FailedFundingConfirmation(_)))
            .count()
    }

    pub fn should_abort(&self) -> bool {
        self.errors.len() > 5
    }

    /// Until when a failed Arkade kickoff is tried again: while a pool whose kickoff check failed
    /// would still wait `fee_wait` after registration closes for fees to fall, and never past the
    /// point the competition expires waiting for signatures.
    pub fn kickoff_deadline(&self, fee_wait: Duration) -> OffsetDateTime {
        let fee_wait_over = self.event_submission.start_observation_date + fee_wait;
        match self.contracted_at {
            Some(contracted_at) => fee_wait_over.min(contracted_at + SIGNING_TIMEOUT),
            None => fee_wait_over,
        }
    }

    pub fn is_expired(&self) -> bool {
        self.is_expired_at(OffsetDateTime::now_utc())
    }

    pub(super) fn is_expired_at(&self, now: OffsetDateTime) -> bool {
        // An unfilled competition closes when observations begin, even before
        // its worker changes state or an oracle announcement is available.
        // A fully collected roster may continue funding/signing after close.
        if self.unfilled_admission_expired(now) {
            return true;
        }
        let Some(ref event_announcement) = self.event_announcement else {
            return false;
        };

        // Competition should expire if not enough entries collected before observation date
        if let Some(expiry) = event_announcement.expiry {
            if now.unix_timestamp() as u32 >= expiry && !self.has_full_entries() {
                return true;
            }
        }

        // Add timeouts for different stages
        match self.get_state() {
            CompetitionState::ContractCreated | CompetitionState::AwaitingSignatures => self
                .contracted_at
                .map(|t| now - t > SIGNING_TIMEOUT)
                .unwrap_or(false),
            _ => false,
        }
    }
    // States change bottom up, so a state that doesn't match any of the conditionals is the first state (ie. Created)
    pub fn get_state(&self) -> CompetitionState {
        if self.kind == CompetitionKind::Queued {
            // A queued competition only takes entries: its pools run the lifecycle.
            return if self.is_cancelled() {
                CompetitionState::Cancelled
            } else if self.is_failed() {
                CompetitionState::Failed
            } else if self.pools_finished_at.is_some() {
                CompetitionState::PoolsFinished
            } else if self.pools_formed_at.is_some() {
                CompetitionState::PoolsFormed
            } else {
                CompetitionState::Created
            };
        }
        if self.is_cancelled() {
            return CompetitionState::Cancelled;
        }
        if self.is_failed() {
            return CompetitionState::Failed;
        }
        if self.is_completed() {
            return CompetitionState::Completed;
        }
        if self.is_delta_broadcasted() {
            return CompetitionState::DeltaBroadcasted;
        }
        if self.is_outcome_broadcasted() {
            return CompetitionState::OutcomeBroadcasted;
        }
        if self.is_expiry_broadcasted() {
            return CompetitionState::ExpiryBroadcasted;
        }
        if self.is_attested() {
            return CompetitionState::Attested;
        }
        if self.awaiting_attestation_at.is_some() {
            return CompetitionState::AwaitingAttestation;
        }
        if self.is_funding_settled() {
            return CompetitionState::FundingSettled;
        }
        if self.is_funding_confirmed() {
            return CompetitionState::FundingConfirmed;
        }
        if self.is_funding_broadcasted() {
            return CompetitionState::FundingBroadcasted;
        }
        if self.is_signed() {
            return CompetitionState::SigningComplete;
        }
        // Keymeld flow: keygen completed means we're awaiting signatures
        if self.keymeld_keygen_completed_at.is_some() {
            return CompetitionState::AwaitingSignatures;
        }
        if self.contract_parameters.is_some() {
            return CompetitionState::ContractCreated;
        }
        if self.is_entries_submitted() {
            return CompetitionState::EntriesSubmitted;
        }
        if self.is_event_created() {
            return CompetitionState::EventCreated;
        }
        if self.is_escrow_funds_confirmed() {
            return CompetitionState::EscrowFundsConfirmed;
        }
        if self.has_full_entries() && self.has_all_entries_paid() {
            return CompetitionState::EntriesCollected;
        }
        CompetitionState::Created
    }
}

impl FromRow<'_, SqliteRow> for Competition {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Competition {
            id: Uuid::parse_str(&row.get::<String, _>("id")).map_err(|e| {
                sqlx::Error::ColumnDecode {
                    index: "id".to_string(),
                    source: Box::new(e),
                }
            })?,
            created_at: parse_required_datetime(row, "created_at")?,
            event_submission: parse_required_blob_json(row, "event_submission")?,
            total_entries: parse_required_u64(row, "total_entries")?,
            total_entry_nonces: parse_required_u64(row, "total_entry_nonces")?,
            total_signed_entries: parse_required_u64(row, "total_signed_entries")?,
            total_paid_entries: parse_required_u64(row, "total_paid_entries")?,
            total_paid_out_entries: parse_required_u64(row, "total_paid_out_entries")?,
            event_announcement: parse_optional_blob_json(row, "event_announcement")?,
            funding_outpoint: parse_optional_blob_json(row, "funding_outpoint")?,
            funding_psbt_base64: row.get("funding_psbt_base64"),
            funding_transaction: parse_optional_blob_json(row, "funding_transaction")?,
            outcome_transaction: parse_optional_blob_json(row, "outcome_transaction")?,
            contract_parameters: parse_optional_blob_json(row, "contract_parameters")?,
            public_nonces: parse_optional_blob_json(row, "public_nonces")?,
            aggregated_nonces: parse_optional_blob_json(row, "aggregated_nonces")?,
            partial_signatures: parse_optional_blob_json(row, "partial_signatures")?,
            signed_contract: parse_optional_blob_json(row, "signed_contract")?,
            attestation: parse_optional_blob_json(row, "attestation")?,
            cancelled_at: parse_optional_datetime(row, "cancelled_at")?,
            contracted_at: parse_optional_datetime(row, "contracted_at")?,
            signed_at: parse_optional_datetime(row, "signed_at")?,
            escrow_funds_confirmed_at: parse_optional_datetime(row, "escrow_funds_confirmed_at")?,
            event_created_at: parse_optional_datetime(row, "event_created_at")?,
            entries_submitted_at: parse_optional_datetime(row, "entries_submitted_at")?,
            funding_broadcasted_at: parse_optional_datetime(row, "funding_broadcasted_at")?,
            funding_confirmed_at: parse_optional_datetime(row, "funding_confirmed_at")?,
            invoices_settled_at: parse_optional_datetime(row, "invoices_settled_at")?,
            funding_settled_at: parse_optional_datetime(row, "funding_settled_at")?,
            awaiting_attestation_at: parse_optional_datetime(row, "awaiting_attestation_at")?,
            expiry_broadcasted_at: parse_optional_datetime(row, "expiry_broadcasted_at")?,
            outcome_broadcasted_at: parse_optional_datetime(row, "outcome_broadcasted_at")?,
            delta_broadcasted_at: parse_optional_datetime(row, "delta_broadcasted_at")?,
            completed_at: parse_optional_datetime(row, "completed_at")?,
            failed_at: parse_optional_datetime(row, "failed_at")?,
            keymeld_keygen_completed_at: parse_optional_datetime(
                row,
                "keymeld_keygen_completed_at",
            )?,
            errors: parse_optional_blob_json(row, "errors")?.unwrap_or_default(),
            kind: queued::optional_column::<String>(row, "kind")?
                .map(|kind| {
                    CompetitionKind::parse(&kind).ok_or_else(|| sqlx::Error::ColumnDecode {
                        index: "kind".into(),
                        source: format!("unknown competition kind {kind}").into(),
                    })
                })
                .transpose()?
                .unwrap_or_default(),
            parent_id: queued::optional_column::<String>(row, "parent_id")?
                .map(|id| {
                    Uuid::parse_str(&id).map_err(|e| sqlx::Error::ColumnDecode {
                        index: "parent_id".into(),
                        source: Box::new(e),
                    })
                })
                .transpose()?,
            pool_index: queued::optional_column::<i64>(row, "pool_index")?
                .map(|index| {
                    u32::try_from(index).map_err(|e| sqlx::Error::ColumnDecode {
                        index: "pool_index".into(),
                        source: Box::new(e),
                    })
                })
                .transpose()?,
            pools_formed_at: queued::optional_column::<String>(row, "pools_formed_at")?
                .map(|at| {
                    OffsetDateTime::parse(&at, &time::format_description::well_known::Rfc3339)
                        .map_err(|e| sqlx::Error::ColumnDecode {
                            index: "pools_formed_at".into(),
                            source: Box::new(e),
                        })
                })
                .transpose()?,
            pools_finished_at: queued::optional_column::<String>(row, "pools_finished_at")?
                .map(|at| {
                    OffsetDateTime::parse(&at, &time::format_description::well_known::Rfc3339)
                        .map_err(|e| sqlx::Error::ColumnDecode {
                            index: "pools_finished_at".into(),
                            source: Box::new(e),
                        })
                })
                .transpose()?,
            name: queued::optional_column::<String>(row, "name")?,
            queue: None,
            kickoff_check: None,
            min_players_now: None,
        })
    }
}

#[derive(thiserror::Error, Debug, Serialize, Clone, Deserialize)]
pub enum CompetitionError {
    #[error("Failed to create transaction: {0}")]
    FailedCreateTransaction(String),
    #[error("Failed to create event on oracle: {0}")]
    FailedCreateEvent(String),
    #[error("Failed to submit entries to oracle: {0}")]
    FailedSubmitEntries(String),
    #[error("Failed to check escrow transaction: {0}")]
    FailedEscrowConfirmation(String),
    #[error("Failed to broadcast error: {0}")]
    FailedBroadcast(String),
    #[error("Failed to check funding confirmation: {0}")]
    FailedFundingConfirmation(String),
    #[error("Failed to settled funding invoices: {0}")]
    FailedFundingSettled(String),
    #[error("Failed to aggregate nonces: {0}")]
    FailedNonceAggregation(String),
    #[error("Failed to check attestation: {0}")]
    FailedCheckingAttestation(String),
    #[error("Competition expired: {0}")]
    Expired(String),
    #[error("Invalid state transition: {0}")]
    InvalidStateTransition(String),
    /// What its entries paid beyond the pot does not cover the game's costs at the kickoff fee
    /// rate, the rate is above the players' fee ceiling, or it has too few players for that
    /// rate. Every entry is refunded.
    #[error("Kickoff check failed: {0}")]
    KickoffCheckFailed(String),
}

/// A NOT NULL integer or COUNT column as `u64`, failing closed on NULL or a
/// negative value instead of silently reading zero.
fn parse_required_u64(row: &SqliteRow, column: &str) -> Result<u64, sqlx::Error> {
    let value: i64 = row.try_get(column)?;
    u64::try_from(value).map_err(|e| sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: Box::new(e),
    })
}

#[cfg(test)]
mod automatic_store_tests;
