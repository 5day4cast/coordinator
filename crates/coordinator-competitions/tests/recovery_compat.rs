//! Compatibility checks between the coordinator's recovery publisher and `coordinator-recover`.
//!
//! Every test here builds records through the real [`Recovery`] publisher (wallet, every
//! [`RecordStatus`], competitions whole / gzipped / in parts, and the downloadable recovery kit)
//! and feeds the signed Nostr events straight into [`coordinator_recover::Session`] through
//! `load`, `inspect`, and `claim`. If a publisher change renames, drops, or breaks a field the
//! recovery tool depends on, these tests fail in CI.

use std::collections::BTreeMap;

use bitcoin::absolute::LockTime;
use bitcoin::hashes::Hash;
use bitcoin::key::Secp256k1;
use bitcoin::secp256k1::{schnorr, Message, SecretKey as BitcoinSecretKey};
use bitcoin::sighash::{Prevouts, SighashCache};
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, FeeRate, Network, OutPoint, ScriptBuf, TapSighashType, Transaction, TxOut, Txid,
    XOnlyPublicKey,
};
use coordinator_ark_escrow::{EntryEscrow, EscrowTerms, RelativeTimelock};
use coordinator_competitions::recovery::{RecordStatus, Recovery, MAX_CONTENT_BYTES};
use coordinator_competitions::{RecoveryCompetitionRow, RecoveryTicketRow};
use coordinator_recover::chain::{Outspend, TxStatus};
use coordinator_recover::inspect::{Action, EscrowState, Location};
use coordinator_recover::spec::Kit;
use coordinator_recover::{Error, Identity, Session, WalletSeed};
use dlctix::hashlock::{self, Preimage};
use dlctix::musig2::{PartialSignature, PubNonce};
use dlctix::secp::{MaybePoint, MaybeScalar, Point, Scalar};
use dlctix::{
    ContractParameters, EventLockingConditions, MarketMaker, NonceSharingRound, Outcome,
    PayoutWeights, Player, SigMap, SignedContract, SigningSession, TicketedDLC,
};
use nostr::nips::nip44::{self, Version as Nip44Version};
use nostr::{Event, Keys, SecretKey};
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use serde_json::{json, Value};
use uuid::Uuid;

const DELTA: u16 = 72;
const EXPIRY: u32 = 1_900_000_000;
const REFUND_LOCKTIME: u32 = 1_800_000_000;
const ARKD_URL: &str = "https://arkd.example";
const RELAY_URL: &str = "wss://5day4cast.com/relay";

fn to_recover_pubkey(pk: nostr::PublicKey) -> coordinator_recover::PublicKey {
    coordinator_recover::PublicKey::parse(&pk.to_hex()).unwrap()
}

fn to_recover_event(event: Event) -> coordinator_recover::Event {
    serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap()
}

fn det_secret(tag: u8) -> SecretKey {
    let mut bytes = [0u8; 32];
    bytes[31] = tag;
    SecretKey::from_slice(&bytes).unwrap()
}

fn det_scalar(index: u64) -> Scalar {
    Scalar::from_slice(&hashlock::sha256(&index.to_be_bytes())).unwrap()
}

fn det_xonly(byte: u8) -> XOnlyPublicKey {
    BitcoinSecretKey::from_slice(&[byte; 32])
        .unwrap()
        .x_only_public_key(&Secp256k1::new())
        .0
}

fn det_uuid(index: u128) -> Uuid {
    Uuid::from_u128(0x0192_f2a4_7b1c_7a00_8000_0000_0000_0000 + index)
}

fn destination_script() -> ScriptBuf {
    let key =
        XOnlyPublicKey::from_slice(&det_scalar(999).base_point_mul().serialize_xonly()).unwrap();
    ScriptBuf::new_p2tr(&Secp256k1::new(), key, None)
}

fn musig_sign(dlc: &TicketedDLC, keys: [Scalar; 3]) -> SignedContract {
    let mut rng = ChaCha20Rng::from_seed([42; 32]);
    let mut sessions: BTreeMap<Point, SigningSession<NonceSharingRound>> = keys
        .into_iter()
        .map(|key| {
            (
                key.base_point_mul(),
                SigningSession::new(dlc.clone(), &mut rng, key).unwrap(),
            )
        })
        .collect();
    let nonces: BTreeMap<Point, SigMap<PubNonce>> = sessions
        .iter()
        .map(|(key, session)| (*key, session.our_public_nonces().clone()))
        .collect();
    let coordinator = sessions
        .remove(&dlc.params().market_maker.pubkey)
        .unwrap()
        .aggregate_nonces_and_compute_partial_signatures(nonces)
        .unwrap();
    let players: Vec<_> = sessions
        .into_values()
        .map(|session| {
            session
                .compute_partial_signatures(coordinator.aggregated_nonces().clone())
                .unwrap()
        })
        .collect();
    let partials: BTreeMap<Point, SigMap<PartialSignature>> = players
        .iter()
        .map(|session| {
            (
                session.our_public_key(),
                session.our_partial_signatures().clone(),
            )
        })
        .collect();
    coordinator.aggregate_all_signatures(partials).unwrap()
}

struct SignedCompetitionFixture {
    competition_id: Uuid,
    entry_id: Uuid,
    entry_pubkey_hex: String,
    ticket_preimage: Preimage,
    ticket_hash_hex: String,
    signed: SignedContract,
    attestations: [MaybeScalar; 2],
    oracle_pubkey_hex: String,
}

fn build_signed_competition(
    wallet: &WalletSeed,
    comp_index: u128,
    entry_index: u128,
    funding_byte: u8,
    outcome_bound_splits: bool,
) -> SignedCompetitionFixture {
    let competition_id = det_uuid(comp_index);
    let entry_id = det_uuid(entry_index);
    let key = wallet.entry_key(Network::Signet, entry_id).unwrap();
    let ticket_preimage: Preimage = hashlock::sha256(&entry_index.to_be_bytes());
    let ticket_hash = hashlock::sha256(&ticket_preimage);
    let other_scalar = det_scalar(10_000 + entry_index as u64);
    let market_maker = det_scalar(20_000 + comp_index as u64);
    let oracle = det_scalar(30_000 + comp_index as u64);
    let nonce = det_scalar(40_000 + comp_index as u64);

    let messages = [b"player wins".as_slice(), b"other wins".as_slice()];
    let locking_points: Vec<MaybePoint> = messages
        .iter()
        .map(|msg| {
            dlctix::attestation_locking_point(oracle.base_point_mul(), nonce.base_point_mul(), msg)
        })
        .collect();
    let attestations = messages.map(|msg| dlctix::attestation_secret(oracle, nonce, msg));

    let players = vec![
        Player {
            pubkey: key.point(),
            ticket_hash,
            payout_hash: key.payout_hash(),
        },
        Player {
            pubkey: other_scalar.base_point_mul(),
            ticket_hash: hashlock::sha256(b"other-ticket"),
            payout_hash: hashlock::sha256(b"other-payout"),
        },
    ];
    let params = ContractParameters {
        market_maker: MarketMaker {
            pubkey: market_maker.base_point_mul(),
        },
        players,
        event: EventLockingConditions {
            locking_points,
            expiry: Some(EXPIRY),
        },
        outcome_payouts: BTreeMap::from([
            (Outcome::Attestation(0), PayoutWeights::from([(0, 1)])),
            (Outcome::Attestation(1), PayoutWeights::from([(1, 1)])),
            (Outcome::Expiry, PayoutWeights::from([(0, 1), (1, 1)])),
        ]),
        fee_rate: FeeRate::from_sat_per_vb(10).unwrap(),
        funding_value: Amount::from_sat(200_000),
        relative_locktime_block_delta: DELTA,
        anchor: None,
        outcome_bound_splits,
    };
    let funding = OutPoint::new(Txid::from_byte_array([funding_byte; 32]), 0);
    let dlc = TicketedDLC::new(params, funding).unwrap();
    let signed = musig_sign(&dlc, [key.scalar(), other_scalar, market_maker]);

    SignedCompetitionFixture {
        competition_id,
        entry_id,
        entry_pubkey_hex: hex::encode(key.point().serialize()),
        ticket_preimage,
        ticket_hash_hex: hex::encode(ticket_hash),
        signed,
        attestations,
        oracle_pubkey_hex: hex::encode(oracle.base_point_mul().serialize()),
    }
}

fn competition_row(
    fixture: &SignedCompetitionFixture,
    attestation: Option<MaybeScalar>,
    funding_tx: Option<&Transaction>,
) -> RecoveryCompetitionRow {
    RecoveryCompetitionRow {
        id: fixture.competition_id,
        event_submission: serde_json::to_vec(&json!({ "id": fixture.competition_id })).unwrap(),
        event_announcement: Some(serde_json::to_vec(&fixture.signed.params().event).unwrap()),
        contract_parameters: Some(serde_json::to_vec(fixture.signed.params()).unwrap()),
        signed_contract: Some(serde_json::to_vec(&fixture.signed).unwrap()),
        funding_outpoint: Some(
            serde_json::to_vec(&fixture.signed.dlc().funding_outpoint()).unwrap(),
        ),
        funding_transaction: funding_tx.map(|tx| serde_json::to_vec(tx).unwrap()),
        attestation: attestation.map(|att| serde_json::to_vec(&att).unwrap()),
        ..Default::default()
    }
}

fn make_escrow(wallet: &WalletSeed, entry_id: Uuid) -> EntryEscrow {
    let key = wallet.entry_key(Network::Signet, entry_id).unwrap();
    EntryEscrow::new(EscrowTerms {
        player: dlctix::convert_point(key.point()),
        coordinator: det_xonly(30),
        server: det_xonly(31),
        refund_locktime: LockTime::from_time(REFUND_LOCKTIME).unwrap(),
        exit_delay: RelativeTimelock::Seconds(512 * 10),
        unilateral_refund_delay: RelativeTimelock::Seconds(512 * 20),
    })
    .unwrap()
}

fn assert_key_spend(tx: &Transaction, prevout: &TxOut) {
    let sighash = SighashCache::new(tx)
        .taproot_key_spend_signature_hash(0, &Prevouts::All(&[prevout]), TapSighashType::Default)
        .unwrap();
    let key = XOnlyPublicKey::from_slice(&prevout.script_pubkey.as_bytes()[2..34]).unwrap();
    let signature = schnorr::Signature::from_slice(&tx.input[0].witness[0]).unwrap();
    Secp256k1::verification_only()
        .verify_schnorr(
            &signature,
            &Message::from_digest(sighash.to_byte_array()),
            &key,
        )
        .expect("outcome tx signature must verify against funding output key");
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

/// Drive a won entry through all three on-chain claim steps (`outcome` -> `split` -> `win`)
/// and verify each transaction is produced cleanly.
fn drive_full_claim(session: &mut Session, fixture: &SignedCompetitionFixture) {
    let funding = fixture.signed.dlc().funding_outpoint();
    let dest = destination_script();
    let fee_rate = FeeRate::from_sat_per_vb(2).unwrap();

    // Stage 1: funding unspent -> outcome tx.
    session.chain.set_tip(1_000, u64::from(EXPIRY) - 10_000);
    session.chain.insert_tx(
        funding.txid,
        Some(TxStatus {
            confirmed_height: Some(900),
        }),
    );
    session.chain.insert_outspend(funding, unspent());
    let report = session
        .inspect(0)
        .into_iter()
        .find(|r| r.entry_id == fixture.entry_id)
        .expect("entry report present");
    assert_eq!(report.now, [Action::BroadcastOutcome]);

    let plan = session
        .claim(fixture.entry_id, Some(dest.clone()), fee_rate, None)
        .unwrap();
    assert_eq!(
        plan.txs.iter().map(|t| t.label).collect::<Vec<_>>(),
        ["outcome"]
    );
    let outcome_tx = plan.txs[0].tx.clone();
    assert_key_spend(&outcome_tx, &fixture.signed.dlc().funding_output());

    // Stage 2: outcome confirmed + delta blocks -> split tx.
    let outcome_txid = outcome_tx.compute_txid();
    let split_height = 1_001 + u32::from(DELTA);
    session
        .chain
        .insert_outspend(funding, spent(outcome_txid, 1_001));
    session
        .chain
        .insert_outspend(OutPoint::new(outcome_txid, 0), unspent());
    session.chain.set_tip(split_height, 0);

    let report = session
        .inspect(0)
        .into_iter()
        .find(|r| r.entry_id == fixture.entry_id)
        .unwrap();
    assert_eq!(report.now, [Action::BroadcastSplit]);

    let plan = session
        .claim(fixture.entry_id, Some(dest.clone()), fee_rate, None)
        .unwrap();
    assert_eq!(
        plan.txs.iter().map(|t| t.label).collect::<Vec<_>>(),
        ["split"]
    );
    let split_tx = plan.txs[0].tx.clone();

    // Stage 3: split confirmed + delta blocks -> win claim tx to player's destination.
    let split_txid = split_tx.compute_txid();
    let win_height = split_height + 1 + u32::from(DELTA);
    session.chain.insert_outspend(
        OutPoint::new(outcome_txid, 0),
        spent(split_txid, split_height + 1),
    );
    // Mark all split outputs as unspent (player's output index depends on payout map).
    for vout in 0..split_tx.output.len() as u32 {
        session
            .chain
            .insert_outspend(OutPoint::new(split_txid, vout), unspent());
    }
    session.chain.set_tip(win_height, 0);

    let report = session
        .inspect(0)
        .into_iter()
        .find(|r| r.entry_id == fixture.entry_id)
        .unwrap();
    assert_eq!(report.now, [Action::ClaimWin]);

    let plan = session
        .claim(fixture.entry_id, Some(dest.clone()), fee_rate, None)
        .unwrap();
    assert_eq!(
        plan.txs.iter().map(|t| t.label).collect::<Vec<_>>(),
        ["win"]
    );
    let win_tx = &plan.txs[0].tx;
    assert_eq!(win_tx.output.len(), 1);
    assert_eq!(win_tx.output[0].script_pubkey, dest);
    assert!(win_tx.output[0].value > Amount::ZERO);
}

/// A helper transaction whose serialized hex pushes `CompetitionContent` over `MAX_CONTENT_BYTES`.
/// When `compressible` is true, repeated output scripts compress well under 60 KB (single gzipped
/// event). When `compressible` is false, hashed scripts resist gzip and force multi-part splitting.
fn padding_funding_tx(output_count: usize, compressible: bool) -> Transaction {
    let mut output = Vec::with_capacity(output_count);
    for i in 0..output_count {
        let mut bytes = vec![0x6a, 0x20]; // OP_RETURN <32 bytes>
        if compressible {
            bytes.extend_from_slice(&[0x42u8; 32]);
        } else {
            let hash = hashlock::sha256(&(i as u64).to_be_bytes());
            bytes.extend_from_slice(&hash);
        }
        output.push(TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(bytes),
        });
    }
    Transaction {
        version: TxVersion::TWO,
        lock_time: LockTime::ZERO,
        input: vec![],
        output,
    }
}

fn record_status_label(status: RecordStatus) -> &'static str {
    // Exhaustive match: adding a new RecordStatus forces updating these compatibility tests.
    match status {
        RecordStatus::Ticketed => "ticketed",
        RecordStatus::Escrowed => "escrowed",
        RecordStatus::Paid => "paid",
        RecordStatus::InContract => "in_contract",
        RecordStatus::Won => "won",
        RecordStatus::Lost => "lost",
        RecordStatus::Refunded => "refunded",
        RecordStatus::Settled => "settled",
    }
}

#[test]
fn publisher_records_in_every_status_inspect_and_claim() {
    let recovery = Recovery::new(
        det_secret(1),
        Network::Signet,
        vec![RELAY_URL.into()],
        ARKD_URL.into(),
    );
    let player = Keys::new(det_secret(2));
    let seed_hex = hex::encode([0x11u8; 32]);
    let wallet = WalletSeed::from_backup(&format!("coordinator-wallet-v1:{seed_hex}")).unwrap();
    let wallet_blob = nip44::encrypt(
        player.secret_key(),
        &player.public_key(),
        format!("coordinator-wallet-v1:{seed_hex}"),
        Nip44Version::V2,
    )
    .unwrap();

    let mut events: Vec<Event> = Vec::new();
    let mut outbox_events: Vec<(String, String)> = Vec::new();
    let mut seen_statuses: Vec<RecordStatus> = Vec::new();

    // 1. Wallet event.
    let wallet_record = recovery.wallet_record(&wallet_blob);
    let wallet_event = recovery
        .wallet_event(&player.public_key(), &wallet_record, 1_700_000_000)
        .unwrap();
    events.push(wallet_event);

    let mut push_entry_and_comp = |comp: &RecoveryCompetitionRow,
                                   ticket: &RecoveryTicketRow,
                                   expected: RecordStatus,
                                   oracle_pubkey: Option<&str>,
                                   ts: i64| {
        let built = recovery.entry_records(comp, std::slice::from_ref(ticket));
        assert_eq!(built.len(), 1, "expected 1 entry record for {expected:?}");
        let (user, record) = &built[0];
        assert_eq!(*user, player.public_key());
        assert_eq!(record.status, expected);
        seen_statuses.push(record.status);

        let ev = recovery
            .entry_event(&player.public_key(), record, ts)
            .unwrap();
        outbox_events.push(("entry".into(), serde_json::to_string(&ev).unwrap()));
        events.push(ev);

        if let Some(contents) = recovery.competition_contents(comp, oracle_pubkey).unwrap() {
            for (d_tag, content) in contents {
                let comp_ev = recovery
                    .competition_event(comp.id, d_tag, content, ts)
                    .unwrap();
                outbox_events.push((
                    "competition".into(),
                    serde_json::to_string(&comp_ev).unwrap(),
                ));
                events.push(comp_ev);
            }
        }
    };

    // 2. Ticketed (queued competition policy JSON, before entry submission / funding).
    let ticketed_id = det_uuid(10);
    let ticketed_key = wallet.entry_key(Network::Signet, ticketed_id).unwrap();
    let unsigned_comp = RecoveryCompetitionRow {
        id: det_uuid(100),
        event_submission: b"{}".to_vec(),
        ..Default::default()
    };
    let ticketed_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(200),
        ticket_hash: "aa".repeat(32),
        reserved_by: Some(player.public_key().to_hex()),
        policy_entry_pubkey: Some(hex::encode(ticketed_key.point().serialize())),
        policy_json: Some(
            json!({
                "contract_terms": "",
                "queued_entry": json!({ "entry_id": ticketed_id }).to_string(),
            })
            .to_string(),
        ),
        ..Default::default()
    };
    push_entry_and_comp(
        &unsigned_comp,
        &ticketed_ticket,
        RecordStatus::Ticketed,
        None,
        10,
    );

    // 3. Escrowed (funded Arkade escrow VTXO, not yet settled).
    let escrowed_id = det_uuid(11);
    let escrowed_key = wallet.entry_key(Network::Signet, escrowed_id).unwrap();
    let escrow = make_escrow(&wallet, escrowed_id);
    let escrow_outpoint = OutPoint::new(Txid::from_byte_array([0xab; 32]), 0);
    let escrowed_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(201),
        ticket_hash: "bb".repeat(32),
        reserved_at: Some(1_799_990_000),
        reserved_by: Some(player.public_key().to_hex()),
        paid: true,
        settled: false,
        entry_id: Some(escrowed_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(hex::encode(escrowed_key.point().serialize())),
        escrow_tap_tree: Some(hex::encode(escrow.vtxo_script().encode_tap_tree())),
        vtxo_outpoint: Some(escrow_outpoint.to_string()),
        vtxo_sats: Some(10_500),
        ..Default::default()
    };
    push_entry_and_comp(
        &unsigned_comp,
        &escrowed_ticket,
        RecordStatus::Escrowed,
        None,
        11,
    );

    // 4. Paid (settled ticket preimage, no contract yet).
    let paid_id = det_uuid(12);
    let paid_key = wallet.entry_key(Network::Signet, paid_id).unwrap();
    let paid_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(202),
        ticket_hash: "cc".repeat(32),
        ticket_preimage: Some("dd".repeat(32)),
        reserved_by: Some(player.public_key().to_hex()),
        paid: true,
        settled: true,
        entry_id: Some(paid_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(hex::encode(paid_key.point().serialize())),
        ..Default::default()
    };
    push_entry_and_comp(&unsigned_comp, &paid_ticket, RecordStatus::Paid, None, 12);

    // 5. Refunded (escrow refunded).
    let refunded_id = det_uuid(13);
    let refunded_key = wallet.entry_key(Network::Signet, refunded_id).unwrap();
    let refunded_escrow = make_escrow(&wallet, refunded_id);
    let refunded_outpoint = OutPoint::new(Txid::from_byte_array([0xcd; 32]), 0);
    let refunded_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(203),
        ticket_hash: "ee".repeat(32),
        reserved_at: Some(1_799_990_000),
        reserved_by: Some(player.public_key().to_hex()),
        paid: true,
        settled: false,
        entry_id: Some(refunded_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(hex::encode(refunded_key.point().serialize())),
        escrow_tap_tree: Some(hex::encode(refunded_escrow.vtxo_script().encode_tap_tree())),
        vtxo_outpoint: Some(refunded_outpoint.to_string()),
        vtxo_sats: Some(5_000),
        refund_state: Some("settled".into()),
        ..Default::default()
    };
    push_entry_and_comp(
        &unsigned_comp,
        &refunded_ticket,
        RecordStatus::Refunded,
        None,
        13,
    );

    // 6. InContract (signed contract, no attestation yet).
    let in_contract_fx = build_signed_competition(&wallet, 101, 14, 0x14, false);
    let in_contract_comp = competition_row(&in_contract_fx, None, None);
    let in_contract_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(204),
        ticket_hash: in_contract_fx.ticket_hash_hex.clone(),
        ticket_preimage: Some(hex::encode(in_contract_fx.ticket_preimage)),
        paid: true,
        settled: true,
        entry_id: Some(in_contract_fx.entry_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(in_contract_fx.entry_pubkey_hex.clone()),
        ..Default::default()
    };
    push_entry_and_comp(
        &in_contract_comp,
        &in_contract_ticket,
        RecordStatus::InContract,
        Some(&in_contract_fx.oracle_pubkey_hex),
        14,
    );

    // 7. Won (signed contract + winning attestation).
    let won_fx = build_signed_competition(&wallet, 102, 15, 0x15, false);
    let won_comp = competition_row(&won_fx, Some(won_fx.attestations[0]), None);
    let won_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(205),
        ticket_hash: won_fx.ticket_hash_hex.clone(),
        ticket_preimage: Some(hex::encode(won_fx.ticket_preimage)),
        paid: true,
        settled: true,
        entry_id: Some(won_fx.entry_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(won_fx.entry_pubkey_hex.clone()),
        ..Default::default()
    };
    push_entry_and_comp(
        &won_comp,
        &won_ticket,
        RecordStatus::Won,
        Some(&won_fx.oracle_pubkey_hex),
        15,
    );

    // 8. Lost (signed contract + losing attestation).
    let lost_fx = build_signed_competition(&wallet, 103, 16, 0x16, false);
    let lost_comp = competition_row(&lost_fx, Some(lost_fx.attestations[1]), None);
    let lost_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(206),
        ticket_hash: lost_fx.ticket_hash_hex.clone(),
        ticket_preimage: Some(hex::encode(lost_fx.ticket_preimage)),
        paid: true,
        settled: true,
        entry_id: Some(lost_fx.entry_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(lost_fx.entry_pubkey_hex.clone()),
        ..Default::default()
    };
    push_entry_and_comp(
        &lost_comp,
        &lost_ticket,
        RecordStatus::Lost,
        Some(&lost_fx.oracle_pubkey_hex),
        16,
    );

    // 9. Settled (paid out in contract).
    let settled_fx = build_signed_competition(&wallet, 104, 17, 0x17, false);
    let settled_comp = competition_row(&settled_fx, Some(settled_fx.attestations[0]), None);
    let settled_ticket = RecoveryTicketRow {
        ticket_id: det_uuid(207),
        ticket_hash: settled_fx.ticket_hash_hex.clone(),
        ticket_preimage: Some(hex::encode(settled_fx.ticket_preimage)),
        paid: true,
        settled: true,
        paid_out: true,
        entry_id: Some(settled_fx.entry_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(settled_fx.entry_pubkey_hex.clone()),
        ..Default::default()
    };
    push_entry_and_comp(
        &settled_comp,
        &settled_ticket,
        RecordStatus::Settled,
        Some(&settled_fx.oracle_pubkey_hex),
        17,
    );

    // Confirm all 8 RecordStatus variants were produced by the publisher.
    assert_eq!(seen_statuses.len(), 8);
    let labels: Vec<&str> = seen_statuses
        .iter()
        .copied()
        .map(record_status_label)
        .collect();
    for expected in [
        "ticketed",
        "escrowed",
        "paid",
        "in_contract",
        "won",
        "lost",
        "refunded",
        "settled",
    ] {
        assert!(labels.contains(&expected), "missing status {expected}");
    }

    // Feed all published relay events into coordinator-recover's Session.
    let nsec_hex = player.secret_key().to_secret_hex();
    let mut session = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    session.set_coordinator(to_recover_pubkey(recovery.public_key()));
    session.add_events(events.into_iter().map(to_recover_event));
    session.load().unwrap();
    assert!(
        session.warnings.is_empty(),
        "unexpected warnings: {:?}",
        session.warnings
    );

    // Populate escrow and chain states.
    session.set_escrow_state(
        escrowed_id,
        EscrowState::Live {
            expires_at: i64::from(REFUND_LOCKTIME) + 86_400,
        },
    );
    session.set_escrow_state(refunded_id, EscrowState::Spent { by: None });

    for fx in [&in_contract_fx, &won_fx, &lost_fx, &settled_fx] {
        let funding = fx.signed.dlc().funding_outpoint();
        session.chain.insert_tx(
            funding.txid,
            Some(TxStatus {
                confirmed_height: Some(900),
            }),
        );
        session.chain.insert_outspend(funding, unspent());
    }
    // For Lost, put the losing outcome tx on chain so inspect reports Location::Lost.
    let lost_outcome_tx = lost_fx
        .signed
        .signed_outcome_tx(1, lost_fx.attestations[1])
        .unwrap();
    let lost_outcome_txid = lost_outcome_tx.compute_txid();
    session.chain.insert_outspend(
        lost_fx.signed.dlc().funding_outpoint(),
        spent(lost_outcome_txid, 950),
    );
    session
        .chain
        .insert_outspend(OutPoint::new(lost_outcome_txid, 0), unspent());
    session.chain.set_tip(1_000, u64::from(EXPIRY) - 10_000);

    let reports: BTreeMap<Uuid, _> = session
        .inspect(u64::from(REFUND_LOCKTIME) + 1)
        .into_iter()
        .map(|r| (r.entry_id, r))
        .collect();
    assert_eq!(reports.len(), 8);

    assert_eq!(reports[&ticketed_id].location, Location::NoFunds);
    assert_eq!(
        reports[&escrowed_id].location,
        Location::Escrow {
            outpoint: escrow_outpoint,
            amount_sat: 10_500,
        }
    );
    assert!(reports[&escrowed_id].now.contains(&Action::RefundEscrow));
    assert_eq!(reports[&paid_id].location, Location::NoFunds);
    assert_eq!(
        reports[&refunded_id].location,
        Location::EscrowSpent { by: None }
    );
    assert!(matches!(
        reports[&in_contract_fx.entry_id].location,
        Location::Funding {
            confirmed: true,
            ..
        }
    ));
    assert!(reports[&in_contract_fx.entry_id].now.is_empty());
    assert!(matches!(
        reports[&lost_fx.entry_id].location,
        Location::Lost { .. }
    ));

    // Drive the Won entry all the way through outcome -> split -> win claim.
    drive_full_claim(&mut session, &won_fx);

    // Also verify the Recovery::kit (v2 signed events) path parses and claims the Won entry with no relays.
    let kit_value = recovery
        .kit(
            &player.public_key(),
            Some(&wallet_blob),
            &outbox_events,
            1_700_000_100,
        )
        .unwrap();
    assert_eq!(kit_value.v, 2);
    assert!(!kit_value.events.is_empty());
    for ev in &kit_value.events {
        ev.verify().unwrap();
    }
    let kit_json = serde_json::to_string(&kit_value).unwrap();
    for forbidden in [
        "\"username\"",
        "\"encrypted_nsec\"",
        "\"sealed_nsec\"",
        "\"password\"",
    ] {
        assert!(
            !kit_json.contains(forbidden),
            "v2 recovery kit must not contain {forbidden}"
        );
    }
    let kit = Kit::parse(&kit_json).unwrap();
    assert_eq!(kit.v, 2);
    let mut kit_session = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    kit_session.add_kit(kit).unwrap();
    kit_session.load().unwrap();
    assert!(
        kit_session.warnings.is_empty(),
        "unexpected kit warnings: {:?}",
        kit_session.warnings
    );
    drive_full_claim(&mut kit_session, &won_fx);
}

#[test]
fn publisher_competition_encodings_whole_gzipped_and_parts_claim() {
    let recovery = Recovery::new(
        det_secret(3),
        Network::Signet,
        vec![RELAY_URL.into()],
        ARKD_URL.into(),
    );
    let player = Keys::new(det_secret(4));
    let seed_hex = hex::encode([0x22u8; 32]);
    let wallet = WalletSeed::from_backup(&format!("coordinator-wallet-v1:{seed_hex}")).unwrap();
    let wallet_blob = nip44::encrypt(
        player.secret_key(),
        &player.public_key(),
        format!("coordinator-wallet-v1:{seed_hex}"),
        Nip44Version::V2,
    )
    .unwrap();

    // 1. Whole (plain JSON <= 60 KB).
    let whole_fx = build_signed_competition(&wallet, 301, 401, 0x31, false);
    let whole_row = competition_row(&whole_fx, Some(whole_fx.attestations[0]), None);
    let whole_contents = recovery
        .competition_contents(&whole_row, Some(&whole_fx.oracle_pubkey_hex))
        .unwrap()
        .unwrap();
    assert_eq!(whole_contents.len(), 1);
    let whole_json: Value = serde_json::from_str(&whole_contents[0].1).unwrap();
    assert!(
        whole_json.get("encoding").is_none(),
        "expected plain whole competition"
    );

    // 2. Gzipped (raw JSON > 60 KB, gzip+base64 <= 60 KB -> 1 compressed event).
    let gzip_fx = build_signed_competition(&wallet, 302, 402, 0x32, false);
    let gzip_tx = padding_funding_tx(900, true);
    let gzip_row = competition_row(&gzip_fx, Some(gzip_fx.attestations[0]), Some(&gzip_tx));
    let gzip_contents = recovery
        .competition_contents(&gzip_row, Some(&gzip_fx.oracle_pubkey_hex))
        .unwrap()
        .unwrap();
    assert_eq!(gzip_contents.len(), 1);
    assert!(gzip_contents[0].1.len() <= MAX_CONTENT_BYTES);
    let gzip_json: Value = serde_json::from_str(&gzip_contents[0].1).unwrap();
    assert_eq!(gzip_json["encoding"], "gzip+base64");
    assert!(gzip_json["data"].is_string());

    // 3. Multi-part (gzip+base64 > 60 KB -> manifest + part:1..=N; outcome_bound_splits = true
    //    to also cover multi-place / Showdown-style split bindings).
    let parts_fx = build_signed_competition(&wallet, 303, 403, 0x33, true);
    let parts_tx = padding_funding_tx(2_200, false);
    let parts_row = competition_row(&parts_fx, Some(parts_fx.attestations[0]), Some(&parts_tx));
    let parts_contents = recovery
        .competition_contents(&parts_row, Some(&parts_fx.oracle_pubkey_hex))
        .unwrap()
        .unwrap();
    assert!(
        parts_contents.len() >= 3,
        "expected manifest + at least 2 parts, got {}",
        parts_contents.len()
    );
    let manifest: Value = serde_json::from_str(&parts_contents[0].1).unwrap();
    assert_eq!(manifest["encoding"], "gzip+base64");
    assert!(manifest.get("data").is_none());
    assert_eq!(
        manifest["parts"].as_u64(),
        Some((parts_contents.len() - 1) as u64)
    );
    for (_, content) in &parts_contents {
        assert!(content.len() <= MAX_CONTENT_BYTES);
    }

    // Publish all three (wallet + entries + competitions) and test BOTH relay events AND kit.
    let mut events = vec![recovery
        .wallet_event(
            &player.public_key(),
            &recovery.wallet_record(&wallet_blob),
            100,
        )
        .unwrap()];
    let mut outbox_events: Vec<(String, String)> = Vec::new();

    for (idx, (fx, row, comp_contents)) in [
        (&whole_fx, &whole_row, whole_contents),
        (&gzip_fx, &gzip_row, gzip_contents),
        (&parts_fx, &parts_row, parts_contents),
    ]
    .into_iter()
    .enumerate()
    {
        let ticket = RecoveryTicketRow {
            ticket_id: det_uuid(500 + idx as u128),
            ticket_hash: fx.ticket_hash_hex.clone(),
            ticket_preimage: Some(hex::encode(fx.ticket_preimage)),
            paid: true,
            settled: true,
            entry_id: Some(fx.entry_id),
            entry_user: Some(player.public_key().to_hex()),
            entry_pubkey: Some(fx.entry_pubkey_hex.clone()),
            ..Default::default()
        };
        let (_, entry_record) = &recovery.entry_records(row, &[ticket])[0];
        let entry_ev = recovery
            .entry_event(&player.public_key(), entry_record, 101 + idx as i64)
            .unwrap();
        outbox_events.push(("entry".into(), serde_json::to_string(&entry_ev).unwrap()));
        events.push(entry_ev);

        for (d_tag, content) in comp_contents {
            let comp_ev = recovery
                .competition_event(fx.competition_id, d_tag, content, 101 + idx as i64)
                .unwrap();
            outbox_events.push((
                "competition".into(),
                serde_json::to_string(&comp_ev).unwrap(),
            ));
            events.push(comp_ev);
        }
    }

    let nsec_hex = player.secret_key().to_secret_hex();
    let mut relay_session = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    relay_session.set_coordinator(to_recover_pubkey(recovery.public_key()));
    relay_session.add_events(events.into_iter().map(to_recover_event));
    relay_session.load().unwrap();
    assert!(
        relay_session.warnings.is_empty(),
        "unexpected relay warnings: {:?}",
        relay_session.warnings
    );

    let kit_value = recovery
        .kit(
            &player.public_key(),
            Some(&wallet_blob),
            &outbox_events,
            200,
        )
        .unwrap();
    let kit = Kit::parse(&serde_json::to_string(&kit_value).unwrap()).unwrap();
    let mut kit_session = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    kit_session.add_kit(kit).unwrap();
    kit_session.load().unwrap();
    assert!(
        kit_session.warnings.is_empty(),
        "unexpected kit warnings: {:?}",
        kit_session.warnings
    );

    for fx in [&whole_fx, &gzip_fx, &parts_fx] {
        drive_full_claim(&mut relay_session, fx);
        drive_full_claim(&mut kit_session, fx);
    }
}

#[test]
fn renaming_or_removing_required_record_fields_breaks_session() {
    let recovery = Recovery::new(
        det_secret(5),
        Network::Signet,
        vec![RELAY_URL.into()],
        ARKD_URL.into(),
    );
    let player = Keys::new(det_secret(6));
    let seed_hex = hex::encode([0x33u8; 32]);
    let wallet = WalletSeed::from_backup(&format!("coordinator-wallet-v1:{seed_hex}")).unwrap();
    let wallet_blob = nip44::encrypt(
        player.secret_key(),
        &player.public_key(),
        format!("coordinator-wallet-v1:{seed_hex}"),
        Nip44Version::V2,
    )
    .unwrap();
    let fx = build_signed_competition(&wallet, 601, 701, 0x61, false);
    let comp_row = competition_row(&fx, Some(fx.attestations[0]), None);
    let ticket = RecoveryTicketRow {
        ticket_id: det_uuid(801),
        ticket_hash: fx.ticket_hash_hex.clone(),
        ticket_preimage: Some(hex::encode(fx.ticket_preimage)),
        paid: true,
        settled: true,
        entry_id: Some(fx.entry_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(fx.entry_pubkey_hex.clone()),
        ..Default::default()
    };
    let (_, entry_record) = &recovery.entry_records(&comp_row, &[ticket])[0];
    let wallet_record = recovery.wallet_record(&wallet_blob);
    let comp_contents = recovery
        .competition_contents(&comp_row, Some(&fx.oracle_pubkey_hex))
        .unwrap()
        .unwrap();

    let nsec_hex = player.secret_key().to_secret_hex();
    let blind = recovery.blind(&player.public_key());

    let sign_encrypted = |d_tag: String, plaintext: &Value| {
        let encrypted = recovery
            .encrypt(&player.public_key(), &plaintext.to_string())
            .unwrap();
        nostr::EventBuilder::new(nostr::Kind::from(30078u16), encrypted)
            .tags([
                nostr::Tag::identifier(d_tag),
                nostr::Tag::parse(["b", blind.as_str()]).unwrap(),
            ])
            .custom_created_at(nostr::Timestamp::from(100u64))
            .sign_with_keys(&Keys::new(det_secret(5)))
            .unwrap()
    };

    // 1. Renaming `wallet_blob` on the wallet record prevents Session::load from finding a wallet.
    let mut bad_wallet = serde_json::to_value(&wallet_record).unwrap();
    let blob = bad_wallet
        .as_object_mut()
        .unwrap()
        .remove("wallet_blob")
        .unwrap();
    bad_wallet
        .as_object_mut()
        .unwrap()
        .insert("seed_blob".into(), blob);
    let mut s = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    s.set_coordinator(to_recover_pubkey(recovery.public_key()));
    s.add_events([to_recover_event(sign_encrypted(
        recovery.wallet_d_tag(&player.public_key()),
        &bad_wallet,
    ))]);
    assert!(matches!(s.load(), Err(Error::NoWallet)));

    // 2. Removing `entry_pubkey` from the entry record surfaces a warning and drops the entry.
    let mut bad_entry = serde_json::to_value(entry_record).unwrap();
    bad_entry.as_object_mut().unwrap().remove("entry_pubkey");
    let mut s = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    s.set_coordinator(to_recover_pubkey(recovery.public_key()));
    s.add_events([
        to_recover_event(
            recovery
                .wallet_event(&player.public_key(), &wallet_record, 100)
                .unwrap(),
        ),
        to_recover_event(sign_encrypted(
            recovery.entry_d_tag(&player.public_key(), fx.entry_id),
            &bad_entry,
        )),
    ]);
    s.load().unwrap();
    assert!(
        !s.warnings.is_empty(),
        "expected warning for missing entry_pubkey"
    );
    assert!(s.inspect(0).is_empty());

    // 3. Removing `signed_contract` and `contract_parameters` from the competition prevents claim.
    let mut bad_comp: Value = serde_json::from_str(&comp_contents[0].1).unwrap();
    bad_comp.as_object_mut().unwrap().remove("signed_contract");
    bad_comp
        .as_object_mut()
        .unwrap()
        .remove("contract_parameters");
    let mut s = Session::new(Identity::from_nsec(&nsec_hex).unwrap(), Network::Signet);
    s.set_coordinator(to_recover_pubkey(recovery.public_key()));
    s.add_events([
        to_recover_event(
            recovery
                .wallet_event(&player.public_key(), &wallet_record, 100)
                .unwrap(),
        ),
        to_recover_event(
            recovery
                .entry_event(&player.public_key(), entry_record, 100)
                .unwrap(),
        ),
        to_recover_event(
            recovery
                .competition_event(
                    fx.competition_id,
                    comp_contents[0].0.clone(),
                    bad_comp.to_string(),
                    100,
                )
                .unwrap(),
        ),
    ]);
    s.load().unwrap();
    assert!(
        s.claim(
            fx.entry_id,
            Some(destination_script()),
            FeeRate::from_sat_per_vb(2).unwrap(),
            None
        )
        .is_err(),
        "claim must fail when competition contract fields are missing"
    );
}
