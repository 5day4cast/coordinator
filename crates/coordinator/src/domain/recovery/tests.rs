use super::publisher::{
    publish_due, retry_delay, RelayHealth, DOWN_RELAY_PROBE_SECS, MAX_ATTEMPTS,
    MAX_RETRY_DELAY_SECS,
};
use super::*;
use crate::domain::{CompetitionStore, PlayerDeliveryResult, RecoveryOutboxEvent};
use crate::infra::db::{DBConnection, DatabasePoolConfig, DatabaseType};
use bitcoin::{
    absolute::LockTime,
    secp256k1::{Secp256k1, SecretKey as BitcoinSecretKey},
    Amount, FeeRate, XOnlyPublicKey,
};
use coordinator_ark_escrow::EscrowTerms;
use dlctix::{
    hashlock,
    musig2::{self, CompactSignature},
    secp::Scalar,
    MarketMaker, PayoutWeights, Player, SignedContract, SigningSession, TicketedDLC,
};
use rand::SeedableRng;
use rand_chacha::ChaCha20Rng;
use std::{
    collections::BTreeMap,
    str::FromStr,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
};

fn secret(byte: u8) -> SecretKey {
    let mut bytes = [0u8; 32];
    bytes[31] = byte;
    SecretKey::from_slice(&bytes).unwrap()
}

fn recovery(relays: Vec<String>) -> Recovery {
    Recovery::new(
        secret(1),
        Network::Signet,
        relays,
        "https://arkd.example".into(),
    )
}

fn scalar(index: u64) -> Scalar {
    Scalar::from_slice(&hashlock::sha256(&index.to_be_bytes())).unwrap()
}

fn x_only(byte: u8) -> XOnlyPublicKey {
    BitcoinSecretKey::from_slice(&[byte; 32])
        .unwrap()
        .x_only_public_key(&Secp256k1::new())
        .0
}

fn sample_record(recovery: &Recovery, user: &PublicKey) -> EntryRecord {
    EntryRecord {
        v: 1,
        record_type: "entry".into(),
        network: "signet".into(),
        coordinator_pubkey: recovery.public_key().to_hex(),
        user_pubkey: user.to_hex(),
        competition_id: Uuid::now_v7(),
        entry_id: Uuid::now_v7(),
        entry_pubkey: hex::encode(scalar(1).base_point_mul().serialize()),
        status: RecordStatus::Paid,
        escrow: None,
        ticket: Some(TicketRecord {
            hash: "aa".repeat(32),
            preimage: Some("bb".repeat(32)),
        }),
        contract: None,
        updated_at: 1_700_000_000,
    }
}

fn tags(event: &Event) -> Vec<Vec<String>> {
    event
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .collect()
}

fn outbox(
    d_tag: String,
    kind: &'static str,
    user: Option<&PublicKey>,
    competition_id: Option<Uuid>,
    event: &Event,
) -> RecoveryOutboxEvent {
    RecoveryOutboxEvent {
        content_sha256: content_digest(&event.content),
        d_tag,
        kind,
        user_pubkey: user.map(PublicKey::to_hex),
        competition_id,
        event_json: serde_json::to_string(event).unwrap(),
        created_at: event.created_at.as_secs() as i64,
    }
}

async fn store() -> (CompetitionStore, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let database = DBConnection::new(
        directory.path().to_str().unwrap(),
        "competitions",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    )
    .await
    .unwrap();
    (CompetitionStore::new(database), directory)
}

// The vector in the shared recovery spec: coordinator key 1, player key 2.
#[test]
fn the_blind_tag_matches_the_spec_vector() {
    let coordinator = Keys::new(secret(1)).public_key();
    let player = Keys::new(secret(2)).public_key();
    assert_eq!(
        coordinator.to_hex(),
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
    );
    assert_eq!(
        player.to_hex(),
        "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5"
    );
    let expected = "f5b81b1079306318eceb3a9a65e9e0144bd0757b1f3304e1b5d5d549328b1bc9";
    assert_eq!(blind_tag(&coordinator, &player), expected);
    assert_eq!(recovery(vec![]).blind(&player), expected);
    assert_ne!(blind_tag(&player, &coordinator), expected);
}

#[test]
fn a_player_decrypts_their_records_with_the_coordinator_key() {
    let recovery = recovery(vec![]);
    let player = Keys::new(secret(2));
    let record = sample_record(&recovery, &player.public_key());
    let blind = recovery.blind(&player.public_key());

    let event = recovery
        .entry_event(&player.public_key(), &record, 1_700_000_000)
        .unwrap();
    event.verify().unwrap();
    assert_eq!(event.kind, Kind::Custom(30078));
    assert_eq!(event.pubkey, recovery.public_key());
    assert_eq!(event.created_at.as_secs(), 1_700_000_000);
    let entry_tags = tags(&event);
    assert!(entry_tags.contains(&vec![
        "d".to_string(),
        format!("{blind}:entry:{}", record.entry_id)
    ]));
    assert!(entry_tags.contains(&vec!["b".to_string(), blind.clone()]));
    // Nothing on the event names the player.
    assert!(entry_tags.iter().all(|tag| tag[0] != "p"));
    assert!(!serde_json::to_string(&event)
        .unwrap()
        .contains(&player.public_key().to_hex()));

    let plaintext =
        nip44::decrypt(player.secret_key(), &recovery.public_key(), &event.content).unwrap();
    assert_eq!(
        serde_json::from_str::<EntryRecord>(&plaintext).unwrap(),
        record
    );
    let stranger = Keys::new(secret(3));
    assert!(nip44::decrypt(
        stranger.secret_key(),
        &recovery.public_key(),
        &event.content
    )
    .is_err());

    let wallet = recovery.wallet_record("nip44-blob");
    let event = recovery
        .wallet_event(&player.public_key(), &wallet, 5)
        .unwrap();
    event.verify().unwrap();
    assert!(tags(&event).contains(&vec!["d".to_string(), format!("{blind}:wallet")]));
    let plaintext =
        nip44::decrypt(player.secret_key(), &recovery.public_key(), &event.content).unwrap();
    let decrypted: WalletRecord = serde_json::from_str(&plaintext).unwrap();
    assert_eq!(decrypted, wallet);
    assert_eq!(decrypted.network, "signet");
    assert_eq!(decrypted.wallet_blob, "nip44-blob");
}

#[test]
fn a_records_digest_ignores_when_it_was_written() {
    let recovery = recovery(vec![]);
    let player = Keys::new(secret(2)).public_key();
    let record = sample_record(&recovery, &player);
    let later = EntryRecord {
        updated_at: record.updated_at + 60,
        ..record.clone()
    };
    assert_eq!(record.digest().unwrap(), later.digest().unwrap());
    let advanced = EntryRecord {
        status: RecordStatus::InContract,
        ..record.clone()
    };
    assert_ne!(record.digest().unwrap(), advanced.digest().unwrap());
    assert_eq!(next_created_at(100, None), 100);
    assert_eq!(next_created_at(100, Some(100)), 101);
    assert_eq!(next_created_at(100, Some(40)), 100);
}

/// A signed contract between the market maker and three players. Outcome 0 pays player 0;
/// outcome 1 pays players 1 and 2; the expiry pays all three.
fn signed_contract() -> (SignedContract, [Scalar; 3], [Scalar; 2]) {
    let market_maker = Scalar::from_slice(&[7; 32]).unwrap();
    let players = [1, 3, 5].map(|key| Scalar::from_slice(&[key; 32]).unwrap());
    let attestations = [20, 21].map(|key| Scalar::from_slice(&[key; 32]).unwrap());
    let params = ContractParameters {
        market_maker: MarketMaker {
            pubkey: market_maker.base_point_mul(),
        },
        players: players
            .iter()
            .enumerate()
            .map(|(index, key)| Player {
                pubkey: key.base_point_mul(),
                ticket_hash: hashlock::sha256(&[index as u8 + 10; 32]),
                payout_hash: hashlock::sha256(&[index as u8 + 20; 32]),
            })
            .collect(),
        event: EventLockingConditions {
            locking_points: attestations
                .iter()
                .map(|key| key.base_point_mul().into())
                .collect(),
            expiry: Some(1_900_000_000),
        },
        outcome_payouts: [
            (Outcome::Attestation(0), PayoutWeights::from([(0, 1)])),
            (
                Outcome::Attestation(1),
                PayoutWeights::from([(1, 1), (2, 1)]),
            ),
            (
                Outcome::Expiry,
                PayoutWeights::from([(0, 1), (1, 1), (2, 1)]),
            ),
        ]
        .into(),
        fee_rate: FeeRate::from_sat_per_vb_u32(1),
        funding_value: Amount::from_sat(100_000),
        relative_locktime_block_delta: 72,
        anchor: None,
        outcome_bound_splits: false,
    };
    let dlc = TicketedDLC::new(params, OutPoint::null()).unwrap();
    let mut rng = ChaCha20Rng::from_seed([42; 32]);
    let mut sessions: BTreeMap<_, _> = std::iter::once(market_maker)
        .chain(players)
        .map(|key| {
            (
                key.base_point_mul(),
                SigningSession::new(dlc.clone(), &mut rng, key).unwrap(),
            )
        })
        .collect();
    let nonces = sessions
        .iter()
        .map(|(key, session)| (*key, session.our_public_nonces().clone()))
        .collect();
    let coordinator = sessions
        .remove(&market_maker.base_point_mul())
        .unwrap()
        .aggregate_nonces_and_compute_partial_signatures(nonces)
        .unwrap();
    let signatures = sessions
        .into_iter()
        .map(|(key, session)| {
            let contributor = session
                .compute_partial_signatures(coordinator.aggregated_nonces().clone())
                .unwrap();
            (key, contributor.our_partial_signatures().clone())
        })
        .collect();
    (
        coordinator.aggregate_all_signatures(signatures).unwrap(),
        players,
        attestations,
    )
}

fn competition_row(
    id: Uuid,
    params: &ContractParameters,
    signed_contract: &serde_json::Value,
) -> RecoveryCompetitionRow {
    RecoveryCompetitionRow {
        id,
        event_submission: serde_json::to_vec(&json!({ "id": id })).unwrap(),
        event_announcement: Some(serde_json::to_vec(&params.event).unwrap()),
        contract_parameters: Some(serde_json::to_vec(params).unwrap()),
        signed_contract: Some(serde_json::to_vec(signed_contract).unwrap()),
        ..Default::default()
    }
}

#[test]
fn an_entry_record_follows_the_entry() {
    let recovery = recovery(vec![]);
    let (contract, players, attestations) = signed_contract();
    let params = contract.params().clone();
    let player = Keys::new(secret(2));
    let entry_id = Uuid::now_v7();
    let escrow = EntryEscrow::new(EscrowTerms {
        player: dlctix::convert_point(players[1].base_point_mul()),
        coordinator: x_only(30),
        server: x_only(31),
        refund_locktime: LockTime::from_time(1_800_000_000).unwrap(),
        exit_delay: RelativeTimelock::Seconds(512 * 10),
        unilateral_refund_delay: RelativeTimelock::Seconds(512 * 20),
    })
    .unwrap();
    let ticket = RecoveryTicketRow {
        ticket_id: Uuid::now_v7(),
        ticket_hash: hex::encode(params.players[1].ticket_hash),
        ticket_preimage: Some(hex::encode([11u8; 32])),
        reserved_at: Some(1_799_990_000),
        reserved_by: Some(player.public_key().to_hex()),
        paid: true,
        settled: false,
        entry_id: Some(entry_id),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(hex::encode(players[1].base_point_mul().serialize())),
        escrow_tap_tree: Some(hex::encode(escrow.vtxo_script().encode_tap_tree())),
        vtxo_outpoint: Some(format!("{}:0", "ab".repeat(32))),
        vtxo_sats: Some(10_500),
        ..Default::default()
    };
    let competition_id = Uuid::now_v7();
    let unsigned = RecoveryCompetitionRow {
        id: competition_id,
        event_submission: serde_json::to_vec(&json!({ "id": competition_id })).unwrap(),
        ..Default::default()
    };

    // Escrowed: the escrow's terms, and no ticket preimage before the payment settles.
    let records = recovery.entry_records(&unsigned, std::slice::from_ref(&ticket));
    assert_eq!(records.len(), 1);
    let (user, record) = &records[0];
    assert_eq!(*user, player.public_key());
    assert_eq!(record.entry_id, entry_id);
    assert_eq!(record.status, RecordStatus::Escrowed);
    assert_eq!(record.coordinator_pubkey, recovery.public_key().to_hex());
    assert_eq!(record.ticket.as_ref().unwrap().preimage, None);
    assert!(record.contract.is_none());
    let escrow_record = record.escrow.as_ref().unwrap();
    assert_eq!(escrow_record.kind, "ark");
    assert_eq!(escrow_record.arkd_url, "https://arkd.example");
    assert_eq!(escrow_record.server_pubkey, x_only(31).to_string());
    assert_eq!(escrow_record.refund_locktime, 1_800_000_000);
    assert_eq!(escrow_record.exit_delay_secs, 5_120);
    assert_eq!(escrow_record.unilateral_refund_delay_secs, 10_240);
    assert_eq!(escrow_record.amount_sat, Some(10_500));
    assert_eq!(escrow_record.created_at, 1_799_990_000);
    let leaves: Vec<String> = escrow
        .vtxo_script()
        .scripts()
        .iter()
        .map(|script| hex::encode(script.as_bytes()))
        .collect();
    assert_eq!(escrow_record.tap_tree, leaves);

    // Paid: the swap settled, so the player holds the preimage.
    let paid = RecoveryTicketRow {
        settled: true,
        ..ticket.clone()
    };
    let (_, record) = &recovery.entry_records(&unsigned, std::slice::from_ref(&paid))[0];
    assert_eq!(record.status, RecordStatus::Paid);
    assert_eq!(
        record.ticket.as_ref().unwrap().preimage.as_deref(),
        Some(hex::encode([11u8; 32]).as_str())
    );

    // In the contract: the player's slot and their pruned signatures, as dlctix prunes them.
    let signed = serde_json::to_value(&contract).unwrap();
    let mut competition = competition_row(competition_id, &params, &signed);
    let (_, record) = &recovery.entry_records(&competition, std::slice::from_ref(&paid))[0];
    assert_eq!(record.status, RecordStatus::InContract);
    let contract_record = record.contract.as_ref().unwrap();
    assert_eq!(contract_record.player_index, 1);
    assert_eq!(
        contract_record.funding_outpoint,
        OutPoint::null().to_string()
    );
    assert_eq!(contract_record.relative_locktime_block_delta, 72);
    assert_eq!(
        contract_record.contract_parameters_sha256,
        hex::encode(Sha256::digest(serde_json::to_vec(&params).unwrap()))
    );
    assert_eq!(
        contract_record.pruned_signatures,
        contract.pruned_signatures(players[1].base_point_mul())
    );
    for key in players {
        assert_eq!(
            pruned_signatures(&params, contract.all_signatures(), key.base_point_mul()),
            contract.pruned_signatures(key.base_point_mul())
        );
    }

    // The oracle attests outcome 0, which pays only player 0.
    competition.attestation =
        Some(serde_json::to_vec(&MaybeScalar::from(attestations[0])).unwrap());
    let (_, record) = &recovery.entry_records(&competition, std::slice::from_ref(&paid))[0];
    assert_eq!(record.status, RecordStatus::Lost);
    competition.attestation =
        Some(serde_json::to_vec(&MaybeScalar::from(attestations[1])).unwrap());
    let (_, record) = &recovery.entry_records(&competition, std::slice::from_ref(&paid))[0];
    assert_eq!(record.status, RecordStatus::Won);

    let settled = RecoveryTicketRow {
        paid_out: true,
        ..paid.clone()
    };
    let (_, record) = &recovery.entry_records(&competition, std::slice::from_ref(&settled))[0];
    assert_eq!(record.status, RecordStatus::Settled);
    let refunded = RecoveryTicketRow {
        refund_state: Some("settled".into()),
        ..ticket.clone()
    };
    let (_, record) = &recovery.entry_records(&unsigned, std::slice::from_ref(&refunded))[0];
    assert_eq!(record.status, RecordStatus::Refunded);

    // The competition event carries the contract as stored, with the attestation.
    let contents = recovery
        .competition_contents(&competition, Some("02aa"))
        .unwrap()
        .unwrap();
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0].0, format!("competition:{competition_id}"));
    let content: serde_json::Value = serde_json::from_str(&contents[0].1).unwrap();
    assert_eq!(content["type"], "competition");
    assert_eq!(content["network"], "signet");
    assert_eq!(content["signed_contract"], signed);
    assert_eq!(
        content["contract_parameters"],
        serde_json::to_value(&params).unwrap()
    );
    assert_eq!(content["oracle"]["pubkey"], "02aa");
    assert_eq!(content["oracle"]["expiry"], 1_900_000_000);
    assert_eq!(content["oracle"]["event_id"], json!(competition_id));
    assert_eq!(
        content["attestation"],
        hex::encode(MaybeScalar::from(attestations[1]).serialize())
    );
    let event = recovery
        .competition_event(
            competition_id,
            contents[0].0.clone(),
            contents[0].1.clone(),
            9,
        )
        .unwrap();
    event.verify().unwrap();
    assert!(tags(&event).contains(&vec!["c".to_string(), competition_id.to_string()]));
    assert!(tags(&event).iter().all(|tag| tag[0] != "b"));
}

#[test]
fn a_ticket_before_its_entry_takes_the_entry_id_from_its_payout_policy() {
    let recovery = recovery(vec![]);
    let player = Keys::new(secret(2));
    let entry_id = Uuid::now_v7();
    let terms = json!({ "entry_id": entry_id, "payout_hash": "00" }).to_string();
    let ticket = RecoveryTicketRow {
        ticket_id: Uuid::now_v7(),
        ticket_hash: "cd".repeat(32),
        ticket_preimage: Some("ef".repeat(32)),
        reserved_by: Some(player.public_key().to_hex()),
        policy_entry_pubkey: Some(hex::encode(scalar(4).base_point_mul().serialize())),
        policy_json: Some(json!({ "contract_terms": "", "queued_entry": terms }).to_string()),
        ..Default::default()
    };
    let competition = RecoveryCompetitionRow {
        id: Uuid::now_v7(),
        event_submission: b"{}".to_vec(),
        ..Default::default()
    };
    let records = recovery.entry_records(&competition, std::slice::from_ref(&ticket));
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].1.entry_id, entry_id);
    assert_eq!(records[0].1.status, RecordStatus::Ticketed);

    // No player or no entry id: no record.
    let anonymous = RecoveryTicketRow {
        reserved_by: None,
        ..ticket.clone()
    };
    let unnamed = RecoveryTicketRow {
        policy_json: None,
        ..ticket
    };
    assert!(recovery
        .entry_records(&competition, &[anonymous, unnamed])
        .is_empty());
}

// A pool of 20 players paying two places has 381 attested outcomes and 800 win conditions.
// Its contract event is far over a relay's usual limit, so it is compressed and split; each
// player's record keeps only their own signatures.
#[test]
fn a_twenty_player_two_place_contract_fits_in_events() {
    let recovery = recovery(vec![]);
    let players = 20;
    let outcomes = coordinator_escrow::oracle_statement::ranking_outcomes(players, 2);
    assert_eq!(outcomes.len(), 381);
    let keys: Vec<Scalar> = (0..players as u64).map(scalar).collect();
    let attestations: Vec<Scalar> = (0..outcomes.len() as u64)
        .map(|index| scalar(10_000 + index))
        .collect();
    let equal: PayoutWeights = (0..players).map(|player| (player, 1)).collect();
    let params = ContractParameters {
        market_maker: MarketMaker {
            pubkey: scalar(5_000).base_point_mul(),
        },
        players: keys
            .iter()
            .enumerate()
            .map(|(index, key)| Player {
                pubkey: key.base_point_mul(),
                ticket_hash: hashlock::sha256(&[index as u8, 1]),
                payout_hash: hashlock::sha256(&[index as u8, 2]),
            })
            .collect(),
        event: EventLockingConditions {
            locking_points: attestations
                .iter()
                .map(|key| key.base_point_mul().into())
                .collect(),
            expiry: Some(1_900_000_000),
        },
        outcome_payouts: outcomes
            .iter()
            .enumerate()
            .map(|(index, winners)| {
                let weights = if winners.len() == players {
                    equal.clone()
                } else {
                    winners
                        .iter()
                        .zip([60, 40])
                        .map(|(player, weight)| (*player, weight))
                        .collect()
                };
                (Outcome::Attestation(index), weights)
            })
            .chain(std::iter::once((Outcome::Expiry, equal.clone())))
            .collect(),
        fee_rate: FeeRate::from_sat_per_vb_u32(2),
        funding_value: Amount::from_sat(200_000),
        relative_locktime_block_delta: 432,
        anchor: None,
        // Two places: the outcomes share winners, so splits are bound to their outcome.
        outcome_bound_splits: true,
    };
    // Distinct signatures, so compression gains no more than it would on real ones.
    let signer = scalar(6_000);
    let signatures = ContractSignatures {
        expiry_tx_signature: Some(musig2::deterministic::sign_solo::<CompactSignature>(
            signer, b"expiry",
        )),
        outcome_tx_signatures: params
            .event
            .locking_points
            .iter()
            .enumerate()
            .map(|(index, point)| {
                (
                    index,
                    musig2::deterministic::adaptor::sign_solo(signer, index.to_be_bytes(), *point),
                )
            })
            .collect(),
        split_tx_signatures: params
            .all_win_conditions()
            .into_iter()
            .map(|condition| {
                (
                    condition,
                    musig2::deterministic::sign_solo::<CompactSignature>(
                        signer,
                        condition.to_string(),
                    ),
                )
            })
            .collect(),
    };
    assert_eq!(signatures.split_tx_signatures.len(), 800);
    let funding = OutPoint::from_str(&format!("{}:0", "07".repeat(32))).unwrap();
    let signed = json!({
        "signatures": signatures,
        "dlc": { "params": params, "funding_outpoint": funding },
    });
    let competition_id = Uuid::now_v7();
    let competition = competition_row(competition_id, &params, &signed);

    let contents = recovery
        .competition_contents(&competition, Some("02aa"))
        .unwrap()
        .unwrap();
    let joined =
        join_competition_contents(&contents.iter().map(|(_, c)| c.clone()).collect::<Vec<_>>())
            .unwrap();
    let sizes: Vec<usize> = contents.iter().map(|(_, content)| content.len()).collect();
    assert!(
        joined.len() > MAX_CONTENT_BYTES,
        "content {} bytes",
        joined.len()
    );
    assert!(contents.len() > 1, "{} bytes in {sizes:?}", joined.len());
    for (d_tag, content) in &contents {
        assert!(
            content.len() <= MAX_CONTENT_BYTES,
            "{d_tag}: {sizes:?}, {} bytes before compression",
            joined.len()
        );
    }
    assert_eq!(contents[0].0, format!("competition:{competition_id}"));
    for (index, (d_tag, _)) in contents.iter().enumerate().skip(1) {
        assert_eq!(*d_tag, format!("competition:{competition_id}:part:{index}"));
    }
    let content: serde_json::Value = serde_json::from_str(&joined).unwrap();
    assert_eq!(content["competition_id"], json!(competition_id));
    assert_eq!(content["signed_contract"], signed);
    assert_eq!(content["funding_outpoint"], funding.to_string());
    for (d_tag, content) in contents {
        recovery
            .competition_event(competition_id, d_tag, content, 9)
            .unwrap()
            .verify()
            .unwrap();
    }

    // Player 7 wins in 19 rankings as first and 19 as second, in the refund outcome and at
    // expiry.
    let player = Keys::new(secret(2));
    let ticket = RecoveryTicketRow {
        ticket_id: Uuid::now_v7(),
        ticket_hash: hex::encode(params.players[7].ticket_hash),
        ticket_preimage: Some("ab".repeat(32)),
        settled: true,
        entry_id: Some(Uuid::now_v7()),
        entry_user: Some(player.public_key().to_hex()),
        entry_pubkey: Some(hex::encode(keys[7].base_point_mul().serialize())),
        ..Default::default()
    };
    let records = recovery.entry_records(&competition, std::slice::from_ref(&ticket));
    let (user, record) = &records[0];
    let contract_record = record.contract.as_ref().unwrap();
    assert_eq!(contract_record.player_index, 7);
    assert_eq!(contract_record.funding_outpoint, funding.to_string());
    let pruned = contract_record.pruned_signatures.as_ref().unwrap();
    assert_eq!(pruned.outcome_tx_signatures.len(), 39);
    assert_eq!(pruned.split_tx_signatures.len(), 40);
    assert!(pruned.expiry_tx_signature.is_some());
    let record_bytes = serde_json::to_string(record).unwrap().len();
    assert!(
        record_bytes < MAX_ENTRY_RECORD_BYTES,
        "entry record {record_bytes} bytes"
    );
    let event = recovery.entry_event(user, record, 9).unwrap();
    let plaintext =
        nip44::decrypt(player.secret_key(), &recovery.public_key(), &event.content).unwrap();
    let decrypted: EntryRecord = serde_json::from_str(&plaintext).unwrap();
    let decrypted = decrypted.contract.unwrap();
    assert_eq!(decrypted.pruned_signatures.as_ref(), Some(pruned));
}

#[test]
fn small_competition_contents_are_published_as_they_are() {
    let id = Uuid::now_v7();
    let content = json!({ "v": 1, "type": "competition", "competition_id": id }).to_string();
    let contents = split_competition_content(id, &content).unwrap();
    assert_eq!(
        contents,
        vec![(format!("competition:{id}"), content.clone())]
    );
    assert_eq!(
        join_competition_contents(std::slice::from_ref(&content)).unwrap(),
        content
    );
}

#[tokio::test]
async fn the_outbox_retries_until_every_relay_takes_an_event() {
    let (store, _directory) = store().await;
    let steady_seen = Arc::new(AtomicUsize::new(0));
    let seen = steady_seen.clone();
    let steady = super::relay::test_relay::spawn(Arc::new(move |_: &serde_json::Value| {
        seen.fetch_add(1, SeqCst);
        Some((true, String::new()))
    }))
    .await;
    let flaky_seen = Arc::new(AtomicUsize::new(0));
    let seen = flaky_seen.clone();
    let flaky = super::relay::test_relay::spawn(Arc::new(move |_: &serde_json::Value| {
        let attempt = seen.fetch_add(1, SeqCst);
        Some((attempt > 0, "rate-limited: slow down".to_string()))
    }))
    .await;
    let relays = vec![steady.clone(), flaky.clone()];
    let recovery = recovery(relays.clone());
    let player = Keys::new(secret(2)).public_key();
    let event = recovery
        .wallet_event(&player, &recovery.wallet_record("blob"), 100)
        .unwrap();
    let d_tag = recovery.wallet_d_tag(&player);
    let now = 1_000;
    store
        .put_recovery_events(
            vec![outbox(d_tag.clone(), "wallet", Some(&player), None, &event)],
            now,
            None,
        )
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 1);

    // One relay took it and the other refused, so it waits for its retry.
    let mut health = RelayHealth::default();
    publish_due(&store, &relays, now, &mut health)
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 1);
    assert!(store.due_recovery_events(now, 10).await.unwrap().is_empty());
    let retry_at = now + retry_delay(1);
    let due = store.due_recovery_events(retry_at, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].attempts, 1);
    assert_eq!(due[0].accepted_relays, vec![steady.clone()]);

    // The retry goes only to the relay that refused.
    publish_due(&store, &relays, retry_at, &mut health)
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 0);
    assert_eq!(steady_seen.load(SeqCst), 1);
    assert_eq!(flaky_seen.load(SeqCst), 2);

    // A new version is due again for every relay. An attempt on the old version leaves it due.
    let newer = recovery
        .wallet_event(&player, &recovery.wallet_record("blob 2"), 101)
        .unwrap();
    store
        .put_recovery_events(
            vec![outbox(d_tag.clone(), "wallet", Some(&player), None, &newer)],
            retry_at,
            None,
        )
        .await
        .unwrap();
    store
        .record_recovery_attempts(vec![crate::domain::RecoveryAttempt {
            d_tag: d_tag.clone(),
            content_sha256: content_digest(&event.content),
            deletion: None,
            attempts: 0,
            accepted_before: Vec::new(),
            accepted_relays: relays.clone(),
            published_at: Some(retry_at),
            next_attempt_at: retry_at,
            error: None,
        }])
        .await
        .unwrap();
    let due = store.due_recovery_events(retry_at, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].attempts, 0);
    assert!(due[0].accepted_relays.is_empty());
    assert!(due[0].event_json.contains(&newer.id.to_hex()));
}

/// An event one relay keeps refusing stops after its attempts once another relay took it; one
/// waiting for a relay that cannot be reached keeps waiting, so a long outage leaves no gap.
#[tokio::test]
async fn an_event_one_relay_refuses_stops_after_its_attempts_but_waits_for_an_unreachable_one() {
    let (store, _directory) = store().await;
    let steady = super::relay::test_relay::spawn(Arc::new(|_: &serde_json::Value| {
        Some((true, String::new()))
    }))
    .await;
    let refusing = super::relay::test_relay::spawn(Arc::new(|_: &serde_json::Value| {
        Some((false, "blocked: not here".to_string()))
    }))
    .await;
    // Nothing listens here.
    let unreachable = "ws://127.0.0.1:1".to_string();
    let recovery = recovery(vec![steady.clone()]);
    let wallet = |byte: u8| {
        let player = Keys::new(secret(byte)).public_key();
        let event = recovery
            .wallet_event(&player, &recovery.wallet_record("blob"), 100)
            .unwrap();
        outbox(
            recovery.wallet_d_tag(&player),
            "wallet",
            Some(&player),
            None,
            &event,
        )
    };
    let mut health = RelayHealth::default();

    let relays = vec![steady.clone(), refusing];
    store
        .put_recovery_events(vec![wallet(2)], 0, None)
        .await
        .unwrap();
    let mut now = 0;
    for attempt in 1..=MAX_ATTEMPTS {
        assert_eq!(store.recovery_outbox_depth().await.unwrap(), 1, "{attempt}");
        publish_due(&store, &relays, now, &mut health)
            .await
            .unwrap();
        now += retry_delay(attempt);
    }
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 0);

    let relays = vec![steady, unreachable.clone()];
    store
        .put_recovery_events(vec![wallet(3)], now, None)
        .await
        .unwrap();
    for attempt in 1..=MAX_ATTEMPTS + 2 {
        publish_due(&store, &relays, now, &mut health)
            .await
            .unwrap();
        now += retry_delay(attempt);
    }
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 1);
    assert!(health.is_down(&unreachable));
}

/// A relay that was down for a while used to leave most of the outbox waiting out hour-long
/// retries once it came back. Retries now wait at most five minutes, and a relay that answers
/// again has everything waiting offered at once.
#[tokio::test]
async fn a_relay_that_answers_again_gets_the_backlog_at_once() {
    let (store, _directory) = store().await;
    let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay = super::relay::test_relay::spawn_switchable(
        Arc::new(|_: &serde_json::Value| Some((true, String::new()))),
        up.clone(),
    )
    .await;
    let relays = vec![relay.clone()];
    let recovery = recovery(relays.clone());
    let wallet = |byte: u8, created_at: i64| {
        let player = Keys::new(secret(byte)).public_key();
        let event = recovery
            .wallet_event(&player, &recovery.wallet_record("blob"), created_at)
            .unwrap();
        outbox(
            recovery.wallet_d_tag(&player),
            "wallet",
            Some(&player),
            None,
            &event,
        )
    };
    let mut now = 1_000;
    store
        .put_recovery_events(vec![wallet(2, 1_000), wallet(3, 1_000)], now, None)
        .await
        .unwrap();

    // While the relay is down each retry waits longer, but never more than five minutes.
    let mut health = RelayHealth::default();
    for wait in [60, 120, 240, MAX_RETRY_DELAY_SECS, 300, 300] {
        publish_due(&store, &relays, now, &mut health)
            .await
            .unwrap();
        assert!(health.is_down(&relay));
        assert!(
            store
                .due_recovery_events(now + wait - 1, 10)
                .await
                .unwrap()
                .is_empty(),
            "{wait}"
        );
        assert_eq!(
            store
                .due_recovery_events(now + wait, 10)
                .await
                .unwrap()
                .len(),
            2
        );
        now += wait;
    }

    // The relay is back a minute after the last failure, long before the two records' next
    // retry. A new record goes out at once, and the two waiting are made due with it.
    up.store(true, std::sync::atomic::Ordering::SeqCst);
    let now = now - MAX_RETRY_DELAY_SECS + DOWN_RELAY_PROBE_SECS;
    assert!(store.due_recovery_events(now, 10).await.unwrap().is_empty());
    store
        .put_recovery_events(vec![wallet(4, now)], now, None)
        .await
        .unwrap();
    publish_due(&store, &relays, now, &mut health)
        .await
        .unwrap();
    assert!(!health.is_down(&relay));
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 2);
    assert_eq!(store.due_recovery_events(now, 10).await.unwrap().len(), 2);
    publish_due(&store, &relays, now, &mut health)
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 0);
}

/// A republish forgets that the named relays took each live record, and the records come due a
/// few per tick; a publish that read a record before the republish does not undo it.
#[tokio::test]
async fn a_republish_offers_every_live_record_again_at_a_pace() {
    let (store, _directory) = store().await;
    let old = "wss://old.example".to_string();
    let new = "wss://new.example".to_string();
    let recovery = recovery(vec![old.clone(), new.clone()]);
    let mut events = Vec::new();
    for byte in 2..7u8 {
        let player = Keys::new(secret(byte)).public_key();
        let event = recovery
            .wallet_event(&player, &recovery.wallet_record("blob"), 10)
            .unwrap();
        events.push(outbox(
            recovery.wallet_d_tag(&player),
            "wallet",
            Some(&player),
            None,
            &event,
        ));
    }
    store.put_recovery_events(events, 10, None).await.unwrap();
    // Both relays took everything, as before the new relay was added.
    let due = store.due_recovery_events(10, 10).await.unwrap();
    store
        .record_recovery_attempts(
            due.iter()
                .map(|event| crate::domain::RecoveryAttempt {
                    d_tag: event.d_tag.clone(),
                    content_sha256: event.content_sha256.clone(),
                    deletion: None,
                    attempts: event.attempts,
                    accepted_before: event.accepted_relays.clone(),
                    accepted_relays: vec![old.clone()],
                    published_at: Some(10),
                    next_attempt_at: 10,
                    error: None,
                })
                .collect(),
        )
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 0);
    assert_eq!(store.recovery_relay_missing(&old).await.unwrap(), 0);
    assert_eq!(store.recovery_relay_missing(&new).await.unwrap(), 5);

    let queued = store
        .requeue_recovery_records(vec![new.clone()], 100, 2, 5)
        .await
        .unwrap();
    assert_eq!(queued, 5);
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 5);
    // A relay coming back, or a restart, does not undo the pace.
    assert_eq!(store.reset_recovery_backoff(100).await.unwrap(), 0);
    // Two per tick of five seconds.
    assert_eq!(store.due_recovery_events(100, 10).await.unwrap().len(), 2);
    assert_eq!(store.due_recovery_events(105, 10).await.unwrap().len(), 4);
    let due = store.due_recovery_events(110, 10).await.unwrap();
    assert_eq!(due.len(), 5);
    // The relay that already had them keeps them; only the new one is offered them.
    assert!(due
        .iter()
        .all(|event| event.accepted_relays == [old.clone()]));
    assert!(due.iter().all(|event| event.attempts == 0));

    // An attempt recorded from a read made before a re-queue changes nothing.
    let first = &due[0];
    store
        .record_recovery_attempts(vec![crate::domain::RecoveryAttempt {
            d_tag: first.d_tag.clone(),
            content_sha256: first.content_sha256.clone(),
            deletion: None,
            attempts: 3,
            accepted_before: vec![old.clone()],
            accepted_relays: vec![old.clone(), new.clone()],
            published_at: Some(110),
            next_attempt_at: 400,
            error: None,
        }])
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 5);

    // Republishing to every relay forgets them all.
    store
        .requeue_recovery_records(Vec::new(), 200, 50, 5)
        .await
        .unwrap();
    let due = store.due_recovery_events(200, 10).await.unwrap();
    assert_eq!(due.len(), 5);
    assert!(due.iter().all(|event| event.accepted_relays.is_empty()));
}

#[tokio::test]
async fn a_recovery_file_holds_only_its_players_records() {
    let (store, _directory) = store().await;
    let recovery = recovery(vec!["wss://relay.example".into()]);
    let alice = Keys::new(secret(2));
    let bob = Keys::new(secret(3));
    let alice_competition = Uuid::now_v7();
    let bob_competition = Uuid::now_v7();
    let mut events = Vec::new();
    for (keys, competition) in [(&alice, alice_competition), (&bob, bob_competition)] {
        let user = keys.public_key();
        let record = EntryRecord {
            competition_id: competition,
            ..sample_record(&recovery, &user)
        };
        let entry = recovery.entry_event(&user, &record, 10).unwrap();
        events.push(outbox(
            recovery.entry_d_tag(&user, record.entry_id),
            "entry",
            Some(&user),
            Some(competition),
            &entry,
        ));
        let wallet = recovery
            .wallet_event(&user, &recovery.wallet_record("blob"), 10)
            .unwrap();
        events.push(outbox(
            recovery.wallet_d_tag(&user),
            "wallet",
            Some(&user),
            None,
            &wallet,
        ));
        let d_tag = format!("competition:{competition}");
        let content = json!({ "v": 1, "type": "competition", "competition_id": competition });
        let contract = recovery
            .competition_event(competition, d_tag.clone(), content.to_string(), 10)
            .unwrap();
        events.push(outbox(
            d_tag,
            "competition",
            None,
            Some(competition),
            &contract,
        ));
    }
    store
        .put_recovery_events(events, 10, Some(10))
        .await
        .unwrap();

    let rows = store
        .recovery_kit_events(&alice.public_key().to_hex())
        .await
        .unwrap();
    let kit = recovery
        .kit(&alice.public_key(), Some("alice blob"), &rows, 20)
        .unwrap();
    assert_eq!(kit.kit_type, "coordinator-recovery-kit");
    assert_eq!(kit.v, 2);
    assert_eq!(kit.user_pubkey, alice.public_key().to_hex());
    assert_eq!(kit.coordinator_pubkey, recovery.public_key().to_hex());
    assert_eq!(kit.relays, vec!["wss://relay.example".to_string()]);
    assert_eq!(kit.events.len(), 3);
    for event in &kit.events {
        event.verify().unwrap();
        assert_eq!(event.pubkey, recovery.public_key());
        assert_eq!(event.kind, RECOVERY_EVENT_KIND);
    }
    let event_by_d = |prefix: &str| {
        kit.events
            .iter()
            .find(|ev| {
                ev.tags.iter().any(|tag| {
                    matches!(tag.as_slice(), [key, val, ..] if key == "d" && val.starts_with(prefix))
                })
            })
            .cloned()
            .expect("expected event by d tag")
    };
    let alice_blind = recovery.blind(&alice.public_key());
    let wallet_ev = event_by_d(&format!("{alice_blind}:wallet"));
    let entry_ev = event_by_d(&format!("{alice_blind}:entry:"));
    let comp_ev = event_by_d(&format!("competition:{alice_competition}"));

    let record: EntryRecord = serde_json::from_str(
        &nip44::decrypt(
            alice.secret_key(),
            &recovery.public_key(),
            &entry_ev.content,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(record.user_pubkey, alice.public_key().to_hex());
    assert_eq!(record.competition_id, alice_competition);
    assert!(nip44::decrypt(bob.secret_key(), &recovery.public_key(), &entry_ev.content).is_err());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&comp_ev.content).unwrap(),
        json!({ "v": 1, "type": "competition", "competition_id": alice_competition })
    );
    let wallet: WalletRecord = serde_json::from_str(
        &nip44::decrypt(
            alice.secret_key(),
            &recovery.public_key(),
            &wallet_ev.content,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(wallet.wallet_blob, "alice blob");
    let file = serde_json::to_string(&kit).unwrap();
    assert!(!file.contains(&bob_competition.to_string()));
    assert!(!file.contains(&bob.public_key().to_hex()));
    // Recovery file v2 must never carry a sealed nsec or username.
    let kit_json: serde_json::Value = serde_json::from_str(&file).unwrap();
    let obj = kit_json.as_object().unwrap();
    for forbidden in [
        "username",
        "encrypted_nsec",
        "sealed_nsec",
        "nsec",
        "password",
    ] {
        assert!(
            !obj.contains_key(forbidden),
            "kit must not contain {forbidden}"
        );
    }
    assert_eq!(
        kit_file_name("npub1qqqqqqqqqqqqqqqqqqqqqqq"),
        "coordinator-recovery-npub1qqqqqqqqqqq.json"
    );
}

#[tokio::test]
async fn player_records_and_deletions_reach_player_relay_without_delaying_operator_relays() {
    use super::publisher::{publish_due_player_relays_with, MAX_PLAYER_RELAY_ATTEMPTS};
    use super::relay::test_relay;
    use crate::domain::RecoveryDeletion;
    use std::sync::{Arc, Mutex};

    let (store, _dir) = store().await;
    let recovery = recovery(Vec::new());
    let alice = Keys::generate();
    let alice_hex = alice.public_key().to_hex();
    let bob = Keys::generate();
    let bob_hex = bob.public_key().to_hex();

    let op_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let good_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let op_capture = op_received.clone();
    let good_capture = good_received.clone();

    let op_relay = test_relay::spawn(Arc::new(move |ev| {
        if let Some(id) = ev["id"].as_str() {
            op_capture.lock().unwrap().push(id.to_string());
        }
        Some((true, String::new()))
    }))
    .await;
    let good_player_relay = test_relay::spawn(Arc::new(move |ev| {
        if let Some(id) = ev["id"].as_str() {
            good_capture.lock().unwrap().push(id.to_string());
        }
        Some((true, String::new()))
    }))
    .await;
    let refusing_player_relay =
        test_relay::spawn(Arc::new(|_| Some((false, "restricted: paid relay".into())))).await;

    // 1. Alice has a live wallet, entry, and competition contract BEFORE adding her relays
    //    (verifies backfill on add) plus Bob has an unrelated competition contract.
    let alice_comp = Uuid::now_v7();
    let bob_comp = Uuid::now_v7();
    let alice_entry_id = Uuid::now_v7();
    let alice_wallet_ev = recovery
        .wallet_event(
            &alice.public_key(),
            &recovery.wallet_record("alice-blob"),
            100,
        )
        .unwrap();
    let mut alice_entry = sample_record(&recovery, &alice.public_key());
    alice_entry.competition_id = alice_comp;
    alice_entry.entry_id = alice_entry_id;
    let alice_entry_ev = recovery
        .entry_event(&alice.public_key(), &alice_entry, 101)
        .unwrap();
    let alice_comp_ev = EventBuilder::new(RECOVERY_EVENT_KIND, r#"{"v":1,"type":"competition"}"#)
        .tags([Tag::identifier(format!("competition:{alice_comp}"))])
        .custom_created_at(Timestamp::from(102))
        .sign_with_keys(&recovery.keys)
        .unwrap();
    let bob_comp_ev = EventBuilder::new(RECOVERY_EVENT_KIND, r#"{"v":1,"type":"competition"}"#)
        .tags([Tag::identifier(format!("competition:{bob_comp}"))])
        .custom_created_at(Timestamp::from(103))
        .sign_with_keys(&recovery.keys)
        .unwrap();

    store
        .put_recovery_events(
            vec![
                RecoveryOutboxEvent {
                    d_tag: recovery.wallet_d_tag(&alice.public_key()),
                    kind: "wallet",
                    user_pubkey: Some(alice_hex.clone()),
                    competition_id: None,
                    content_sha256: "w1".into(),
                    event_json: serde_json::to_string(&alice_wallet_ev).unwrap(),
                    created_at: 100,
                },
                RecoveryOutboxEvent {
                    d_tag: recovery.entry_d_tag(&alice.public_key(), alice_entry_id),
                    kind: "entry",
                    user_pubkey: Some(alice_hex.clone()),
                    competition_id: Some(alice_comp),
                    content_sha256: "e1".into(),
                    event_json: serde_json::to_string(&alice_entry_ev).unwrap(),
                    created_at: 101,
                },
                RecoveryOutboxEvent {
                    d_tag: format!("competition:{alice_comp}"),
                    kind: "competition",
                    user_pubkey: None,
                    competition_id: Some(alice_comp),
                    content_sha256: "c1".into(),
                    event_json: serde_json::to_string(&alice_comp_ev).unwrap(),
                    created_at: 102,
                },
                RecoveryOutboxEvent {
                    d_tag: format!("competition:{bob_comp}"),
                    kind: "competition",
                    user_pubkey: None,
                    competition_id: Some(bob_comp),
                    content_sha256: "c2".into(),
                    event_json: serde_json::to_string(&bob_comp_ev).unwrap(),
                    created_at: 103,
                },
            ],
            100,
            None,
        )
        .await
        .unwrap();
    let _ = bob_hex;

    // 2. Alice adds both her good relay and her refusing relay, and backfills her live records.
    store
        .set_player_recovery_relays(
            alice_hex.clone(),
            vec![good_player_relay.clone(), refusing_player_relay.clone()],
            110,
        )
        .await
        .unwrap();
    for relay in [&good_player_relay, &refusing_player_relay] {
        let queued = store
            .backfill_player_recovery_relay(alice_hex.clone(), relay.clone(), 110, 5, 5)
            .await
            .unwrap();
        assert_eq!(
            queued, 3,
            "Alice's wallet, entry, and entered competition should backfill"
        );
    }

    // 3. Operator relay publishing succeeds immediately and sets published_at even while
    //    Alice's refusing player relay is still pending/failing.
    let mut health = RelayHealth::default();
    publish_due(&store, std::slice::from_ref(&op_relay), 120, &mut health)
        .await
        .unwrap();
    assert_eq!(store.recovery_outbox_depth().await.unwrap(), 0);
    assert_eq!(op_received.lock().unwrap().len(), 4);

    // 4. Player relay fan-out delivers Alice's 3 records (and NOT Bob's) to good_player_relay,
    //    and records refusal reason on refusing_player_relay.
    publish_due_player_relays_with(&store, 120, |relay, batch| async move {
        publish_to_relay(&relay, &batch, std::time::Duration::from_secs(5)).await
    })
    .await
    .unwrap();
    {
        let got = good_received.lock().unwrap();
        assert!(got.contains(&alice_wallet_ev.id.to_hex()));
        assert!(got.contains(&alice_entry_ev.id.to_hex()));
        assert!(got.contains(&alice_comp_ev.id.to_hex()));
        assert!(!got.contains(&bob_comp_ev.id.to_hex()));
    }

    let saved = store.player_recovery_relays(&alice_hex).await.unwrap();
    let good_row = saved.iter().find(|r| r.url == good_player_relay).unwrap();
    assert_eq!(good_row.last_accepted_at, Some(120));
    assert!(good_row.last_error.is_none());
    let picky_row = saved
        .iter()
        .find(|r| r.url == refusing_player_relay)
        .unwrap();
    assert_eq!(
        picky_row.last_error.as_deref(),
        Some("restricted: paid relay")
    );

    // 5. After MAX_PLAYER_RELAY_ATTEMPTS, refusing_player_relay stops being retried.
    for step in 1..=(MAX_PLAYER_RELAY_ATTEMPTS + 2) {
        let t = 120 + i64::from(step) * 86_400;
        publish_due_player_relays_with(&store, t, |relay, batch| async move {
            publish_to_relay(&relay, &batch, std::time::Duration::from_secs(5)).await
        })
        .await
        .unwrap();
    }
    let remaining = store
        .due_player_deliveries(10_000_000, MAX_PLAYER_RELAY_ATTEMPTS, 50)
        .await
        .unwrap();
    assert!(
        remaining.is_empty(),
        "refusing player relay must stop retrying after attempt cap"
    );

    // 6. Deletions of retired records go to player relays too.
    let del_ts = 20_000_000;
    let entry_d = recovery.entry_d_tag(&alice.public_key(), alice_entry_id);
    store
        .set_recovery_settled(vec![entry_d.clone()], vec![], del_ts - 10)
        .await
        .unwrap();
    let del_ev = recovery
        .deletion_event(&entry_d, &alice_entry_ev.id.to_hex(), del_ts)
        .unwrap();
    let retired = store
        .put_recovery_deletions(
            vec![RecoveryDeletion {
                d_tag: entry_d,
                content_sha256: "e1".into(),
                created_at: 101,
                deleted_at: del_ts,
                deletion_json: serde_json::to_string(&del_ev).unwrap(),
            }],
            del_ts,
            Some(del_ts),
        )
        .await
        .unwrap();
    assert_eq!(retired, 1);
    publish_due_player_relays_with(&store, del_ts, |relay, batch| async move {
        publish_to_relay(&relay, &batch, std::time::Duration::from_secs(5)).await
    })
    .await
    .unwrap();
    assert!(good_received.lock().unwrap().contains(&del_ev.id.to_hex()));
}

#[tokio::test]
async fn passkey_key_records_and_shared_relay_deliveries_are_isolated() {
    let (store, _dir) = store().await;
    let recovery = recovery(vec![]);
    let alice = Keys::generate();
    let bob = Keys::generate();
    let alice_hex = alice.public_key().to_hex();
    let bob_hex = bob.public_key().to_hex();
    let shared_relay = "wss://shared.relay.example".to_string();
    let comp_id = Uuid::now_v7();

    // 1. Inserting a `kind = "key"` passkey recovery record alongside a wallet record succeeds
    //    (CHECK constraint permits 'key') and `recovery_outbox_states(None)` returns BOTH so
    //    unchanged/retired passkey records deduplicate cleanly.
    let wallet_d = recovery.wallet_d_tag(&alice.public_key());
    let key_d = recovery.key_d_tag(&alice.public_key());
    let alice_entry_d = recovery.entry_d_tag(&alice.public_key(), Uuid::now_v7());
    let bob_entry_d = recovery.entry_d_tag(&bob.public_key(), Uuid::now_v7());
    let comp_d = format!("competition:{comp_id}");

    store
        .put_recovery_events(
            vec![
                RecoveryOutboxEvent {
                    d_tag: wallet_d.clone(),
                    kind: "wallet",
                    user_pubkey: Some(alice_hex.clone()),
                    competition_id: None,
                    content_sha256: "w-hash".into(),
                    event_json: r#"{"id":"w1"}"#.into(),
                    created_at: 100,
                },
                RecoveryOutboxEvent {
                    d_tag: key_d.clone(),
                    kind: "key",
                    user_pubkey: Some(alice_hex.clone()),
                    competition_id: None,
                    content_sha256: "k-hash".into(),
                    event_json: r#"{"id":"k1"}"#.into(),
                    created_at: 100,
                },
                RecoveryOutboxEvent {
                    d_tag: alice_entry_d,
                    kind: "entry",
                    user_pubkey: Some(alice_hex.clone()),
                    competition_id: Some(comp_id),
                    content_sha256: "ae-hash".into(),
                    event_json: r#"{"id":"ae1"}"#.into(),
                    created_at: 101,
                },
                RecoveryOutboxEvent {
                    d_tag: bob_entry_d,
                    kind: "entry",
                    user_pubkey: Some(bob_hex.clone()),
                    competition_id: Some(comp_id),
                    content_sha256: "be-hash".into(),
                    event_json: r#"{"id":"be1"}"#.into(),
                    created_at: 101,
                },
                RecoveryOutboxEvent {
                    d_tag: comp_d.clone(),
                    kind: "competition",
                    user_pubkey: None,
                    competition_id: Some(comp_id),
                    content_sha256: "c-hash".into(),
                    event_json: r#"{"id":"c1"}"#.into(),
                    created_at: 102,
                },
            ],
            100,
            None,
        )
        .await
        .unwrap();

    let states = store.recovery_outbox_states(None).await.unwrap();
    assert!(states.contains_key(&wallet_d));
    assert!(
        states.contains_key(&key_d),
        "recovery_outbox_states(None) must include kind='key' so passkey records deduplicate"
    );

    // 2. Both Alice and Bob configure the same relay URL (which is also queried as an operator
    //    relay). Partitioned PK ensures independent delivery rows for Alice, Bob, and operator.
    store
        .set_player_recovery_relays(alice_hex.clone(), vec![shared_relay.clone()], 110)
        .await
        .unwrap();
    store
        .set_player_recovery_relays(bob_hex.clone(), vec![shared_relay.clone()], 110)
        .await
        .unwrap();
    store
        .backfill_player_recovery_relay(alice_hex.clone(), shared_relay.clone(), 110, 10, 5)
        .await
        .unwrap();
    store
        .backfill_player_recovery_relay(bob_hex.clone(), shared_relay.clone(), 110, 10, 5)
        .await
        .unwrap();

    // Alice removes the shared relay; Bob's pending competition delivery MUST survive.
    store
        .set_player_recovery_relays(alice_hex.clone(), vec![], 120)
        .await
        .unwrap();
    let due = store.due_player_deliveries(200, 5, 50).await.unwrap();
    assert!(
        due.iter()
            .any(|d| d.d_tag == comp_d && d.user_pubkey.as_deref() == Some(bob_hex.as_str())),
        "Alice removing a shared relay must not suppress Bob's competition delivery"
    );
    assert!(
        !due.iter()
            .any(|d| d.user_pubkey.as_deref() == Some(alice_hex.as_str())),
        "Alice's unaccepted player deliveries should be cleaned up when she removes the relay"
    );

    // Bob accepting on shared_relay must not make `recovery_relay_missing` think operator accepted it.
    store
        .record_player_delivery_results(vec![PlayerDeliveryResult {
            d_tag: comp_d.clone(),
            relay_url: shared_relay.clone(),
            version: 102,
            is_deletion: false,
            user_pubkey: Some(bob_hex.clone()),
            accepted_at: Some(200),
            next_attempt_at: 200,
            error: None,
        }])
        .await
        .unwrap();
    assert_eq!(
        store.recovery_relay_missing(&shared_relay).await.unwrap(),
        5,
        "player relay acceptance must not mark operator delivery complete"
    );
}
