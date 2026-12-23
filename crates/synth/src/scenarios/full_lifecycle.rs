use crate::client::competitions::{CreateCompetition, StreakRoundLine, StreakRoundPickRequest};
use crate::client::entries::{
    AddEntry, ApiRejection, CaptainPick, TicketRegistration, TicketStatus, ValueOption,
    WeatherChoices,
};
use crate::client::CoordinatorClient;
use crate::crypto;
use crate::crypto::keys::SynthUser;
use crate::db::SynthDb;
use crate::lnd::{Lnd, Tracked};
use crate::trail::{EntryPayment, EntryTrace, EscrowTerms, RouteHop};
use anyhow::{Context, Result};
use log::warn;
use rand::Rng;
use time::OffsetDateTime;
use uuid::Uuid;

use super::types::*;

/// Run staggered players through the funded competition lifecycle.
pub async fn run_full_lifecycle(
    client: &CoordinatorClient,
    db: &SynthDb,
    config: &ScenarioConfig,
) -> ScenarioResult {
    super::user_behavior::run(
        client,
        db,
        config,
        super::user_behavior::Scenario::FullLifecycle,
    )
    .await
}

pub(super) async fn create_competition(
    client: &CoordinatorClient,
    config: &ScenarioConfig,
) -> Result<Uuid> {
    // A test competition: kept off the oracle's public events list.
    create_single(client, config, config.users, true).await
}

/// A single competition of `seats` seats paying one winner, as every scenario but the queued
/// ones makes it.
pub(super) async fn create_single(
    client: &CoordinatorClient,
    config: &ScenarioConfig,
    seats: usize,
    unlisted: bool,
) -> Result<Uuid> {
    // start_observation_date must be far enough in the future for ticket purchases
    // (coordinator requires start_observation_date - 1min > now for ticket expiry)
    let times = config.competition_times(OffsetDateTime::now_utc());
    let competition = CreateCompetition {
        weather_name: config.weather_name.clone(),
        id: times.id,
        signing_date: times.signing,
        start_observation_date: times.start,
        end_observation_date: times.end,
        locations: config.stations.clone(),
        number_of_values_per_entry: config.values_per_entry(),
        number_of_places_win: 1.min(seats),
        total_allowed_entries: seats,
        entry_fee: config.entry_fee,
        coordinator_fee_basis_points: COORDINATOR_FEE_BASIS_POINTS,
        coordinator_fee_percentage: COORDINATOR_FEE_BASIS_POINTS / 100,
        total_competition_pool: config.entry_fee * seats,
        unlisted,
        scoring_rules: config.streak.map(|_| "streak".to_owned()),
        scoring_fields: config.scoring_fields.clone(),
        streak: config.streak,
    };

    let resp = client.create_competition(&competition).await?;
    Ok(resp.id)
}

/// The coordinator's cut of each entry that synth's competitions ask for: 3%.
pub(super) const COORDINATOR_FEE_BASIS_POINTS: u32 = 300;

/// How a scenario pays an entry's invoice.
pub(super) enum Payer<'a> {
    /// The coordinator settles it for us. Cannot fund an Arkade escrow, which ark-swapd pays.
    TestEndpoint,
    /// A real payment, which ark-swapd swaps into the entry's escrow.
    Lnd(&'a crate::lnd::Lnd),
}

/// A ticket and its private registration material, held only until registration.
pub(super) struct RequestedEntry {
    pub ticket: crate::client::entries::TicketResponse,
    entry_id: Uuid,
    ephemeral: crate::crypto::keys::EphemeralKey,
    payout_preimage: String,
    payout_choice: coordinator_core::PayoutRegistrationRequest,
}

/// The exact entry body can be retried to test duplicate submission safely.
pub(super) struct PreparedEntry {
    pub ticket: crate::client::entries::TicketResponse,
    pub entry: AddEntry,
    /// The ticket's policy is a queued competition's template, not a concrete contract.
    pub queued: bool,
    expected_stake: u64,
    max_ticket_fees: u64,
}

pub(super) async fn request_entry(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
    lightning_address: Option<&str>,
    step: &str,
    trace: &mut EntryTrace,
) -> Result<RequestedEntry> {
    // A step a restart cut short saved its entry key before asking for its ticket.
    let prior = crate::runner::prior_step(step).map(|row| {
        row.details_json
            .and_then(|json| serde_json::from_str::<EntryTrace>(&json).ok())
    });
    request_entry_resuming(
        client,
        user,
        competition_id,
        lightning_address,
        step,
        trace,
        prior,
    )
    .await
}

/// [`request_entry`], with `prior` Some for a step a restart cut short: the trace it saved, if
/// it can be read.
///
/// The entry id is the ticket request's idempotency key, and the entry key is derived from it,
/// so a player asking again for the ticket they hold unpaid must use the same entry id. The
/// coordinator refuses another entry key with `409` and releases the reservation. It refuses an
/// entry id too old to pay for now and releases the ticket held under it; the entry then starts
/// again under a new id.
pub(super) async fn request_entry_resuming(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
    lightning_address: Option<&str>,
    step: &str,
    trace: &mut EntryTrace,
    prior: Option<Option<EntryTrace>>,
) -> Result<RequestedEntry> {
    let saved = trace
        .key_derivation_id
        .or_else(|| {
            prior
                .as_ref()
                .and_then(Option::as_ref)
                .and_then(|saved| saved.key_derivation_id.or(saved.entry_id))
        })
        .or(trace.entry_id);
    let resumed = match saved {
        Some(entry_id) => Some(entry_id),
        // The step began before the restart without saving its key. A queued ticket's id is its
        // entry id: pay the oldest one the player holds rather than starting another.
        None if prior.is_some() => resumable_ticket(client, user, competition_id).await,
        None => None,
    };
    let entry_id = resumed.unwrap_or_else(Uuid::now_v7);
    match request_ticket_for(
        client,
        user,
        competition_id,
        lightning_address,
        step,
        trace,
        entry_id,
    )
    .await
    {
        Err(error)
            if resumed.is_some()
                && error
                    .downcast_ref::<ApiRejection>()
                    .is_some_and(ApiRejection::is_stale_entry_id) =>
        {
            warn!(
                "{}'s entry {entry_id} in competition {competition_id} was started too long ago \
                 to pay for now; starting it again: {error:#}",
                user.name
            );
            request_ticket_for(
                client,
                user,
                competition_id,
                lightning_address,
                step,
                trace,
                Uuid::now_v7(),
            )
            .await
        }
        requested => requested,
    }
}

/// Ask for the ticket of entry `entry_id`, whose entry key and payout choice are derived from
/// it, and record the ticket in `trace`.
async fn request_ticket_for(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
    lightning_address: Option<&str>,
    step: &str,
    trace: &mut EntryTrace,
    entry_id: Uuid,
) -> Result<RequestedEntry> {
    trace.key_derivation_id = Some(entry_id);
    trace.entry_id = Some(entry_id);
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    let ephemeral = user.derive_ephemeral_key(&entry_id)?;
    let (payout_preimage, payout_hash) =
        crypto::payout::generate_payout_pair(&ephemeral.secret_bytes);
    let payout_choice = coordinator_core::PayoutRegistrationRequest {
        entry_id,
        payout_hash,
        lightning_address: lightning_address.map(str::to_string),
        allow_invoice_fallback: true,
        release_entry_key_after_payment: true,
    };
    let ask = || {
        client.request_ticket(
            &user.nostr_keys,
            competition_id,
            &ephemeral.public_key,
            Some(payout_choice.clone()),
        )
    };
    let ticket = match ask().await {
        // An unpaid ticket reserved under a key this step no longer has. The coordinator released
        // it with the refusal, so the same request now gets a ticket.
        Err(error)
            if error
                .downcast_ref::<ApiRejection>()
                .is_some_and(ApiRejection::is_ticket_conflict) =>
        {
            warn!(
                "{}'s unpaid ticket in competition {competition_id} was reserved under another \
                 entry key; asking again with entry {entry_id}: {error:#}",
                user.name
            );
            ask().await
        }
        requested => requested,
    }
    .context("Failed to request ticket")?;
    ticket.check_price()?;
    trace.ticket_requested_at = Some(OffsetDateTime::now_utc());
    trace.ticket_id = Some(ticket.ticket_id);
    trace.amount_sats = Some(ticket.amount_sats);
    trace.payment_hash = Some(ticket.payment_hash.clone());
    trace.invoice = Some(ticket.payment_request.clone());
    trace.lightning_address = lightning_address.map(str::to_string);
    trace.escrow = escrow_terms(&ticket);
    trace.payment_started = Some(false);
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    Ok(RequestedEntry {
        ticket,
        entry_id,
        ephemeral,
        payout_preimage,
        payout_choice,
    })
}

/// The oldest unpaid ticket `user` holds in a queued competition: its id is the entry id the
/// entry key was derived from. None for a single competition, without one, or when the
/// coordinator cannot say.
async fn resumable_ticket(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
) -> Option<Uuid> {
    match client
        .unpaid_tickets(&user.nostr_keys, competition_id)
        .await
    {
        Ok(tickets) => tickets.first().map(|ticket| ticket.ticket_id),
        Err(error) => {
            warn!(
                "Cannot list {}'s unpaid tickets in competition {competition_id}; starting a new \
                 entry: {error:#}",
                user.name
            );
            None
        }
    }
}

// Keep registration's protocol context explicit, matching the surrounding actor helpers.
#[allow(clippy::too_many_arguments)]
pub(super) async fn register_entry(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
    config: &ScenarioConfig,
    user_index: usize,
    requested: RequestedEntry,
    step: &str,
    trace: &mut EntryTrace,
) -> Result<PreparedEntry> {
    let RequestedEntry {
        ticket,
        entry_id,
        ephemeral,
        payout_preimage,
        payout_choice,
    } = requested;
    if ticket.keymeld_session_id.is_some() && ticket.keymeld_registration.is_none() {
        anyhow::bail!("Ticket is missing authorized Keymeld registration context");
    }
    let (registration, consent) = match &ticket.keymeld_registration {
        Some(assignment) => {
            let prepared = crypto::keymeld::prepare_for_ticket(
                &ephemeral.private_key_hex,
                assignment,
                &payout_choice,
                *competition_id,
                ticket.ticket_id,
                &ticket.payment_hash,
                &payout_preimage,
            )
            .await?;
            (Some(prepared.registration), Some(prepared.consent))
        }
        None => (None, None),
    };
    // A queued entry is its ticket: it is submitted under the ticket's id.
    let entry_id = consent.map_or(entry_id, |consent| consent.entry_id);
    trace.entry_id = Some(entry_id);
    // Refund authorization must reach the coordinator before any payment leaves.
    if let Some(data) = &registration {
        client
            .register_ticket(
                &user.nostr_keys,
                competition_id,
                &ticket.ticket_id,
                &TicketRegistration {
                    ephemeral_pubkey: ephemeral.public_key.clone(),
                    encrypted_keymeld_private_key: data.encrypted_private_key.clone(),
                    keymeld_auth_pubkey: data.auth_pubkey.clone(),
                    keymeld_registration_context: data.context.clone(),
                    keymeld_escrow_policy: data.escrow_policy.clone(),
                },
            )
            .await
            .context("Failed to register the ticket before paying")?;
        trace.ticket_registered = true;
    }
    let (
        encrypted_keymeld_private_key,
        keymeld_auth_pubkey,
        keymeld_registration_context,
        keymeld_escrow_policy,
    ) = match registration {
        Some(data) => (
            Some(data.encrypted_private_key),
            Some(data.auth_pubkey),
            Some(data.context),
            data.escrow_policy,
        ),
        None => (None, None, None, None),
    };
    let (is_showdown, is_streak) = match (
        consent.and_then(|c| c.is_showdown),
        consent.and_then(|c| c.is_streak),
    ) {
        (Some(showdown), Some(streak)) => (showdown, streak),
        _ => {
            if config.streak.is_some() {
                (false, true)
            } else {
                let comp = client
                    .get_competition(competition_id)
                    .await
                    .context("Failed to read competition scoring rules before submitting entry")?;
                let rules = comp
                    .event_submission
                    .get("scoring_rules")
                    .and_then(serde_json::Value::as_str);
                (
                    matches!(rules, Some("showdown" | "showdown_adjusted")),
                    rules == Some("streak"),
                )
            }
        }
    };
    let expected_observations = if is_streak {
        Vec::new()
    } else {
        generate_predictions_for_fields(
            &config.stations,
            config.seed,
            user_index,
            config.window_shape(),
            config.scoring_fields.as_deref(),
            config.values_per_entry(),
        )
    };
    let captain = if is_showdown {
        pick_captain(&expected_observations, config.seed, user_index)
    } else {
        None
    };
    let entry = AddEntry {
        id: entry_id,
        ticket_id: ticket.ticket_id,
        ephemeral_pubkey: ephemeral.public_key,
        payout_hash: payout_choice.payout_hash,
        event_id: *competition_id,
        expected_observations,
        captain,
        encrypted_keymeld_private_key,
        keymeld_auth_pubkey,
        keymeld_registration_context,
        keymeld_escrow_policy,
    };
    trace.pending_submission = Some(entry.clone());
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    Ok(PreparedEntry {
        ticket,
        entry,
        queued: consent.is_some_and(|consent| consent.queued),
        expected_stake: u64::try_from(config.entry_fee).context("stake exceeds u64")?,
        max_ticket_fees: config.max_ticket_fees_sats,
    })
}

pub(super) async fn pay_entry(
    client: &CoordinatorClient,
    user: &SynthUser,
    competition_id: &Uuid,
    prepared: &PreparedEntry,
    payer: &Payer<'_>,
    step: &str,
    trace: &mut EntryTrace,
) -> Result<()> {
    if let Payer::Lnd(lnd) = payer {
        trace.payment_intent = Some(prepared.ticket.payment_intent(
            prepared.expected_stake,
            prepared.max_ticket_fees,
            lnd.network().await?,
        )?);
    }
    trace.payment_started = Some(true);
    // Persist both the ticket and the intent before payment: a restart can distinguish
    // an unpaid dropout from an interrupted Lightning request.
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    match payer {
        Payer::TestEndpoint => {
            client
                .test_settle_invoice(&prepared.ticket.ticket_id)
                .await
                .context("Failed to settle invoice")?;
            trace.settled_by_test_endpoint = true;
        }
        Payer::Lnd(lnd) => match lnd
            .pay(
                trace
                    .payment_intent
                    .as_ref()
                    .context("validated payment intent missing")?,
            )
            .await
        {
            Ok(paid) => trace.payment = Some(entry_payment(lnd, paid).await),
            // The entry invoice is a hold invoice: ark-swapd holds the HTLC until it has paid the
            // escrow, which can outlast the stream. Follow the payment on the node until it ends.
            Err(e) if crate::lnd::stream_cut_short(&e) => {
                warn!(
                    "entry payment for ticket {} still in flight when its stream ended: {e:#}",
                    prepared.ticket.ticket_id
                );
                let paid = follow_held_payment(lnd, &prepared.ticket).await?;
                trace
                    .payment_intent
                    .as_ref()
                    .context("validated payment intent missing")?
                    .verify_paid(&paid)?;
                trace.payment = Some(entry_payment(lnd, paid).await);
            }
            Err(e) => return Err(e.context("Failed to pay the entry invoice")),
        },
    }
    trace.paid = true;
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    // The coordinator sees the ticket paid once it finds the escrow VTXO, seconds after settling.
    for attempt in 0..=PAID_CHECKS {
        let status = client
            .check_ticket_status(&user.nostr_keys, competition_id, &prepared.ticket.ticket_id)
            .await
            .context("Failed to check ticket status")?;
        if status == TicketStatus::Paid || status == TicketStatus::Settled {
            return Ok(());
        }
        if attempt == PAID_CHECKS {
            anyhow::bail!(
                "Ticket {} still not paid after settle (status: {:?})",
                prepared.ticket.ticket_id,
                status
            );
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    unreachable!()
}

/// Ticket status checks, a second apart, before a settled entry that is still not paid fails.
const PAID_CHECKS: u32 = 60;

/// How often a held entry payment is looked up once its stream has ended.
const HELD_PAYMENT_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long past its invoice's expiry a held entry payment is followed. ark-swapd cancels an
/// open invoice a minute after it expires.
const HELD_PAYMENT_GRACE_SECS: u64 = 90;

/// How long a held entry payment is followed when its invoice gives no expiry, and at most.
const HELD_PAYMENT_DEFAULT_SECS: u64 = 600;
const HELD_PAYMENT_MAX_SECS: u64 = 30 * 60;

/// Follow an entry payment on the paying node, after its stream ended, until it succeeds or
/// fails, and at the latest until its invoice has expired.
async fn follow_held_payment(
    lnd: &Lnd,
    ticket: &crate::client::entries::TicketResponse,
) -> Result<crate::lnd::Paid> {
    let until = std::time::Instant::now()
        + held_payment_budget(&ticket.payment_request, std::time::SystemTime::now());
    loop {
        // A lookup cut off by a restart of the node or a dropped connection is tried again.
        let tracked = match lnd.track(&ticket.payment_hash).await {
            Ok(tracked) => tracked,
            Err(e) if std::time::Instant::now() < until => {
                warn!(
                    "look up the entry payment for ticket {}: {e:#}",
                    ticket.ticket_id
                );
                tokio::time::sleep(HELD_PAYMENT_POLL).await;
                continue;
            }
            Err(e) => return Err(e.context("Failed to follow the entry payment")),
        };
        match tracked {
            Tracked::Succeeded(paid) => return Ok(paid),
            Tracked::Failed => anyhow::bail!(
                "entry payment for ticket {} failed after its stream ended",
                ticket.ticket_id
            ),
            _ if std::time::Instant::now() < until => tokio::time::sleep(HELD_PAYMENT_POLL).await,
            other => anyhow::bail!(
                "entry payment for ticket {} still {other:?} after its invoice expired",
                ticket.ticket_id
            ),
        }
    }
}

/// How long to follow a held payment of `payment_request` from `now`: until the invoice has
/// expired, with a grace for the service to cancel it.
fn held_payment_budget(payment_request: &str, now: std::time::SystemTime) -> std::time::Duration {
    let expires_at = payment_request
        .parse::<lightning_invoice::Bolt11Invoice>()
        .ok()
        .and_then(|invoice| invoice.expires_at());
    let left = match expires_at {
        Some(at) => at.saturating_sub(
            now.duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default(),
        ),
        None => std::time::Duration::from_secs(HELD_PAYMENT_DEFAULT_SECS),
    };
    left.min(std::time::Duration::from_secs(HELD_PAYMENT_MAX_SECS))
        + std::time::Duration::from_secs(HELD_PAYMENT_GRACE_SECS)
}

pub(super) async fn submit_entry(
    client: &CoordinatorClient,
    user: &SynthUser,
    prepared: &PreparedEntry,
    step: &str,
    trace: &mut EntryTrace,
) -> Result<()> {
    trace.submission_attempts += 1;
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    let response = client
        .submit_entry(&user.nostr_keys, &prepared.entry)
        .await
        .context("Failed to submit entry")?;
    trace.entry_id = Some(response.id);
    trace.entry_submitted = true;
    trace.pending_submission = None;
    crate::runner::step_progress(step, serde_json::to_value(&*trace)?).await?;
    Ok(())
}

/// The terms of the ticket's Arkade escrow, from the payout policy the player signs. None for a
/// ticket without one.
fn escrow_terms(ticket: &crate::client::entries::TicketResponse) -> Option<EscrowTerms> {
    let policy = ticket
        .keymeld_registration
        .as_ref()?
        .payout_policy
        .as_deref()?;
    let policy: coordinator_core::keymeld::PayoutPolicy = serde_json::from_str(policy).ok()?;
    EscrowTerms::from_tap_tree(&policy.ark_escrow?.escrow_tap_tree)
}

/// How `lnd` paid an entry, naming the nodes it went through. A name it cannot look up is left
/// out rather than failing an entry that went through.
async fn entry_payment(lnd: &Lnd, paid: crate::lnd::Paid) -> EntryPayment {
    let payer = lnd.identity().await.unwrap_or_else(|e| {
        warn!("Cannot name the paying node: {e:#}");
        crate::lnd::NodeIdentity::default()
    });
    let mut route = Vec::new();
    for hop in paid.route {
        let alias = lnd.alias_of(&hop.pub_key).await.ok().flatten();
        route.push(RouteHop {
            chan_id: hop.chan_id,
            pubkey: hop.pub_key,
            alias,
        });
    }
    EntryPayment {
        payer_alias: payer.alias,
        payer_pubkey: payer.pubkey,
        preimage: paid.preimage,
        fee_msat: paid.fee_msat,
        route,
    }
}

/// A player's picks: over, par or under for each station and metric `shape` scores. Every
/// metric is drawn whatever the window, so a seed replays the same picks. A competition taking
/// fewer than all of them keeps `picks` of those, chosen by the same seed.
#[cfg(test)]
pub(super) fn generate_predictions(
    stations: &[String],
    seed: Option<u64>,
    user_index: usize,
    shape: WindowShape,
    picks: usize,
) -> Vec<WeatherChoices> {
    generate_predictions_for_fields(stations, seed, user_index, shape, None, picks)
}

/// Like [`generate_predictions`], supporting explicit `scoring_fields` across all 8 weather
/// metrics (drawing `Over`/`Par`/`Under` for numeric metrics and `Dry`/`Rain`/`Mix`/`Snow` for
/// categorical `precip_phase`). When `scoring_fields` is `None`, preserves the exact legacy
/// 3-metric draw order.
pub(super) fn generate_predictions_for_fields(
    stations: &[String],
    seed: Option<u64>,
    user_index: usize,
    shape: WindowShape,
    scoring_fields: Option<&[String]>,
    picks: usize,
) -> Vec<WeatherChoices> {
    use rand::SeedableRng;
    // Separate each user's picks from the timing RNG and from every other user.
    let mut rng = rand_chacha::ChaCha20Rng::seed_from_u64(
        seed.unwrap_or(0) ^ (user_index as u64).wrapping_mul(0x9e3779b97f4a7c15),
    );
    let has = |name: &str, default: bool| match scoring_fields {
        Some(fields) if !fields.is_empty() => fields.iter().any(|f| f == name),
        _ => default,
    };
    let [high_default, low_default, wind_default] = shape.scores();
    let wind = has("wind_speed", wind_default);
    let high = has("temp_high", high_default);
    let low = has("temp_low", low_default);
    let precip = has("precip_amt", false);
    let rain = has("rain_amt", false);
    let mix = has("mix_amt", false);
    let snow = has("snow_amt", false);
    let phase = has("precip_phase", false);
    let any_extra = precip || rain || mix || snow || phase;

    let mut choices: Vec<WeatherChoices> = stations
        .iter()
        .map(|station| {
            let mut pick_numeric = || match rng.random_range(0..3u8) {
                0 => Some(ValueOption::Over),
                1 => Some(ValueOption::Par),
                _ => Some(ValueOption::Under),
            };
            let (wind_speed, temp_high, temp_low) =
                (pick_numeric(), pick_numeric(), pick_numeric());
            let (precip_amt, rain_amt, mix_amt, snow_amt, precip_phase) = if any_extra {
                let p = pick_numeric().filter(|_| precip);
                let r = pick_numeric().filter(|_| rain);
                let m = pick_numeric().filter(|_| mix);
                let s = pick_numeric().filter(|_| snow);
                let phase_pick = match rng.random_range(0..4u8) {
                    0 => Some(ValueOption::Dry),
                    1 => Some(ValueOption::Rain),
                    2 => Some(ValueOption::Mix),
                    _ => Some(ValueOption::Snow),
                };
                (p, r, m, s, phase_pick.filter(|_| phase))
            } else {
                (None, None, None, None, None)
            };
            WeatherChoices {
                stations: station.clone(),
                wind_speed: wind_speed.filter(|_| wind),
                temp_high: temp_high.filter(|_| high),
                temp_low: temp_low.filter(|_| low),
                precip_amt,
                rain_amt,
                mix_amt,
                snow_amt,
                precip_phase,
            }
        })
        .collect();
    let mut slots: Vec<(usize, usize)> = choices
        .iter()
        .enumerate()
        .flat_map(|(index, choice)| {
            [
                &choice.wind_speed,
                &choice.temp_high,
                &choice.temp_low,
                &choice.precip_amt,
                &choice.rain_amt,
                &choice.mix_amt,
                &choice.snow_amt,
                &choice.precip_phase,
            ]
            .into_iter()
            .enumerate()
            .filter(|(_, pick)| pick.is_some())
            .map(move |(field, _)| (index, field))
        })
        .collect();
    if picks < slots.len() {
        use rand::seq::SliceRandom;
        slots.shuffle(&mut rng);
        for (index, field) in slots.into_iter().skip(picks) {
            let choice = &mut choices[index];
            match field {
                0 => choice.wind_speed = None,
                1 => choice.temp_high = None,
                2 => choice.temp_low = None,
                3 => choice.precip_amt = None,
                4 => choice.rain_amt = None,
                5 => choice.mix_amt = None,
                6 => choice.snow_amt = None,
                _ => choice.precip_phase = None,
            }
        }
    }
    choices
}

fn pick_captain(
    choices: &[WeatherChoices],
    seed: Option<u64>,
    user_index: usize,
) -> Option<CaptainPick> {
    let picks: Vec<CaptainPick> = choices
        .iter()
        .flat_map(|choice| {
            [
                ("temp_high", &choice.temp_high),
                ("temp_low", &choice.temp_low),
                ("wind_speed", &choice.wind_speed),
                ("precip_amt", &choice.precip_amt),
                ("rain_amt", &choice.rain_amt),
                ("mix_amt", &choice.mix_amt),
                ("snow_amt", &choice.snow_amt),
                ("precip_phase", &choice.precip_phase),
            ]
            .into_iter()
            .filter_map(move |(metric, value)| {
                value.as_ref().map(|_| CaptainPick {
                    target: choice.stations.clone(),
                    metric: metric.to_owned(),
                })
            })
        })
        .collect();
    if picks.is_empty() {
        return None;
    }
    let idx = (seed
        .unwrap_or(0)
        .wrapping_add(user_index as u64)
        .wrapping_mul(2654435761) as usize)
        % picks.len();
    Some(picks[idx].clone())
}

/// Deterministic `avoid_tail` Streak round pick (`not_under` or `not_over`) over the round's
/// calibrated lines, varying across users and rounds so synthetic pools exercise diverse picks.
pub(super) fn pick_streak_round(
    lines: &[StreakRoundLine],
    seed: Option<u64>,
    user_index: usize,
    round_number: u32,
) -> Option<(String, String, &'static str)> {
    if lines.is_empty() {
        return None;
    }
    let hash = seed
        .unwrap_or(0)
        .wrapping_add((user_index as u64).wrapping_mul(2_654_435_761))
        .wrapping_add(u64::from(round_number).wrapping_mul(40_503));
    let line = &lines[(hash as usize) % lines.len()];
    let prediction = if (hash >> 8) & 1 == 0 {
        "not_under"
    } else {
        "not_over"
    };
    Some((line.target.clone(), line.metric.clone(), prediction))
}

/// Exercises the weekly Streak pick flow once a Streak competition (or pool) reaches
/// `awaiting_attestation`: verifies the open round's lines, submits Round `round_number` picks
/// for each synth entry in that competition, verifies authenticated `/streak/me` reveals the
/// caller's pick while public `/streak` redacts open-round picks, and checks invalid station
/// rejection.
pub(super) async fn submit_streak_round_picks(
    client: &CoordinatorClient,
    users: &[SynthUser],
    competition_id: &Uuid,
    config: &ScenarioConfig,
    traces: &[EntryTrace],
    round_number: u32,
) -> Result<usize> {
    let public = client.get_streak_rounds(competition_id).await?;
    let expected_rounds = config.streak.map_or(0, |s| s.total_rounds);
    anyhow::ensure!(
        expected_rounds == 0 || public.rounds.len() == expected_rounds as usize,
        "streak competition {competition_id} returned {} rounds, expected {expected_rounds}",
        public.rounds.len()
    );
    let round = public
        .rounds
        .iter()
        .find(|r| r.round_number == round_number)
        .with_context(|| format!("round {round_number} missing for streak {competition_id}"))?;
    anyhow::ensure!(
        round.status == "open",
        "streak round {round_number} status is {:?}, expected \"open\"",
        round.status
    );
    anyhow::ensure!(
        !round.lines.is_empty(),
        "streak round {round_number} has no calibrated lines"
    );
    anyhow::ensure!(
        round.picks.is_empty(),
        "public /streak leaked {} open-round picks before lock",
        round.picks.len()
    );

    let mut submitted = 0usize;
    let mut first_checker: Option<(&SynthUser, Uuid, String, String, &'static str)> = None;
    for (idx, trace) in traces.iter().filter(|t| t.entry_submitted).enumerate() {
        let Some(entry_id) = trace.entry_id else {
            continue;
        };
        let Some(user) = users.iter().find(|u| u.name == trace.user) else {
            continue;
        };
        let (target, metric, prediction) =
            pick_streak_round(&round.lines, config.seed, idx, round_number)
                .context("round lines became empty")?;
        let resp = client
            .submit_streak_pick(
                &user.nostr_keys,
                competition_id,
                round_number,
                &StreakRoundPickRequest {
                    entry_id,
                    target: target.clone(),
                    metric: metric.clone(),
                    prediction: prediction.to_owned(),
                },
            )
            .await
            .with_context(|| format!("{} failed to submit round {round_number} pick", user.name))?;
        anyhow::ensure!(
            resp.entry_id == entry_id
                && resp.round_number == round_number
                && resp.target == target
                && resp.metric == metric
                && resp.prediction == prediction,
            "submitted streak pick response did not match request"
        );
        if first_checker.is_none() {
            first_checker = Some((user, entry_id, target, metric, prediction));
        }
        submitted += 1;
    }
    anyhow::ensure!(submitted > 0, "no synth entries submitted a streak pick");

    // Verify authenticated `/streak/me` shows the player's own open-round pick while public
    // `/streak` keeps open-round picks hidden, and invalid station picks are rejected.
    if let Some((user, entry_id, target, metric, prediction)) = first_checker {
        let mine = client
            .get_my_streak_rounds(&user.nostr_keys, competition_id)
            .await?;
        anyhow::ensure!(
            mine.my_entry_ids.contains(&entry_id),
            "/streak/me omitted caller's entry {entry_id}"
        );
        let my_round = mine
            .rounds
            .rounds
            .iter()
            .find(|r| r.round_number == round_number)
            .context("/streak/me omitted active round")?;
        anyhow::ensure!(
            my_round.picks.iter().any(|p| p.entry_id == entry_id
                && p.target == target
                && p.metric == metric
                && p.prediction == prediction),
            "/streak/me omitted caller's open-round pick"
        );
        let public_after = client.get_streak_rounds(competition_id).await?;
        let public_round = public_after
            .rounds
            .iter()
            .find(|r| r.round_number == round_number)
            .context("public /streak omitted active round")?;
        anyhow::ensure!(
            public_round.picks.is_empty(),
            "public /streak leaked open-round picks after submission"
        );
        let rejected = client
            .submit_streak_pick(
                &user.nostr_keys,
                competition_id,
                round_number,
                &StreakRoundPickRequest {
                    entry_id,
                    target: "XXXX".into(),
                    metric: "temp_high".into(),
                    prediction: "not_under".into(),
                },
            )
            .await;
        anyhow::ensure!(
            rejected.is_err(),
            "streak pick with unknown station XXXX was unexpectedly accepted"
        );
    }
    Ok(submitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlctix::bitcoin::hashes::{sha256, Hash};
    use dlctix::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    use std::time::{Duration, UNIX_EPOCH};

    /// A signed regtest invoice made at `created` (unix seconds) that expires `expiry` later.
    fn invoice(created: u64, expiry: u64) -> String {
        let secp = Secp256k1::new();
        let node_key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        InvoiceBuilder::new(Currency::Regtest)
            .description("entry".into())
            .payment_hash(sha256::Hash::from_byte_array([3; 32]))
            .payment_secret(PaymentSecret([7; 32]))
            .duration_since_epoch(Duration::from_secs(created))
            .min_final_cltv_expiry_delta(144)
            .expiry_time(Duration::from_secs(expiry))
            .amount_milli_satoshis(5_000_000)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &node_key))
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_held_payment_is_followed_until_its_invoice_has_expired() {
        let created = 1_790_000_000;
        let at = |secs| UNIX_EPOCH + Duration::from_secs(created + secs);
        let grace = Duration::from_secs(HELD_PAYMENT_GRACE_SECS);
        assert_eq!(
            held_payment_budget(&invoice(created, 600), at(100)),
            Duration::from_secs(500) + grace
        );
        // Past its expiry, only the grace for the service to cancel it is left.
        assert_eq!(held_payment_budget(&invoice(created, 600), at(700)), grace);
        assert_eq!(
            held_payment_budget(&invoice(created, 86_400), at(0)),
            Duration::from_secs(HELD_PAYMENT_MAX_SECS) + grace
        );
        assert_eq!(
            held_payment_budget("not an invoice", at(0)),
            Duration::from_secs(HELD_PAYMENT_DEFAULT_SECS) + grace
        );
    }

    #[test]
    fn pick_captain_selects_valid_picked_metric_and_varies_across_users() {
        let stations = vec!["KDEN".to_string(), "KJFK".to_string(), "KORD".to_string()];
        let mut captains = std::collections::BTreeSet::new();
        for user_index in 0..20 {
            let picks =
                generate_predictions(&stations, Some(42), user_index, WindowShape::FullDay, 9);
            let captain = pick_captain(&picks, Some(42), user_index)
                .expect("every non-empty Showdown card must get a Captain");
            let matches = picks.iter().any(|choice| {
                choice.stations == captain.target
                    && match captain.metric.as_str() {
                        "temp_high" => choice.temp_high.is_some(),
                        "temp_low" => choice.temp_low.is_some(),
                        "wind_speed" => choice.wind_speed.is_some(),
                        _ => false,
                    }
            });
            assert!(matches, "captain {captain:?} not in picks");
            captains.insert((captain.target, captain.metric));
        }
        assert!(
            captains.len() > 1,
            "simulated players should spread captains across picks"
        );
    }

    #[test]
    fn generate_predictions_for_fields_covers_precip_snow_and_categorical_phase() {
        let stations = vec![
            "KDEN".to_string(),
            "KJFK".to_string(),
            "KORD".to_string(),
            "KMSP".to_string(),
            "KBUF".to_string(),
        ];
        let fields: Vec<String> = [
            "temp_high",
            "temp_low",
            "wind_speed",
            "precip_amt",
            "snow_amt",
            "precip_phase",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut saw_phase = false;
        let mut saw_snow = false;
        let mut saw_precip = false;
        for user_index in 0..25 {
            let picks = generate_predictions_for_fields(
                &stations,
                Some(99),
                user_index,
                WindowShape::FullDay,
                Some(&fields),
                9,
            );
            let total: usize = picks
                .iter()
                .map(|c| {
                    [
                        &c.temp_high,
                        &c.temp_low,
                        &c.wind_speed,
                        &c.precip_amt,
                        &c.rain_amt,
                        &c.mix_amt,
                        &c.snow_amt,
                        &c.precip_phase,
                    ]
                    .into_iter()
                    .filter(|v| v.is_some())
                    .count()
                })
                .sum();
            assert_eq!(total, 9);
            for choice in &picks {
                assert!(choice.rain_amt.is_none() && choice.mix_amt.is_none());
                if let Some(phase) = &choice.precip_phase {
                    saw_phase = true;
                    assert!(matches!(
                        phase,
                        ValueOption::Dry | ValueOption::Rain | ValueOption::Mix | ValueOption::Snow
                    ));
                }
                if choice.snow_amt.is_some() {
                    saw_snow = true;
                }
                if choice.precip_amt.is_some() {
                    saw_precip = true;
                }
            }
            let captain = pick_captain(&picks, Some(99), user_index).expect("captain picked");
            assert!(fields.contains(&captain.metric));
        }
        assert!(saw_phase && saw_snow && saw_precip);
    }
}
