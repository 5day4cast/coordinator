//! Property-based tests for `coordinator` fee conservation, payout split
//! conservation, preimage verification, and ticket preimage sealing.

use std::collections::BTreeMap;

use base64::Engine;
use bitcoin::Amount;
use coordinator::domain::{
    verify_payout_preimage, winner_payout_sats, CoordinatorFee, TicketCipher,
};
use dlctix::{
    attestation_locking_point,
    secp::{Point, Scalar},
    ContractParameters, MarketMaker, Outcome, PayoutWeights, Player,
};
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn test_point(seed: u8) -> Point {
    let mut bytes = [0u8; 32];
    bytes[31] = seed.max(1);
    Scalar::from_slice(&bytes).unwrap().base_point_mul()
}

proptest! {
    #[test]
    fn coordinator_fee_round_trips_and_is_monotone_bounded(
        bps1 in 0u32..=10_000u32,
        bps2 in 0u32..=10_000u32,
        sats1 in 0u64..=100_000_000u64,
        sats2 in 0u64..=100_000_000u64,
    ) {
        let f1 = CoordinatorFee::from_basis_points(bps1).unwrap();
        let f2 = CoordinatorFee::from_basis_points(bps2).unwrap();

        // percent_text -> parse_percent round-trip.
        let reparsed = CoordinatorFee::parse_percent(&f1.percent_text()).unwrap();
        prop_assert_eq!(reparsed, f1);

        // JSON serialize -> deserialize round-trip.
        let json = serde_json::to_string(&f1).unwrap();
        let decoded: CoordinatorFee = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(decoded, f1);

        // Fee bounds: 0 <= fee_for(sats) <= sats.
        let fee1 = f1.fee_for(sats1);
        prop_assert!(fee1 <= sats1);
        if bps1 == 0 {
            prop_assert_eq!(fee1, 0);
        }
        if bps1 == 10_000 {
            prop_assert_eq!(fee1, sats1);
        }

        // Monotonicity in sats and basis points.
        if sats1 <= sats2 {
            prop_assert!(f1.fee_for(sats1) <= f1.fee_for(sats2));
        } else {
            prop_assert!(f1.fee_for(sats1) >= f1.fee_for(sats2));
        }
        if bps1 <= bps2 {
            prop_assert!(f1.fee_for(sats1) <= f2.fee_for(sats1));
        } else {
            prop_assert!(f1.fee_for(sats1) >= f2.fee_for(sats1));
        }
    }

    #[test]
    fn coordinator_fee_rejects_above_100_percent(bps in 10_001u32..=1_000_000u32) {
        prop_assert!(CoordinatorFee::from_basis_points(bps).is_err());
    }

    #[test]
    fn ticket_cipher_round_trip_and_tamper_rejection(
        coord_key in any::<[u8; 32]>(),
        preimage in any::<[u8; 32]>(),
        ticket_id_raw in any::<u128>(),
        flip_idx in 0usize..60usize,
        flip_bit in 0u8..8u8,
    ) {
        let cipher = TicketCipher::from_coordinator_key(&coord_key);
        let ticket_id = Uuid::from_u128(ticket_id_raw);
        let hash_hex = hex::encode(Sha256::digest(preimage));

        let sealed = cipher.seal(ticket_id, &hash_hex, &preimage).unwrap();
        prop_assert_eq!(sealed.len(), 60);
        prop_assert_eq!(cipher.open(ticket_id, &hash_hex, &sealed).unwrap(), preimage);

        // 1-bit tamper anywhere fails AEAD verification.
        let mut tampered = sealed.clone();
        tampered[flip_idx] ^= 1u8 << flip_bit;
        prop_assert!(cipher.open(ticket_id, &hash_hex, &tampered).is_err());

        // Cross-ticket AAD binding.
        let other_id = Uuid::from_u128(ticket_id_raw ^ 1);
        prop_assert!(cipher.open(other_id, &hash_hex, &sealed).is_err());

        // Wrong coordinator key fails.
        let mut other_key = coord_key;
        other_key[0] ^= 1;
        let other_cipher = TicketCipher::from_coordinator_key(&other_key);
        prop_assert!(other_cipher.open(ticket_id, &hash_hex, &sealed).is_err());
    }

    #[test]
    fn verify_payout_preimage_accepts_hex_and_base64_and_rejects_flips(
        preimage in any::<[u8; 32]>(),
        flip_idx in 0usize..32usize,
    ) {
        let hash_hex = hex::encode(Sha256::digest(preimage));
        let lower_hex = hex::encode(preimage);
        let upper_hex = lower_hex.to_ascii_uppercase();
        let b64_std = base64::engine::general_purpose::STANDARD.encode(preimage);
        let b64_url = base64::engine::general_purpose::URL_SAFE.encode(preimage);

        prop_assert_eq!(verify_payout_preimage(&lower_hex, &hash_hex).unwrap(), preimage);
        prop_assert_eq!(verify_payout_preimage(&upper_hex, &hash_hex).unwrap(), preimage);
        prop_assert_eq!(verify_payout_preimage(&b64_std, &hash_hex).unwrap(), preimage);
        prop_assert_eq!(verify_payout_preimage(&b64_url, &hash_hex).unwrap(), preimage);

        let mut bad = preimage;
        bad[flip_idx] ^= 1;
        prop_assert!(verify_payout_preimage(&hex::encode(bad), &hash_hex).is_err());
    }

    #[test]
    fn winner_payout_sats_conserves_funding_pool(
        funding_sats in 10_000u64..=100_000_000u64,
        weights in prop::collection::vec(1u64..=1_000u64, 1..=6),
    ) {
        let n = weights.len();
        let players: Vec<Player> = (0..=n)
            .map(|i| Player {
                pubkey: test_point((i + 1) as u8),
                ticket_hash: [i as u8; 32],
                payout_hash: [(i + 50) as u8; 32],
            })
            .collect();
        let outcome = Outcome::Attestation(0);
        let payout_weights: PayoutWeights = weights
            .iter()
            .enumerate()
            .map(|(i, &w)| (i, w))
            .collect();
        let mut outcome_payouts = BTreeMap::new();
        outcome_payouts.insert(outcome, payout_weights);

        let params = ContractParameters {
            market_maker: MarketMaker {
                pubkey: test_point(99),
            },
            players: players.clone(),
            event: dlctix::EventLockingConditions {
                locking_points: vec![attestation_locking_point(
                    test_point(100),
                    test_point(101),
                    b"outcome-0",
                )],
                expiry: None,
            },
            outcome_payouts,
            fee_rate: dlctix::bitcoin::FeeRate::from_sat_per_vb_u32(1),
            funding_value: Amount::from_sat(funding_sats),
            relative_locktime_block_delta: 6,
            anchor: None,
            outcome_bound_splits: false,
        };

        let mut sum = 0u64;
        for (i, player) in players.iter().take(n).enumerate() {
            let payout = winner_payout_sats(&params, &outcome, &player.pubkey).unwrap();
            prop_assert!(payout > 0);
            sum += payout;
            // Weight monotonicity against first winner.
            let first = winner_payout_sats(&params, &outcome, &players[0].pubkey).unwrap();
            if weights[i] >= weights[0] {
                prop_assert!(payout >= first);
            } else {
                prop_assert!(payout <= first);
            }
        }
        // Conservation: integer floor sum never exceeds funding_sats and loses at most n-1 sats.
        prop_assert!(sum <= funding_sats);
        prop_assert!(funding_sats - sum < n as u64);

        // Non-winning player is rejected.
        prop_assert!(winner_payout_sats(&params, &outcome, &players[n].pubkey).is_err());
    }
}
