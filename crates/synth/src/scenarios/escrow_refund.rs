//! A competition that never fills must give every buy-in back.
//!
//! 1. Create a competition with room for more players than will enter, so it cannot fill.
//! 2. Enter with the players it has, each paying for real and naming where a refund goes.
//! 3. Wait for the competition to be cancelled, once its entry window closes unfilled.
//! 4. Wait for every ticket's refund to settle.
//!
//! This is the whole Arkade path end to end: a Lightning payment swapped into an escrow VTXO, an
//! escrow refunded into a swap after its locktime, Keymeld signing as the player, and the swap
//! service paying the player's Lightning Address.
//!
//! It needs two things a lifecycle run does not. Entries must be paid for real, because
//! `ark-swapd` funds the escrow from the payment and the coordinator holds no invoice to settle
//! itself. And the players need a Lightning Address that resolves publicly, because the enclave
//! checks a refund's invoice against the address's own provider before signing anything.

use std::time::Instant;

use anyhow::{Context, Result};
use log::info;
use time::OffsetDateTime;
use uuid::Uuid;

use super::types::*;
use crate::client::competitions::CreateCompetition;
use crate::client::CoordinatorClient;
use crate::crypto::keys::SynthUser;
use crate::db::SynthDb;
use crate::lnd::Lnd;

pub async fn run_escrow_refund(
    client: &CoordinatorClient,
    db: &SynthDb,
    config: &ScenarioConfig,
) -> ScenarioResult {
    super::user_behavior::run(
        client,
        db,
        config,
        super::user_behavior::Scenario::EscrowRefund,
    )
    .await
}

pub(super) fn refund_address(config: &ScenarioConfig) -> Result<String> {
    config.lightning_address.clone().context(
        "set lightning_address: a refund pays the player's own address, and the \
         enclave resolves it before signing",
    )
}

pub(super) fn payer(config: &ScenarioConfig) -> Result<Lnd> {
    let lnd = config.lnd.as_ref().context(
        "set lnd: an escrow is funded by ark-swapd swapping a real payment, so entries \
         cannot be settled through the coordinator's test endpoint",
    )?;
    Lnd::new(lnd)
}

/// A competition with one more seat than the scenario fills, so it expires unfilled.
pub(super) async fn create_competition(
    client: &CoordinatorClient,
    config: &ScenarioConfig,
) -> Result<Uuid> {
    let times = config.competition_times(OffsetDateTime::now_utc());
    let seats = config.users + 1;
    let competition = CreateCompetition {
        weather_name: None,
        id: times.id,
        signing_date: times.signing,
        start_observation_date: times.start,
        end_observation_date: times.end,
        locations: config.stations.clone(),
        number_of_values_per_entry: config.values_per_entry(),
        number_of_places_win: 1,
        total_allowed_entries: seats,
        entry_fee: config.entry_fee,
        coordinator_fee_basis_points: 300,
        coordinator_fee_percentage: 3,
        total_competition_pool: config.entry_fee * seats,
        // A test competition: kept off the oracle's public events list.
        unlisted: true,
        scoring_rules: None,
        scoring_fields: None,
        streak: None,
    };
    Ok(client.create_competition(&competition).await?.id)
}

/// Wait for a ticket's refund to settle, which is the swap service claiming what it paid for.
///
/// An escrow can be refunded only once its refund leaf opens at `refund_at` (UNIX seconds),
/// shortly after the competition closed, so the wait lasts until then and `refund_timeout_secs`
/// more, looking once a minute until it opens.
pub(super) async fn wait_for_refund(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
    ticket_id: &Uuid,
    refund_at: Option<i64>,
    config: &ScenarioConfig,
) -> Result<serde_json::Value> {
    let timeout = std::time::Duration::from_secs(config.refund_timeout_secs);
    let until_open = refund_at
        .and_then(|at| OffsetDateTime::from_unix_timestamp(at).ok())
        .map(|at| {
            (at - OffsetDateTime::now_utc())
                .max(time::Duration::ZERO)
                .unsigned_abs()
        })
        .unwrap_or_default();
    let opens = Instant::now() + until_open;
    let deadline = opens + timeout;
    let mut last = None;
    while Instant::now() < deadline {
        let refund = client
            .check_ticket_refund(&user.nostr_keys, competition_id, ticket_id)
            .await?;
        if let Some(refund) = refund {
            if refund.state == "settled" {
                info!(
                    "  {} refunded {} sats in {}",
                    user.name,
                    refund.paid_sats,
                    refund
                        .ark_txid
                        .as_deref()
                        .unwrap_or("an Arkade transaction")
                );
                return Ok(serde_json::json!({
                    "paid_sats": refund.paid_sats,
                    "ark_txid": refund.ark_txid,
                }));
            }
            last = Some(refund.state);
        }
        let poll = std::time::Duration::from_secs(config.poll_interval_secs);
        let wait = if Instant::now() < opens {
            poll.max(std::time::Duration::from_secs(60))
                .min(opens.saturating_duration_since(Instant::now()))
        } else {
            poll
        };
        tokio::time::sleep(wait).await;
    }
    anyhow::bail!(
        "the refund of {}'s ticket stopped at {}",
        user.name,
        last.as_deref().unwrap_or("nothing")
    )
}
