//! Property-based tests for `coordinator-escrow` deterministic pool formation,
//! payout witness request authentication, and ranking outcome enumeration.

use std::collections::BTreeSet;

use coordinator_escrow::oracle_statement::ranking_outcomes;
use coordinator_escrow::payout_witness::{AuthenticationKey, Claim, Request, Reservation};
use coordinator_escrow::pools::{self, Formation, PoolRules, MAX_POOL_PLAYERS, MIN_POOL_PLAYERS};
use dlctix::bitcoin::hashes::Hash;
use dlctix::bitcoin::BlockHash;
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
}
