//! Regression tests against frozen recovery record fixtures from each format version.
//!
//! These fixtures never change once committed so `coordinator-recover` is always verified against
//! records and recovery files produced by older coordinator releases.

use std::collections::BTreeMap;

use bitcoin::key::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::{Amount, FeeRate, Network, OutPoint, ScriptBuf, Txid};
use coordinator_recover::chain::{Outspend, TxStatus};
use coordinator_recover::inspect::{Action, EscrowState, Location};
use coordinator_recover::spec::Kit;
use coordinator_recover::{Identity, Session};
use nostr::{Event, PublicKey};
use serde::Deserialize;
use uuid::Uuid;

const DELTA: u16 = 72;
const EXPIRY: u64 = 1_900_000_000;

#[derive(Deserialize)]
struct WonEntryFixture {
    label: String,
    entry_id: Uuid,
    funding_outpoint: OutPoint,
}

#[derive(Deserialize)]
struct EventsBundle {
    format_version: u32,
    coordinator_pubkey: String,
    player_secret_hex: String,
    network: String,
    escrowed_entry_id: Uuid,
    escrow_outpoint: OutPoint,
    refund_locktime: u64,
    won_entries: Vec<WonEntryFixture>,
    events: Vec<Event>,
}

fn destination_script() -> ScriptBuf {
    let secp = Secp256k1::new();
    let (key, _) = SecretKey::from_slice(&[0x11u8; 32])
        .unwrap()
        .x_only_public_key(&secp);
    ScriptBuf::new_p2tr(&secp, key, None)
}

fn unspent() -> Outspend {
    Outspend {
        spent_by: None,
        confirmed_height: None,
    }
}

fn spent(by: Txid, height: u32) -> Outspend {
    Outspend {
        spent_by: Some(by),
        confirmed_height: Some(height),
    }
}

fn verify_bundle_session(session: &mut Session, bundle: &EventsBundle) {
    assert!(
        session.warnings.is_empty(),
        "unexpected warnings loading v{} fixture: {:?}",
        bundle.format_version,
        session.warnings
    );

    session.set_escrow_state(
        bundle.escrowed_entry_id,
        EscrowState::Live {
            expires_at: bundle.refund_locktime as i64 + 86_400,
        },
    );
    for won in &bundle.won_entries {
        session.chain.insert_tx(
            won.funding_outpoint.txid,
            Some(TxStatus {
                confirmed_height: Some(900),
            }),
        );
        session
            .chain
            .insert_outspend(won.funding_outpoint, unspent());
    }
    session.chain.set_tip(1_000, EXPIRY - 10_000);

    let reports: BTreeMap<Uuid, _> = session
        .inspect(bundle.refund_locktime + 1)
        .into_iter()
        .map(|r| (r.entry_id, r))
        .collect();
    assert_eq!(reports.len(), 1 + bundle.won_entries.len());

    let escrowed = &reports[&bundle.escrowed_entry_id];
    assert_eq!(
        escrowed.location,
        Location::Escrow {
            outpoint: bundle.escrow_outpoint,
            amount_sat: 5_000,
        }
    );
    assert!(escrowed.now.contains(&Action::RefundEscrow));

    let dest = destination_script();
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();

    for won in &bundle.won_entries {
        let report = &reports[&won.entry_id];
        assert_eq!(
            report.now,
            [Action::BroadcastOutcome],
            "v{} {} entry should be ready for outcome broadcast",
            bundle.format_version,
            won.label
        );

        let plan = session
            .claim(won.entry_id, Some(dest.clone()), fee_rate, None)
            .unwrap();
        assert_eq!(plan.txs.len(), 1);
        assert_eq!(plan.txs[0].label, "outcome");
        let outcome_txid = plan.txs[0].tx.compute_txid();

        let split_height = 1_001 + u32::from(DELTA);
        session
            .chain
            .insert_outspend(won.funding_outpoint, spent(outcome_txid, 1_001));
        session
            .chain
            .insert_outspend(OutPoint::new(outcome_txid, 0), unspent());
        session.chain.set_tip(split_height, 0);

        let plan = session
            .claim(won.entry_id, Some(dest.clone()), fee_rate, None)
            .unwrap();
        assert_eq!(plan.txs.len(), 1);
        assert_eq!(plan.txs[0].label, "split");
        let split_tx = plan.txs[0].tx.clone();
        let split_txid = split_tx.compute_txid();

        let win_height = split_height + 1 + u32::from(DELTA);
        session.chain.insert_outspend(
            OutPoint::new(outcome_txid, 0),
            spent(split_txid, split_height + 1),
        );
        for vout in 0..split_tx.output.len() as u32 {
            session
                .chain
                .insert_outspend(OutPoint::new(split_txid, vout), unspent());
        }
        session.chain.set_tip(win_height, 0);

        let plan = session
            .claim(won.entry_id, Some(dest.clone()), fee_rate, None)
            .unwrap();
        assert_eq!(plan.txs.len(), 1);
        assert_eq!(plan.txs[0].label, "win");
        assert_eq!(plan.txs[0].tx.output[0].script_pubkey, dest);
        assert!(plan.txs[0].tx.output[0].value > Amount::ZERO);
    }
}

#[test]
fn v1_relay_events_and_kit_fixtures_inspect_and_claim() {
    let bundle: EventsBundle = serde_json::from_str(include_str!("fixtures/v1/events.json"))
        .expect("v1 events fixture parses");
    assert_eq!(bundle.format_version, 1);

    let network = coordinator_recover::parse_network(&bundle.network).unwrap();
    assert_eq!(network, Network::Signet);
    let coordinator = PublicKey::parse(&bundle.coordinator_pubkey).unwrap();

    // 1. Relay events path.
    let mut relay_session = Session::new(
        Identity::from_nsec(&bundle.player_secret_hex).unwrap(),
        network,
    );
    relay_session.set_coordinator(coordinator);
    relay_session.add_events(bundle.events.clone());
    relay_session.load().unwrap();
    verify_bundle_session(&mut relay_session, &bundle);

    // 2. Recovery file (kit v1) path.
    let kit = Kit::parse(include_str!("fixtures/v1/kit.json")).expect("v1 kit parses");
    let mut kit_session = Session::new(
        Identity::from_nsec(&bundle.player_secret_hex).unwrap(),
        network,
    );
    kit_session.add_kit(kit).unwrap();
    kit_session.load().unwrap();
    verify_bundle_session(&mut kit_session, &bundle);
}
