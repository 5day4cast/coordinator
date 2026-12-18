use super::auth::create_auth_header;
use super::CoordinatorClient;
use anyhow::{Context, Result};
use coordinator_core::RegistrationAssignment;
use keymeld_sdk::types::RegistrationContext;
use nostr::Keys;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// A protocol rejection, distinct from a network, decoding, or server failure.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[error("HTTP {status}: {message}")]
pub struct ApiRejection {
    pub status: u16,
    pub message: String,
}

impl ApiRejection {
    fn new(status: reqwest::StatusCode, body: String) -> Self {
        let message = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(|error| error.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or(body);
        Self {
            status: status.as_u16(),
            message,
        }
    }

    pub fn is_no_capacity(&self) -> bool {
        self.status == 400
            && matches!(
                self.message.as_str(),
                "No ticket available for competition"
                    | "Competition full, total_allowed_entries matches total_entries"
            )
    }

    /// The competition closed to new entries, as it does once every seat is filled.
    pub fn is_entries_closed(&self) -> bool {
        self.status == 400 && self.message == "Competition is no longer accepting entries"
    }

    /// The player's unpaid ticket was reserved under another entry key or payout choice. The
    /// coordinator released that reservation, so asking again gets a ticket.
    pub fn is_ticket_conflict(&self) -> bool {
        self.status == 409
    }

    /// The entry was started too long ago for its ticket to be paid for now. The coordinator
    /// released any unpaid ticket held under it, so the entry starts again under a new id.
    pub fn is_stale_entry_id(&self) -> bool {
        self.status == 400
            && self.message
                == "the entry id is too old or from the future; start the entry again for a new one"
    }

    /// A paid ticket's entry was not made within the hour its entry id allows; the ticket waits
    /// for its refund.
    pub fn is_entry_window_passed(&self) -> bool {
        self.status == 400
            && self.message
                == "This entry was started over an hour ago, so it can no longer be finished; its \
                    entry fee will be refunded"
    }
}

/// A ticket the player holds unpaid in a queued competition. Its id is its entry's id, from
/// which the entry key is derived.
#[derive(Debug, Clone, Deserialize)]
pub struct UnpaidTicket {
    pub ticket_id: Uuid,
}

pub enum EntrySubmission {
    Accepted(EntryResponse),
    Rejected(ApiRejection),
}

/// Request body for requesting a competition ticket
#[derive(Debug, Clone, Serialize)]
pub struct TicketRequest {
    pub btc_pubkey: String,
    pub payout: Option<coordinator_core::PayoutRegistrationRequest>,
}

/// A ticket's refund, as the coordinator reports it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketRefund {
    /// minted, submitting, submitted, paid, or settled.
    pub state: String,
    pub paid_sats: u64,
    pub ark_txid: Option<String>,
    /// The invoice the refund pays, and its hash. Older coordinators leave them out.
    #[serde(default)]
    pub invoice: Option<String>,
    #[serde(default)]
    pub payment_hash: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    pub updated_at: i64,
    /// An operator wrote the refund off: it will not finish, and is no longer owed. Older
    /// coordinators leave it out.
    #[serde(default)]
    pub written_off: bool,
}

/// Response from requesting a ticket
#[derive(Debug, Clone, Deserialize)]
pub struct TicketResponse {
    pub ticket_id: Uuid,
    pub payment_request: String,
    pub payment_hash: String,
    pub amount_sats: u64,
    /// The price line by line. Coordinators from before the network fee leave these out.
    #[serde(default)]
    pub entry_fee_sats: Option<u64>,
    #[serde(default)]
    pub coordinator_fee_sats: Option<u64>,
    #[serde(default)]
    pub network_fee_sats: Option<u64>,
    #[serde(default)]
    pub ticket_price_sats: Option<u64>,
    pub keymeld_user_id: Uuid,
    pub keymeld_gateway_url: Option<String>,
    pub keymeld_session_id: Option<String>,
    pub keymeld_enclave_public_key: Option<String>,
    pub keymeld_registration: Option<RegistrationAssignment>,
}

impl TicketResponse {
    /// Bind the ticket's signed principal and hash to the locally configured stake and fee cap.
    pub fn payment_intent(
        &self,
        expected_stake: u64,
        max_fees: u64,
        network: lightning_invoice::Currency,
    ) -> Result<crate::payment::ValidatedInvoice> {
        self.check_price()?;
        if let Some(stake) = self.entry_fee_sats {
            anyhow::ensure!(
                stake == expected_stake,
                "ticket stake differs from the planned competition"
            );
        }
        anyhow::ensure!(
            self.amount_sats >= expected_stake,
            "ticket is smaller than the planned stake"
        );
        let budget = expected_stake
            .checked_add(max_fees)
            .context("ticket budget overflow")?;
        crate::payment::ValidatedInvoice::validate(
            &self.payment_request,
            Some(&self.payment_hash),
            self.amount_sats,
            budget,
            network,
        )
    }

    /// Check the ticket's price as a wallet does before paying: its lines add up to what the
    /// invoice charges, and its escrow may pay out no more than the ticket above the stake. The
    /// network fee is the coordinator's to set; it is fixed on the ticket when issued.
    pub fn check_price(&self) -> Result<()> {
        let entry_fee =
            match (
                self.entry_fee_sats,
                self.coordinator_fee_sats,
                self.network_fee_sats,
                self.ticket_price_sats,
            ) {
                (None, None, None, None) => None,
                (Some(entry), Some(coordinator), Some(network), Some(price)) => {
                    anyhow::ensure!(
                    entry.checked_add(coordinator).and_then(|v| v.checked_add(network))
                        == Some(price)
                        && price == self.amount_sats,
                    "Ticket price lines do not add up to its invoice: {entry} + {coordinator} + \
                     {network} for {price}, invoiced at {}",
                    self.amount_sats
                );
                    Some(entry)
                }
                _ => anyhow::bail!("Ticket price has only some of its lines"),
            };
        let escrow = self
            .keymeld_registration
            .as_ref()
            .and_then(|assignment| assignment.payout_policy.as_deref())
            .map(serde_json::from_str::<coordinator_core::keymeld::PayoutPolicy>)
            .transpose()?
            .and_then(|policy| policy.ark_escrow);
        if let (Some(escrow), Some(entry_fee)) = (escrow, entry_fee) {
            anyhow::ensure!(
                escrow.max_fee_sats.checked_add(entry_fee).is_some_and(|total| total <= self.amount_sats),
                "The escrow may pay out {} sats beyond the {entry_fee} sat stake of a {} sat ticket",
                escrow.max_fee_sats,
                self.amount_sats
            );
        }
        Ok(())
    }
}

/// Weather prediction choices for an entry
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WeatherChoices {
    pub stations: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wind_speed: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_high: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_low: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precip_amt: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rain_amt: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix_amt: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snow_amt: Option<ValueOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precip_phase: Option<ValueOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ValueOption {
    Over,
    Par,
    Under,
    Dry,
    Rain,
    Mix,
    Snow,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaptainPick {
    pub target: String,
    pub metric: String,
}

/// Request body for submitting an entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddEntry {
    pub id: Uuid,
    pub ticket_id: Uuid,
    pub ephemeral_pubkey: String,
    pub payout_hash: String,
    pub event_id: Uuid,
    pub expected_observations: Vec<WeatherChoices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain: Option<CaptainPick>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted_keymeld_private_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keymeld_auth_pubkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keymeld_registration_context: Option<RegistrationContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keymeld_escrow_policy: Option<coordinator_core::keymeld::SignedEscrowPolicy>,
}

/// The Keymeld registration a player sends for their ticket before paying for it, so the ticket
/// can be refunded even if it is never used for an entry.
#[derive(Debug, Clone, Serialize)]
pub struct TicketRegistration {
    pub ephemeral_pubkey: String,
    pub encrypted_keymeld_private_key: String,
    pub keymeld_auth_pubkey: String,
    pub keymeld_registration_context: RegistrationContext,
    pub keymeld_escrow_policy: Option<coordinator_core::keymeld::SignedEscrowPolicy>,
}

/// Entry response from the API
#[derive(Debug, Clone, Deserialize)]
pub struct EntryResponse {
    pub id: Uuid,
    pub event_id: Uuid,
    pub ticket_id: Uuid,
    pub pubkey: String,
    pub ephemeral_pubkey: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub signed_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub paid_at: Option<OffsetDateTime>,
    /// When the latest payout was sent, or completed; the coordinator does not say which.
    #[serde(with = "time::serde::rfc3339::option")]
    pub paid_out_at: Option<OffsetDateTime>,
    /// The invoice the latest payout paid.
    #[serde(default)]
    pub payout_ln_invoice: Option<String>,
}

/// Ticket status from the coordinator API
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub enum TicketStatus {
    Created,
    Reserved,
    Paid,
    Settled,
    Used,
    Expired,
    Cancelled,
}

/// Payout authorization context returned by
/// `GET /api/v1/competitions/{competitionId}/entries/{entryId}/payout-authorization`.
#[derive(Debug, Clone, Deserialize)]
pub struct PayoutAuthorizationInfo {
    pub keygen_session_id: String,
    pub user_id: Uuid,
    pub competition_id: Uuid,
    pub entry_id: Uuid,
    pub contract_digest: String,
    pub amount_msat: u64,
    pub automatic_lightning_address: Option<String>,
    pub allow_invoice_fallback: bool,
    pub status: String,
}

/// Request body for `POST /api/v1/competitions/{competitionId}/entries/{entryId}/payout-authorization`.
#[derive(Debug, Clone, Serialize)]
pub struct InvoiceFallbackRequest {
    pub invoice: String,
    pub authorization: coordinator_escrow::payout_protocol::SignedInvoiceAuthorization,
}

impl CoordinatorClient {
    /// Request a competition ticket (requires Nostr auth)
    pub async fn request_ticket(
        &self,
        keys: &Keys,
        competition_id: &Uuid,
        btc_pubkey: &str,
        payout: Option<coordinator_core::PayoutRegistrationRequest>,
    ) -> Result<TicketResponse> {
        let url = format!(
            "{}/api/v1/competitions/{}/ticket",
            self.base_url(),
            competition_id
        );

        let body = TicketRequest {
            btc_pubkey: btc_pubkey.to_string(),
            payout,
        };

        let body = serde_json::to_vec(&body)?;
        let auth = create_auth_header(keys, "POST", &url, Some(&body)).await?;

        let resp = self
            .http()
            .post(&url)
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .context("Failed to request ticket")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiRejection::new(status, body).into());
        }

        resp.json().await.context("Failed to parse ticket response")
    }

    /// Send the ticket's Keymeld registration, before paying for it (requires Nostr auth).
    pub async fn register_ticket(
        &self,
        keys: &Keys,
        competition_id: &Uuid,
        ticket_id: &Uuid,
        registration: &TicketRegistration,
    ) -> Result<()> {
        let url = format!(
            "{}/api/v1/competitions/{}/tickets/{}/registration",
            self.base_url(),
            competition_id,
            ticket_id
        );
        let body = serde_json::to_vec(registration)?;
        let auth = create_auth_header(keys, "POST", &url, Some(&body)).await?;
        let resp = self
            .http()
            .post(&url)
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .context("Failed to register the ticket")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Register ticket failed ({}): {}", status, body);
        }
        Ok(())
    }

    /// The player's unpaid tickets in a queued competition, oldest entry first. Empty for a
    /// single competition (requires Nostr auth).
    pub async fn unpaid_tickets(
        &self,
        keys: &Keys,
        competition_id: &Uuid,
    ) -> Result<Vec<UnpaidTicket>> {
        let url = format!(
            "{}/api/v1/competitions/{}/tickets/unpaid",
            self.base_url(),
            competition_id
        );
        let auth = create_auth_header(keys, "GET", &url, None).await?;
        let resp = self
            .http()
            .get(&url)
            .header("Authorization", auth)
            .send()
            .await
            .context("Failed to list unpaid tickets")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("List unpaid tickets failed ({}): {}", status, body);
        }
        resp.json()
            .await
            .context("Failed to parse unpaid tickets response")
    }

    /// Check ticket payment status
    pub async fn check_ticket_status(
        &self,
        keys: &Keys,
        competition_id: &Uuid,
        ticket_id: &Uuid,
    ) -> Result<TicketStatus> {
        let url = format!(
            "{}/api/v1/competitions/{}/tickets/{}/status",
            self.base_url(),
            competition_id,
            ticket_id
        );

        let resp = super::retry_transport(3, || async {
            let auth = create_auth_header(keys, "GET", &url, None).await?;
            anyhow::Ok(
                self.http()
                    .get(&url)
                    .header("Authorization", auth)
                    .send()
                    .await?,
            )
        })
        .await
        .context("Failed to check ticket status")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Check ticket status failed ({}): {}", status, body);
        }

        resp.json()
            .await
            .context("Failed to parse ticket status response")
    }

    /// Where a ticket's refund has got to, if its competition never kicked off.
    pub async fn check_ticket_refund(
        &self,
        keys: &Keys,
        competition_id: &Uuid,
        ticket_id: &Uuid,
    ) -> Result<Option<TicketRefund>> {
        let url = format!(
            "{}/api/v1/competitions/{}/tickets/{}/refund",
            self.base_url(),
            competition_id,
            ticket_id
        );

        let resp = super::retry_transport(3, || async {
            let auth = create_auth_header(keys, "GET", &url, None).await?;
            anyhow::Ok(
                self.http()
                    .get(&url)
                    .header("Authorization", auth)
                    .send()
                    .await?,
            )
        })
        .await
        .context("Failed to check ticket refund")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("Check ticket refund failed ({}): {}", status, body);
        }

        resp.json()
            .await
            .context("Failed to parse ticket refund response")
    }

    /// Submit an entry (requires Nostr auth)
    pub async fn submit_entry(&self, keys: &Keys, entry: &AddEntry) -> Result<EntryResponse> {
        match self.attempt_submit_entry(keys, entry).await? {
            EntrySubmission::Accepted(entry) => Ok(entry),
            EntrySubmission::Rejected(error) => Err(error.into()),
        }
    }

    /// Negative scenarios must inspect a real rejection, never count a transport error
    /// or an unreadable successful response as proof that an entry was refused.
    pub async fn attempt_submit_entry(
        &self,
        keys: &Keys,
        entry: &AddEntry,
    ) -> Result<EntrySubmission> {
        let url = format!("{}/api/v1/entries", self.base_url());

        let body = serde_json::to_vec(entry)?;
        let auth = create_auth_header(keys, "POST", &url, Some(&body)).await?;

        let resp = self
            .http()
            .post(&url)
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .context("Failed to submit entry")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Ok(EntrySubmission::Rejected(ApiRejection::new(status, body)));
        }

        Ok(EntrySubmission::Accepted(
            resp.json()
                .await
                .context("Failed to parse entry response")?,
        ))
    }

    /// A player's entries in each of `competitions`, asked for one competition at a time: the
    /// narrowest list the coordinator serves. A player's whole list grows with every competition
    /// they ever entered, to a megabyte and more.
    pub async fn list_entries_in(
        &self,
        keys: &Keys,
        competitions: &[Uuid],
    ) -> Result<Vec<EntryResponse>> {
        let mut entries = Vec::new();
        for id in competitions {
            let listed = self.list_entries(keys, Some(id)).await?;
            // A coordinator that does not know the filter sends every entry.
            entries.extend(listed.into_iter().filter(|entry| entry.event_id == *id));
        }
        Ok(entries)
    }

    /// List entries for a user (requires Nostr auth)
    pub async fn list_entries(
        &self,
        keys: &Keys,
        competition_id: Option<&Uuid>,
    ) -> Result<Vec<EntryResponse>> {
        let query = competition_id
            .map(|id| vec![("event_id", id.to_string())])
            .unwrap_or_default();
        self.list_page("entries", &query, Some(keys)).await
    }

    /// Fetch payout authorization metadata for an entry (requires Nostr auth).
    pub async fn get_payout_authorization(
        &self,
        keys: &Keys,
        competition_id: Uuid,
        entry_id: Uuid,
    ) -> Result<PayoutAuthorizationInfo> {
        let url = format!(
            "{}/api/v1/competitions/{competition_id}/entries/{entry_id}/payout-authorization",
            self.base_url()
        );
        let auth = create_auth_header(keys, "GET", &url, None).await?;
        let resp = self
            .http()
            .get(&url)
            .header("Authorization", auth)
            .send()
            .await
            .context("Failed to fetch payout authorization")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiRejection::new(status, body).into());
        }
        resp.json()
            .await
            .context("Failed to parse payout authorization response")
    }

    /// Submit a player-authorized fallback invoice for an entry payout or expiry refund.
    pub async fn submit_invoice_fallback(
        &self,
        keys: &Keys,
        competition_id: Uuid,
        entry_id: Uuid,
        request: &InvoiceFallbackRequest,
    ) -> Result<Uuid> {
        let url = format!(
            "{}/api/v1/competitions/{competition_id}/entries/{entry_id}/payout-authorization",
            self.base_url()
        );
        let body = serde_json::to_vec(request)?;
        let auth = create_auth_header(keys, "POST", &url, Some(&body)).await?;
        let resp = self
            .http()
            .post(&url)
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .context("Failed to submit invoice fallback")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiRejection::new(status, body).into());
        }
        resp.json()
            .await
            .context("Failed to parse invoice fallback response")
    }
}

#[cfg(test)]
mod ticket_price_tests {
    use super::*;

    fn ticket(value: serde_json::Value) -> TicketResponse {
        let mut base = serde_json::json!({
            "ticket_id": Uuid::nil(),
            "payment_request": "lnbc1",
            "payment_hash": "00",
            "amount_sats": 5_300,
            "keymeld_user_id": Uuid::nil(),
            "keymeld_gateway_url": null,
            "keymeld_session_id": null,
            "keymeld_enclave_public_key": null,
            "keymeld_registration": null,
        });
        base.as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn priced(network: u64, amount: u64) -> TicketResponse {
        ticket(serde_json::json!({
            "amount_sats": amount,
            "entry_fee_sats": 5_000,
            "coordinator_fee_sats": 250,
            "network_fee_sats": network,
            "ticket_price_sats": 5_250 + network,
        }))
    }

    #[test]
    fn a_ticket_with_a_network_fee_is_paid_at_its_full_price() {
        priced(50, 5_300).check_price().unwrap();
        priced(0, 5_250).check_price().unwrap();
        // An older coordinator sends no lines.
        ticket(serde_json::json!({})).check_price().unwrap();
    }

    #[test]
    fn price_lines_that_do_not_add_up_are_refused() {
        assert!(priced(50, 5_250).check_price().is_err());
        assert!(priced(50, 5_301).check_price().is_err());
        assert!(ticket(serde_json::json!({ "network_fee_sats": 50 }))
            .check_price()
            .is_err());
    }
}
