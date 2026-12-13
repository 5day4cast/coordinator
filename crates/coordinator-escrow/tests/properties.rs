//! Property-based tests for `coordinator-escrow` deterministic pool formation,
//! payout witness request authentication, and ranking outcome enumeration.

use std::collections::{BTreeMap, BTreeSet};

use coordinator_ark_escrow::{
    EntryEscrow, EscrowPath, EscrowTerms, RefundSwap, RelativeTimelock, SwapTerms,
};
use coordinator_escrow::ark::{
    check_refund_deadline, forfeit_digest, MAX_REFUND_DEADLINE_SECS, MIN_REFUND_DEADLINE_SECS,
};
use coordinator_escrow::authorization::PayoutPolicy;
use coordinator_escrow::generic;
use coordinator_escrow::oracle_statement::{ranking_outcomes, ObservationTerms, ScoringRules};
use coordinator_escrow::payout::{self, ContractAuthorization};
use coordinator_escrow::payout_witness::{AuthenticationKey, Claim, Request, Reservation};
use coordinator_escrow::pools::{self, Formation, PoolRules, MAX_POOL_PLAYERS, MIN_POOL_PLAYERS};
use coordinator_escrow::queued::{
    deposit_scope, pool_places, QueuedTerms, MULTI_PLACE_MIN_PLAYERS,
};
use coordinator_escrow::refund_invoice;
use dlctix::bitcoin::absolute::LockTime;
use dlctix::bitcoin::hashes::Hash;
use dlctix::bitcoin::key::{Keypair, Secp256k1};
use dlctix::bitcoin::taproot::LeafVersion;
use dlctix::bitcoin::transaction::Version;
use dlctix::bitcoin::{
    Amount, BlockHash, FeeRate, Network, OutPoint, Psbt, ScriptBuf, Sequence, Transaction, TxIn,
    TxOut, Txid, Witness, XOnlyPublicKey,
};
use dlctix::secp::Scalar;
use dlctix::{EventLockingConditions, MarketMaker, Outcome};
use keymeld_core::escrow::{ApplicationContext, EscrowContext, PublicKeyBytes, Recipient};
use keymeld_core::{SessionId, UserId};
use proptest::prelude::*;
use uuid::Uuid;

fn valid_rules_strategy() -> impl Strategy<Value = PoolRules> {
    (MIN_POOL_PLAYERS..=(MAX_POOL_PLAYERS / 2)).prop_flat_map(|min| {
        let lo = (2 * min - 1).max(min);
        (Just(min), lo..=MAX_POOL_PLAYERS).prop_map(|(min, max)| PoolRules::new(min, max).unwrap())
    })
}

proptest! {
    #[test]
    fn pool_rules_sizes_always_satisfy_bounds_and_balance(
        rules in valid_rules_strategy(),
        tickets in 0usize..=200usize,
    ) {
        match rules.sizes(tickets) {
            None => {
                prop_assert!(tickets < rules.min_players());
            }
            Some(sizes) => {
                prop_assert!(tickets >= rules.min_players());
                let sum: usize = sizes.iter().sum();
                prop_assert_eq!(sum, tickets);
                for &sz in &sizes {
                    prop_assert!(sz >= rules.min_players());
                    prop_assert!(sz <= rules.max_players());
                }
                let min_sz = *sizes.iter().min().unwrap();
                let max_sz = *sizes.iter().max().unwrap();
                prop_assert!(max_sz - min_sz <= 1, "pool sizes must differ by at most 1");
            }
        }
    }

    #[test]
    fn pool_formation_is_permutation_invariant_exact_partition_and_verifiable(
        rules in valid_rules_strategy(),
        raw_tickets in prop::collection::btree_set(any::<u128>(), 0..=60),
        comp_id in any::<u128>(),
        block_bytes in any::<[u8; 32]>(),
        rotate in 0usize..60usize,
    ) {
        let competition_id = Uuid::from_u128(comp_id);
        let block_hash = BlockHash::from_byte_array(block_bytes);
        let tickets: Vec<Uuid> = raw_tickets.into_iter().map(Uuid::from_u128).collect();

        let mut rotated = tickets.clone();
        if !rotated.is_empty() {
            let shift = rotate % rotated.len();
            rotated.rotate_left(shift);
        }
        let mut reversed = tickets.clone();
        reversed.reverse();

        let f1 = pools::form(&rules, competition_id, &tickets, &block_hash).unwrap();
        let f2 = pools::form(&rules, competition_id, &rotated, &block_hash).unwrap();
        let f3 = pools::form(&rules, competition_id, &reversed, &block_hash).unwrap();
        prop_assert_eq!(&f1, &f2);
        prop_assert_eq!(&f1, &f3);

        match f1 {
            Formation::TooFew => {
                prop_assert!(tickets.len() < rules.min_players());
            }
            Formation::Pools { seed, pools } => {
                let flattened: Vec<Uuid> = pools.iter().flatten().copied().collect();
                prop_assert_eq!(flattened.len(), tickets.len());
                let expected_set: BTreeSet<Uuid> = tickets.iter().copied().collect();
                let actual_set: BTreeSet<Uuid> = flattened.iter().copied().collect();
                prop_assert_eq!(actual_set, expected_set);

                // `check` reproduces exact same seed.
                let checked = pools::check(&rules, competition_id, &block_hash, &pools).unwrap();
                prop_assert_eq!(checked, seed);

                // Swapping any two tickets in a pool always breaks `check`.
                let mut swapped = pools.clone();
                swapped[0].swap(0, 1);
                prop_assert!(pools::check(&rules, competition_id, &block_hash, &swapped).is_err());

                // Flipping a bit in block_hash always changes the deterministic seed.
                let mut wrong_block = block_bytes;
                wrong_block[0] ^= 1;
                let wrong_hash = BlockHash::from_byte_array(wrong_block);
                let wrong_seed = pools::seed(competition_id, &tickets, &wrong_hash).unwrap();
                prop_assert_ne!(wrong_seed, seed);
            }
        }
    }

    #[test]
    fn witness_auth_key_round_trip_and_tamper_rejection(
        key_bytes in any::<[u8; 32]>(),
        ledger_id in any::<u128>(),
        nonce in any::<[u8; 32]>(),
        session_id in any::<u128>(),
        user_id in any::<u128>(),
        claim_id in any::<u128>(),
        payment_hash in any::<[u8; 32]>(),
        executing in any::<bool>(),
    ) {
        let key = AuthenticationKey::from_hex(&hex::encode(key_bytes)).unwrap();
        let req = Request {
            ledger_id: Uuid::from_u128(ledger_id),
            nonce,
            reservation: Reservation {
                claim: Claim {
                    session_id: Uuid::from_u128(session_id),
                    user_id: Uuid::from_u128(user_id),
                    claim_id: Uuid::from_u128(claim_id),
                },
                payment_hash,
                executing,
            },
        };

        let signed = key.sign_request(req).unwrap();
        prop_assert!(key.verify_request(&signed).is_ok());

        // Mutating executing flag or payment hash invalidates MAC.
        let mut bad_exec = signed.clone();
        bad_exec.payload.reservation.executing = !bad_exec.payload.reservation.executing;
        prop_assert!(key.verify_request(&bad_exec).is_err());

        let mut bad_hash = signed.clone();
        bad_hash.payload.reservation.payment_hash[0] ^= 1;
        prop_assert!(key.verify_request(&bad_hash).is_err());

        // Wrong key rejects.
        let mut other_key_bytes = key_bytes;
        other_key_bytes[0] ^= 1;
        let other_key = AuthenticationKey::from_hex(&hex::encode(other_key_bytes)).unwrap();
        prop_assert!(other_key.verify_request(&signed).is_err());
    }

    #[test]
    fn ranking_outcomes_count_and_uniqueness(
        entries in 2usize..=6usize,
        places in 1usize..=3usize,
    ) {
        let places = places.min(entries - 1);
        let outcomes = ranking_outcomes(entries, places);
        let expected_perms: usize = (entries - places + 1..=entries).product();
        prop_assert_eq!(outcomes.len(), expected_perms + 1);
        let unique: BTreeSet<Vec<usize>> = outcomes.iter().cloned().collect();
        prop_assert_eq!(unique.len(), outcomes.len());
        // Last outcome is always refund-all.
        let refund_all: Vec<usize> = (0..entries).collect();
        prop_assert_eq!(outcomes.last().unwrap(), &refund_all);
    }

    #[test]
    fn check_refund_deadline_enforces_exact_time_window(
        now in 1_700_000_000u32..=1_900_000_000u32,
        offset in 0u32..=(48 * 60 * 60),
    ) {
        let secp = Secp256k1::new();
        let xonly = |b: u8| {
            Keypair::from_seckey_slice(&secp, &[b; 32])
                .unwrap()
                .x_only_public_key()
                .0
        };
        let deadline_ts = now.saturating_add(offset);
        let deadline = LockTime::from_time(deadline_ts).unwrap();
        let exit_delay = RelativeTimelock::Seconds(2048);
        let reclaim = SwapTerms::unilateral_reclaim_delay_for(deadline, exit_delay, now).unwrap();
        let swap = RefundSwap::new(SwapTerms {
            player: xonly(1),
            swapper: xonly(2),
            server: xonly(3),
            payment_hash: [9u8; 32],
            deadline,
            exit_delay,
            unilateral_reclaim_delay: reclaim,
        })
        .unwrap();

        let ok = check_refund_deadline(&swap, now).is_ok();
        let in_window = (MIN_REFUND_DEADLINE_SECS..=MAX_REFUND_DEADLINE_SECS).contains(&offset);
        prop_assert_eq!(ok, in_window);
    }

    #[test]
    fn forfeit_digest_binds_connector_chain_and_commitment_txid(
        commitment_bytes in any::<[u8; 32]>(),
        escrow_sats in 1_000u64..=10_000_000u64,
        chain_len in 1usize..=4usize,
    ) {
        let secp = Secp256k1::new();
        let xonly = |b: u8| {
            Keypair::from_seckey_slice(&secp, &[b; 32])
                .unwrap()
                .x_only_public_key()
                .0
        };
        let escrow = EntryEscrow::new(EscrowTerms {
            player: xonly(1),
            coordinator: xonly(2),
            server: xonly(3),
            refund_locktime: LockTime::from_time(1_790_000_000).unwrap(),
            exit_delay: RelativeTimelock::Seconds(2048),
            unilateral_refund_delay: RelativeTimelock::Seconds(2048 * 10),
        })
        .unwrap();

        let commitment_txid = Txid::from_byte_array(commitment_bytes);
        // Build connector chain from root (spending commitment_txid) down to leaf.
        let mut root_to_leaf: Vec<Transaction> = Vec::with_capacity(chain_len);
        let mut prev_txid = commitment_txid;
        for i in 0..chain_len {
            let tx = Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::new(prev_txid, i as u32),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                }],
                output: vec![TxOut {
                    value: Amount::from_sat(330),
                    script_pubkey: ScriptBuf::new_p2tr(&secp, xonly(4), None),
                }],
            };
            prev_txid = tx.compute_txid();
            root_to_leaf.push(tx);
        }
        // `forfeit_digest` expects `[leaf, ..., root]`.
        let connectors: Vec<Transaction> = root_to_leaf.into_iter().rev().collect();
        let leaf_txid = connectors[0].compute_txid();

        let unsigned = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![
                TxIn {
                    previous_output: OutPoint::new(leaf_txid, 0),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                },
                TxIn {
                    previous_output: OutPoint::new(Txid::from_byte_array([0x55; 32]), 0),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::new(),
                },
            ],
            output: vec![TxOut {
                value: Amount::from_sat(escrow_sats + 330),
                script_pubkey: ScriptBuf::new_p2tr(&secp, xonly(5), None),
            }],
        };
        let mut psbt = Psbt::from_unsigned_tx(unsigned).unwrap();
        psbt.inputs[0].witness_utxo = Some(connectors[0].output[0].clone());
        psbt.inputs[1].witness_utxo = Some(TxOut {
            value: Amount::from_sat(escrow_sats),
            script_pubkey: escrow.script_pubkey(),
        });
        psbt.inputs[1].tap_scripts.insert(
            escrow.control_block(EscrowPath::Funding),
            (
                escrow.script(EscrowPath::Funding).clone(),
                LeafVersion::TapScript,
            ),
        );

        let d1 = forfeit_digest(&escrow, &psbt, &connectors, commitment_txid).unwrap();
        let d2 = forfeit_digest(&escrow, &psbt, &connectors, commitment_txid).unwrap();
        prop_assert_eq!(d1, d2);

        // Wrong commitment_txid must be rejected.
        let mut wrong_bytes = commitment_bytes;
        wrong_bytes[0] ^= 1;
        let wrong_txid = Txid::from_byte_array(wrong_bytes);
        prop_assert!(forfeit_digest(&escrow, &psbt, &connectors, wrong_txid).is_err());

        // Empty connector chain must be rejected.
        prop_assert!(forfeit_digest(&escrow, &psbt, &[], commitment_txid).is_err());
    }

    #[test]
    fn refund_invoice_digest_and_verify_reject_tampering(
        priv_seed in 1u8..=200,
        invoice in "lnbc[0-9a-z]{10,60}",
        other_suffix in "[a-z0-9]{1,8}",
    ) {
        let privkey = [priv_seed; 32];
        let secp = secp256k1::Secp256k1::new();
        let sk = secp256k1::SecretKey::from_byte_array(privkey).unwrap();
        let kp = secp256k1::Keypair::from_secret_key(&secp, &sk);
        let mm_pub = Scalar::from_slice(&[3; 32]).unwrap().base_point_mul();
        let terms = ContractAuthorization {
            competition_id: Uuid::now_v7(),
            entry_id: Uuid::now_v7(),
            network: Network::Regtest,
            player_index: 0,
            player_count: 1,
            ticket_hash: [5; 32],
            payout_hash: payout::sha256(&[6; 32]),
            market_maker: MarketMaker { pubkey: mm_pub },
            event: EventLockingConditions {
                locking_points: vec![Scalar::from_slice(&[4; 32])
                    .unwrap()
                    .base_point_mul()
                    .into()],
                expiry: Some(500_000),
            },
            outcome_payouts: BTreeMap::from([(Outcome::Attestation(0), BTreeMap::from([(0, 100)]))]),
            funding_value: Amount::from_sat(100_000),
            relative_locktime_block_delta: 72,
            max_fee_rate: FeeRate::from_sat_per_vb_u32(1),
        };
        let policy = PayoutPolicy {
            queued_entry: None,
            automatic_lightning_address: None,
            allow_invoice_fallback: true,
            release_entry_key_after_payment: true,
            contract_terms: serde_json::to_string(&terms).unwrap(),
            ark_escrow: None,
        };
        let signed_policy = generic::registration(
            EscrowContext {
                keygen_session_id: SessionId::new_v7(),
                user_id: UserId::new_v7(),
                escrow_id: terms.entry_id,
                manifest_digest: [7; 32],
                application: ApplicationContext::commit("placeholder".into(), 1, &[]).unwrap(),
            },
            &privkey,
            policy,
            &[6; 32],
            Recipient {
                encryption_public_key: PublicKeyBytes::new(&mm_pub.serialize()).unwrap(),
            },
        )
        .unwrap()
        .policy
        .clone();

        let d = refund_invoice::digest(&signed_policy, &invoice).unwrap();
        let sig = secp.sign_schnorr_no_aux_rand(&d, &kp).to_string();
        prop_assert!(refund_invoice::verify(&signed_policy, &invoice, &sig).is_ok());

        // Different invoice fails verification and has a different digest.
        let other_invoice = format!("{invoice}{other_suffix}");
        prop_assert_ne!(
            refund_invoice::digest(&signed_policy, &other_invoice).unwrap(),
            d
        );
        prop_assert!(refund_invoice::verify(&signed_policy, &other_invoice, &sig).is_err());

        // Signature from a different key fails verification.
        let other_sk = secp256k1::SecretKey::from_byte_array([priv_seed.wrapping_add(1).max(1); 32])
            .unwrap();
        let other_kp = secp256k1::Keypair::from_secret_key(&secp, &other_sk);
        let bad_sig = secp.sign_schnorr_no_aux_rand(&d, &other_kp).to_string();
        prop_assert!(refund_invoice::verify(&signed_policy, &invoice, &bad_sig).is_err());
    }

    #[test]
    fn queued_terms_validate_deposit_scope_and_pool_places_invariants(
        stake_sats in 1_000u64..=1_000_000u64,
        places in 1u32..=2u32,
        players in 2usize..=30usize,
        comp_id_raw in any::<u128>(),
    ) {
        // pool_places threshold invariant
        let computed = pool_places(places, players);
        if players < MULTI_PLACE_MIN_PLAYERS as usize {
            prop_assert_eq!(computed, 1);
        } else {
            prop_assert_eq!(computed, places);
        }

        let oracle_pk = XOnlyPublicKey::from_slice(
            &Scalar::from_slice(&[7; 32]).unwrap().base_point_mul().serialize_xonly(),
        )
        .unwrap();
        let max_players = if places > 1 { 15 } else { 25 };
        let terms = QueuedTerms {
            competition_id: Uuid::from_u128(comp_id_raw),
            network: Network::Signet,
            market_maker: MarketMaker {
                pubkey: Scalar::from_slice(&[3; 32]).unwrap().base_point_mul(),
            },
            oracle_pubkey: oracle_pk.to_string(),
            signing_date: 1_790_172_800,
            expiry: 1_790_259_200,
            observation: ObservationTerms {
                source: "noaa_weather".into(),
                start_observation_date: 1_790_000_000,
                end_observation_date: 1_790_086_400,
                targets: vec!["KORD".into()],
                scoring_fields: vec!["temp_high".into()],
                number_of_values_per_entry: 1,
                scoring_rules: ScoringRules::Fixed,
                lines: vec![],
            },
            number_of_places_win: places,
            multi_place_min_players: (places > 1).then_some(MULTI_PLACE_MIN_PLAYERS),
            pool_rules: PoolRules::new(2, max_players).unwrap(),
            stake_sats,
            relative_locktime_block_delta: 72,
            max_fee_rate: FeeRate::from_sat_per_vb_u32(10),
            streak: None,
        };
        prop_assert!(terms.validate().is_ok());

        // Deposit scope is deterministic and commits to every term.
        let (sess1, d1) = deposit_scope(&terms).unwrap();
        let (sess2, d2) = deposit_scope(&terms).unwrap();
        prop_assert_eq!(sess1, sess2);
        prop_assert_eq!(d1, d2);

        let mut modified = terms.clone();
        modified.stake_sats = stake_sats.saturating_add(1);
        let (_, d_mod) = deposit_scope(&modified).unwrap();
        prop_assert_ne!(d1, d_mod);

        // Zero stake fails validation.
        let mut bad_stake = terms.clone();
        bad_stake.stake_sats = 0;
        prop_assert!(bad_stake.validate().is_err());

        // Inverted window fails validation.
        let mut bad_window = terms;
        bad_window.observation.start_observation_date = bad_window.observation.end_observation_date;
        prop_assert!(bad_window.validate().is_err());
    }
}

#[cfg(feature = "networking")]
mod lnurl_relay_properties {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use coordinator_escrow::lnurl_relay::{is_public_ip, validate_dns_host};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn dns_host_validation_accepts_valid_hostnames_and_rejects_onion_and_bad_labels(
            l1 in "[a-zA-Z0-9][a-zA-Z0-9-]{0,12}[a-zA-Z0-9]",
            l2 in "[a-zA-Z]{2,8}",
            onion_prefix in "[a-z2-7]{8,16}",
        ) {
            prop_assume!(!l2.eq_ignore_ascii_case("onion"));
            let valid = format!("{l1}.{l2}");
            prop_assert!(validate_dns_host(&valid).is_ok());

            // .onion (any case), single label, leading/trailing hyphen, empty label rejected.
            let invalid = [
                format!("{onion_prefix}.onion"),
                format!("{onion_prefix}.ONION"),
                l1.clone(),
                format!("-{l1}.{l2}"),
                format!("{l1}-.{l2}"),
                format!("{l1}..{l2}"),
            ];
            for host in &invalid {
                prop_assert!(validate_dns_host(host).is_err());
            }
        }

        #[test]
        fn is_public_ip_rejects_all_private_loopback_link_local_and_special_ranges(
            b in any::<u8>(),
            c in any::<u8>(),
            d in any::<u8>(),
            cgnat_b in 64u8..=127u8,
            rfc1918_b in 16u8..=31u8,
            multicast_a in 224u8..=255u8,
            v6_tail in any::<u16>(),
        ) {
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(0, b, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(10, b, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(100, cgnat_b, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(127, b, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(169, 254, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(172, rfc1918_b, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(192, 168, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V4(Ipv4Addr::new(multicast_a, b, c, d))));
            prop_assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
            prop_assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, v6_tail))));
            prop_assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, v6_tail))));
            prop_assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, v6_tail))));
            prop_assert!(!is_public_ip(IpAddr::V6(Ipv6Addr::new(0x2002, 0x7f00, 0x0001, 0, 0, 0, 0, v6_tail))));
        }
    }
}
