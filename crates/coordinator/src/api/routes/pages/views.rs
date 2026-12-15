//! Builders that project rich server/domain/Bitcoin structs (`Competition`, `bitcoin::Transaction`,
//! `FundsPage`) into pure template view models for `coordinator-templates`.

use bitcoin::{hex::DisplayHex, Transaction};
use coordinator_core::admin_reports::funds::{
    FundsCompetitionView, FundsPage, FundsPageView, FundsPoolLink, FundsQueueView, FundsTicket,
    FundsTicketFlowView, TxDiagramView,
};
use time::OffsetDateTime;

use crate::{
    domain::{
        admin_funds::invoice_sats as parse_invoice_sats,
        leaderboard::{phase_of, Phase},
        winner_payout_sats, Competition, CompetitionKind, RefundProgress,
    },
    templates::{
        format,
        pages::competitions::{CompetitionView, FundingView, Queue},
    },
};

/// Build the pure template view of `competition`. One read without its contract, as the lists
/// read them, says nothing about a returned pot until [`add_competition_contract`] is given the
/// whole competition.
pub fn competition_view(competition: &Competition, now: OffsetDateTime) -> CompetitionView {
    let event = &competition.event_submission;
    let phase = phase_of(competition, now);
    let queue = Queue::of(competition);
    let can_enter = phase == Phase::Upcoming
        && match &queue {
            Queue::Single => competition.total_entries < event.total_allowed_entries as u64,
            Queue::Queued(queue) => {
                queue.pools.is_empty()
                    && queue
                        .max_entries
                        .is_none_or(|max| queue.taken(competition.total_entries) < max)
            }
            // A pool's players come from its competition's queue.
            Queue::Pool(_) => false,
        };
    let mut view = CompetitionView {
        id: competition.id.to_string(),
        phase,
        start: event.start_observation_date,
        end: event.end_observation_date,
        signing: event.signing_date,
        expiry: competition
            .event_announcement
            .as_ref()
            .and_then(|announcement| announcement.expiry)
            // Below this, a locktime is a block height, not a time.
            .filter(|expiry| *expiry >= 500_000_000)
            .and_then(|expiry| OffsetDateTime::from_unix_timestamp(i64::from(expiry)).ok()),
        entry_fee: event.entry_fee as u64,
        ticket_price: competition.calculate_invoice_amount(),
        network_fee: None,
        service_fee_percent: event.coordinator_fee.to_string(),
        total_pool: event.total_competition_pool as u64,
        total_entries: competition.total_entries,
        total_allowed_entries: event.total_allowed_entries as u64,
        paid_places: event.number_of_places_win as u64,
        can_enter,
        number_of_values_per_entry: event.number_of_values_per_entry,
        max_entries_per_player: event.max_entries_per_player,
        name: competition.name.clone(),
        locations: event.locations.clone(),
        scoring_rules: event.scoring_rules(),
        metrics: event.metrics(),
        window_shape: event
            .scoring_fields
            .as_ref()
            .and_then(|_| event.window_shape()),
        refunds: RefundProgress::default(),
        pot_refunded: false,
        refund_shares: None,
        queue,
        unlisted: !competition.is_listed(),
        funding: None,
        streak: event.streak,
    };
    add_competition_contract(&mut view, competition);
    view
}

/// Populate the funding output that funded the contract, once broadcast, linked to `explorer`.
pub fn add_competition_funding(
    view: &mut CompetitionView,
    competition: &Competition,
    explorer: &str,
) {
    view.funding = competition
        .funding_outpoint
        .filter(|_| competition.funding_broadcasted_at.is_some())
        .map(|outpoint| FundingView {
            outpoint: outpoint.to_string(),
            url: format::tx_url(explorer, &outpoint.txid.to_string()),
        });
}

/// Populate whether the pot went back to every entry, and in what shares, from the contract.
pub fn add_competition_contract(view: &mut CompetitionView, competition: &Competition) {
    view.pot_refunded = view.phase == Phase::Scored && competition.refunds_every_entry();
    view.refund_shares = (view.pot_refunded || view.phase == Phase::Expired)
        .then(|| refund_shares(competition, view.phase))
        .flatten();
}

fn refund_shares(competition: &Competition, phase: Phase) -> Option<Vec<u64>> {
    let params = competition.contract_parameters.as_ref()?;
    let outcome = if phase == Phase::Expired {
        dlctix::Outcome::Expiry
    } else {
        competition.get_current_outcome().ok()?
    };
    if params.players.is_empty() {
        return None;
    }
    params
        .players
        .iter()
        .map(|player| winner_payout_sats(params, &outcome, &player.pubkey).ok())
        .collect()
}

/// Decode a Bitcoin transaction into a pure template diagram view, deriving fees only from
/// verified PSBT or previous-transaction outputs.
pub fn tx_diagram_view(
    tx: &Transaction,
    network: &str,
    status: &str,
    psbt: Option<&str>,
    previous: Option<&Transaction>,
) -> TxDiagramView {
    let txid = tx.compute_txid();
    let psbt = psbt
        .and_then(|text| text.parse::<bitcoin::Psbt>().ok())
        .filter(|p| p.unsigned_tx.compute_txid() == txid);
    let psbt_outputs: Vec<_> = psbt
        .as_ref()
        .map(|p| {
            p.iter_funding_utxos()
                .map(|out| out.ok().cloned())
                .collect()
        })
        .unwrap_or_default();
    let inputs: Vec<_> = tx
        .input
        .iter()
        .enumerate()
        .map(|(index, input)| {
            psbt_outputs.get(index).cloned().flatten().or_else(|| {
                previous
                    .filter(|p| p.compute_txid() == input.previous_output.txid)
                    .and_then(|p| p.output.get(input.previous_output.vout as usize))
                    .cloned()
            })
        })
        .collect();
    let outputs: u64 = tx.output.iter().map(|o| o.value.to_sat()).sum();
    let total_input = inputs.iter().try_fold(0_u64, |total, output| {
        total.checked_add(output.as_ref()?.value.to_sat())
    });
    let fee = total_input.and_then(|total| total.checked_sub(outputs));
    let network = network.parse::<bitcoin::Network>().ok();
    let record = serde_json::json!({
        "txid": txid.to_string(),
        "status": status,
        "version": tx.version.0,
        "lock_time": tx.lock_time.to_consensus_u32(),
        "size_bytes": tx.total_size(),
        "vsize": tx.vsize(),
        "signals_rbf": tx.is_explicitly_rbf(),
        "input_sats": total_input,
        "output_sats": outputs,
        "fee_sats": fee,
        "fee_sat_vb": fee.map(|fee| fee as f64 / tx.vsize() as f64),
        "inputs": tx.input.iter().enumerate().map(|(index, input)| serde_json::json!({
            "previous_output": input.previous_output.to_string(),
            "value_sats": inputs[index].as_ref().map(|out| out.value.to_sat()),
            "sequence": input.sequence.to_consensus_u32(),
            "script_sig": input.script_sig.to_hex_string(),
            "witness": input.witness.iter().map(|item| item.to_lower_hex_string()).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "outputs": tx.output.iter().enumerate().map(|(index, output)| serde_json::json!({
            "vout": index,
            "value_sats": output.value.to_sat(),
            "script_pubkey": output.script_pubkey.to_hex_string(),
            "address": network.and_then(|n| bitcoin::Address::from_script(&output.script_pubkey, n).ok()).map(|a| a.to_string()),
        })).collect::<Vec<_>>(),
    });
    TxDiagramView {
        txid: txid.to_string(),
        decoded_json: serde_json::to_string_pretty(&record).expect("public transaction JSON"),
        raw_hex: bitcoin::consensus::encode::serialize_hex(tx),
    }
}

fn payout_owed(c: &Competition, ticket: &FundsTicket) -> Option<u64> {
    let outcome = c.get_current_outcome().ok()?;
    let params = c.contract_parameters.as_ref()?;
    let key = dlctix::secp::Point::from_hex(ticket.entry_pubkey.as_deref()?).ok()?;
    let index = params.players.iter().position(|p| p.pubkey == key)?;
    let weights = params.outcome_payouts.get(&outcome)?;
    if !weights.contains_key(&index) {
        return Some(0);
    }
    winner_payout_sats(params, &outcome, &key).ok()
}

/// Project a `Competition` into a pure admin-funds view model.
pub fn funds_competition_view(c: &Competition, network: &str) -> FundsCompetitionView {
    let funding_amount_sats = c
        .funding_outpoint
        .and_then(|outpoint| {
            c.funding_transaction
                .as_ref()
                .filter(|tx| tx.compute_txid() == outpoint.txid)
                .and_then(|tx| tx.output.get(outpoint.vout as usize))
        })
        .map(|out| out.value.to_sat());
    let tx_status = "Recorded transaction; use chain check for current confirmation";
    FundsCompetitionView {
        id: c.id,
        is_queued: c.kind == CompetitionKind::Queued,
        cancelled_at: c.cancelled_at,
        failed_at: c.failed_at,
        pools_formed_at: c.pools_formed_at,
        entry_fee_sats: c.event_submission.entry_fee as u64,
        service_fee_sats: c
            .event_submission
            .coordinator_fee
            .fee_for(c.event_submission.entry_fee as u64),
        pool_index: c.pool_index,
        funding_outpoint: c
            .funding_outpoint
            .map(|outpoint| (outpoint.txid.to_string(), outpoint.vout)),
        funding_amount_sats,
        funding_confirmed: c.funding_confirmed_at.is_some(),
        funding_broadcasted: c.funding_broadcasted_at.is_some(),
        expiry_broadcasted: c.expiry_broadcasted_at.is_some(),
        funding_transaction: c
            .funding_transaction
            .as_ref()
            .map(|tx| tx_diagram_view(tx, network, tx_status, None, None)),
        outcome_transaction: c.outcome_transaction.as_ref().map(|tx| {
            tx_diagram_view(tx, network, tx_status, None, c.funding_transaction.as_ref())
        }),
        queue: c.queue.as_ref().map(|q| FundsQueueView {
            entries: q.entries,
            stake_sats: q.stake_sats,
            pools: q
                .pools
                .iter()
                .map(|p| FundsPoolLink {
                    competition_id: p.competition_id,
                    pool_index: p.pool_index,
                    players: p.players,
                })
                .collect(),
        }),
    }
}

/// Project a `FundsPage` into a template-ready `FundsPageView` with decoded invoice amounts,
/// contract entitlements, and legacy escrow transaction diagrams.
pub fn funds_page_view(c: &Competition, page: &FundsPage, network: &str) -> FundsPageView {
    FundsPageView {
        total: page.total,
        commitment: page.commitment.clone(),
        tickets: page
            .tickets
            .iter()
            .cloned()
            .map(|flow| {
                let invoice_sats = flow.ticket.invoice.as_deref().and_then(parse_invoice_sats);
                let refund_invoice_sats = flow
                    .ticket
                    .refund_invoice
                    .as_deref()
                    .and_then(parse_invoice_sats);
                let payout_owed_sats = payout_owed(c, &flow.ticket);
                let legacy_escrow_diagram =
                    flow.ticket.legacy_escrow_tx.as_deref().and_then(|hex| {
                        bitcoin::consensus::encode::deserialize_hex::<Transaction>(hex)
                            .ok()
                            .map(|tx| {
                                tx_diagram_view(
                                    &tx,
                                    network,
                                    "Recorded escrow transaction",
                                    None,
                                    None,
                                )
                            })
                    });
                FundsTicketFlowView {
                    flow,
                    invoice_sats,
                    refund_invoice_sats,
                    payout_owed_sats,
                    legacy_escrow_diagram,
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{CoordinatorFee, CreateEvent},
        infra::admin_weather::Filters,
        templates::{admin::discovery::nearby_link, pages::competitions::phase_badge},
    };
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-09-24 12:00 UTC);

    #[test]
    fn refund_amounts_use_the_attested_contract_and_preserve_historical_shares() {
        use dlctix::{
            bitcoin::{Amount, FeeRate},
            hashlock,
            secp::Scalar,
            ContractParameters, EventLockingConditions, MarketMaker, Outcome, PayoutWeights,
            Player,
        };
        let point = |byte: u8| Scalar::from_slice(&[byte; 32]).unwrap().base_point_mul();
        let attestation = Scalar::from_slice(&[20; 32]).unwrap();
        let event = EventLockingConditions {
            locking_points: vec![attestation.base_point_mul().into()],
            expiry: None,
        };
        let mut competition = Competition::new(&CreateEvent {
            id: uuid::Uuid::now_v7(),
            signing_date: NOW,
            start_observation_date: NOW - time::Duration::hours(2),
            end_observation_date: NOW - time::Duration::hours(1),
            locations: vec!["KPWM".into()],
            number_of_values_per_entry: 1,
            number_of_places_win: 1,
            total_allowed_entries: 3,
            entry_fee: 1_000,
            coordinator_fee: CoordinatorFee::whole_percent(10),
            // Intentionally different: the signed funding value controls the refund.
            total_competition_pool: 6_000,
            relative_locktime_block_delta: None,
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        competition.total_entries = 3;
        competition.event_announcement = Some(event.clone());
        competition.attestation = Some(attestation.into());
        assert!(competition_view(&competition, NOW).refund_shares.is_none());

        competition.contract_parameters = Some(ContractParameters {
            market_maker: MarketMaker { pubkey: point(5) },
            players: (1u8..=3)
                .map(|key| Player {
                    pubkey: point(key),
                    ticket_hash: hashlock::sha256(&[key + 10; 32]),
                    payout_hash: hashlock::sha256(&[key + 1; 32]),
                })
                .collect(),
            event,
            outcome_payouts: [(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 34), (1, 33), (2, 33)]),
            )]
            .into(),
            fee_rate: FeeRate::from_sat_per_vb_u32(1),
            funding_value: Amount::from_sat(3_000),
            relative_locktime_block_delta: 72,
            anchor: None,
            outcome_bound_splits: false,
        });
        let historical = competition_view(&competition, NOW);
        assert!(historical.pot_refunded);
        assert_eq!(historical.refund_shares, Some(vec![1_020, 990, 990]));

        competition
            .contract_parameters
            .as_mut()
            .unwrap()
            .outcome_payouts
            .insert(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
            );
        assert_eq!(
            competition_view(&competition, NOW).refund_shares,
            Some(vec![1_000; 3])
        );

        // Invalid player indexes cannot be displayed as a plausible allocation.
        competition
            .contract_parameters
            .as_mut()
            .unwrap()
            .outcome_payouts
            .insert(
                Outcome::Attestation(0),
                PayoutWeights::from([(0, 1), (1, 1), (9, 1)]),
            );
        assert!(competition_view(&competition, NOW).refund_shares.is_none());
        competition.attestation = None;
        assert!(competition_view(&competition, NOW).refund_shares.is_none());

        // Expiry has its own signed allocation, independent of the attested outcome.
        competition.expiry_broadcasted_at = Some(NOW);
        competition
            .contract_parameters
            .as_mut()
            .unwrap()
            .outcome_payouts
            .insert(
                Outcome::Expiry,
                PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
            );
        let expired = competition_view(&competition, NOW);
        assert_eq!(expired.phase, Phase::Expired);
        assert!(!expired.pot_refunded);
        assert_eq!(expired.refund_shares, Some(vec![1_000; 3]));
        assert!(phase_badge(&expired)
            .into_string()
            .contains(">Final</span>"));
    }

    #[test]
    fn discovery_nearby_link_round_trips_through_axum_query() {
        let filters = Filters {
            location: "Portland & coast".into(),
            near: "KPDX".into(),
            weather: "wind".into(),
            radius_km: Some(250),
            ..Default::default()
        };
        let window = Filters::default()
            .window(datetime!(2026-10-02 12:00 UTC))
            .unwrap();
        let path = nearby_link(&filters, &window, &filters.near, &filters.weather);
        let uri = path.parse().unwrap();
        let parsed = axum::extract::Query::<Filters>::try_from_uri(&uri)
            .unwrap()
            .0;
        assert_eq!(parsed.location, filters.location);
        assert_eq!(parsed.near, filters.near);
        assert_eq!(parsed.weather, filters.weather);
        assert_eq!(parsed.radius_km, filters.radius_km);
        assert_eq!(parsed.day, "2026-10-03");
        assert_eq!(parsed.history_days, Some(3));
    }

    #[test]
    fn tx_diagram_view_derives_fee_only_when_previous_output_matches() {
        use bitcoin::{
            absolute::LockTime, transaction::Version, Amount, OutPoint, ScriptBuf, Sequence, TxIn,
            TxOut, Witness,
        };
        let prev = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let child = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(prev.compute_txid(), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(9_500),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let without_prev = tx_diagram_view(&child, "signet", "Broadcast", None, None);
        let json: serde_json::Value = serde_json::from_str(&without_prev.decoded_json).unwrap();
        assert!(json["fee_sats"].is_null());
        assert_eq!(json["output_sats"], 9_500);

        let with_prev = tx_diagram_view(&child, "signet", "Broadcast", None, Some(&prev));
        let json: serde_json::Value = serde_json::from_str(&with_prev.decoded_json).unwrap();
        assert_eq!(json["input_sats"], 10_000);
        assert_eq!(json["fee_sats"], 500);
        assert_eq!(with_prev.txid, child.compute_txid().to_string());
    }
}
