//! Property-based tests for `coordinator` fee conservation, payout split
//! conservation, preimage verification, and ticket preimage sealing.

use std::collections::BTreeMap;

use base64::Engine;
use bitcoin::Amount;
use coordinator::config::NetworkFeeSettings;
use coordinator::domain::leaderboard::progress::{
    best_points_for, payout_order, pick_state, points, scored_points, showdown_points, standings,
    Metric, PickState, Rule, Trend,
};
use coordinator::domain::{
    network_fee_sats, verify_payout_preimage, winner_payout_sats, Competition, CoordinatorFee,
    CreateEvent, NetworkFeeQuote, TicketCipher, TicketPrice,
};
use coordinator::infra::oracle::{ScoringRules, ValueOptions};
use dlctix::{
    attestation_locking_point,
    secp::{Point, Scalar},
    ContractParameters, MarketMaker, Outcome, PayoutWeights, Player,
};
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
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

    #[test]
    fn progress_points_never_exceed_best_points_and_agree_with_pick_state(
        metric_idx in 0usize..3,
        pick_idx in 0usize..3,
        rules_idx in 0usize..3,
        captain in any::<bool>(),
        forecast in -50.0f64..150.0,
        observed in -50.0f64..150.0,
        lower in -10.0f64..0.0,
        upper in 0.0f64..10.0,
    ) {
        let metric = Metric::ALL[metric_idx];
        let pick = [ValueOptions::Under, ValueOptions::Par, ValueOptions::Over][pick_idx].clone();
        let rules = [ScoringRules::Fixed, ScoringRules::Lines, ScoringRules::Showdown][rules_idx];
        let rule = match rules {
            ScoringRules::Fixed => Some(Rule::Fixed),
            ScoringRules::Lines | ScoringRules::Showdown | ScoringRules::ShowdownAdjusted | ScoringRules::Streak => {
                Some(Rule::Line { lower, upper })
            }
        };

        let scored = scored_points(rules, &pick, metric, rule, Some(forecast), Some(observed), captain);
        let best = best_points_for(rules, &pick, rule, captain);
        prop_assert!(scored <= best, "scored {scored} > best {best}");

        // Plain points agree with pick_state on whether the pick is currently right.
        let p = points(&pick, metric, rule, Some(forecast), Some(observed));
        let st = pick_state(&pick, metric, rule, Some(forecast), Some(observed));
        let right_now = matches!(st, PickState::LockedIn | PickState::OnTrack);
        prop_assert_eq!(p > 0, right_now);

        // Showdown captain doubling invariant and bonus bounds.
        let sd_plain = showdown_points(&pick, rule, Some(forecast), Some(observed), false);
        let sd_cap = showdown_points(&pick, rule, Some(forecast), Some(observed), true);
        prop_assert_eq!(sd_cap, sd_plain * 2);
        prop_assert!(sd_plain == 0 || (100..=150).contains(&sd_plain));
    }

    #[test]
    fn pick_state_terminal_states_are_monotone_under_trend(
        metric_idx in 0usize..3,
        pick_idx in 0usize..3,
        use_line in any::<bool>(),
        forecast in -20.0f64..120.0,
        obs1 in -20.0f64..120.0,
        delta in 0.0f64..50.0,
        lower in -5.0f64..0.0,
        upper in 0.0f64..5.0,
    ) {
        let metric = Metric::ALL[metric_idx];
        let pick = [ValueOptions::Under, ValueOptions::Par, ValueOptions::Over][pick_idx].clone();
        let rule = if use_line {
            Some(Rule::Line { lower, upper })
        } else {
            Some(Rule::Fixed)
        };
        let obs2 = match metric.trend() {
            Trend::Rises => obs1 + delta,
            Trend::Falls => obs1 - delta,
            Trend::PhaseLattice => obs1,
        };
        let s1 = pick_state(&pick, metric, rule, Some(forecast), Some(obs1));
        let s2 = pick_state(&pick, metric, rule, Some(forecast), Some(obs2));

        // Once LockedIn or Out, further movement in the metric's trend direction cannot undo it.
        if s1 == PickState::LockedIn {
            prop_assert_eq!(s2, PickState::LockedIn);
        }
        if s1 == PickState::Out {
            prop_assert_eq!(s2, PickState::Out);
        }
    }

    #[test]
    fn standings_and_payout_order_satisfy_ranking_and_tiebreaker_invariants(
        raw in prop::collection::vec((0u64..1_000, any::<u128>()), 0..20),
    ) {
        let scores: Vec<u64> = raw.iter().map(|(s, _)| *s).collect();
        let st = standings(&scores);
        prop_assert_eq!(st.len(), scores.len());
        for i in 0..st.len() {
            prop_assert!(st[i].rank >= 1 && st[i].rank <= st.len());
            prop_assert_eq!(st[i].score, scores[i]);
            for j in 0..st.len() {
                if scores[i] == scores[j] {
                    prop_assert_eq!(st[i].rank, st[j].rank);
                } else if scores[i] > scores[j] {
                    prop_assert!(st[i].rank < st[j].rank);
                }
            }
        }

        let keyed: Vec<(u64, Uuid)> = raw.iter().map(|&(s, id)| (s, Uuid::from_u128(id))).collect();
        let order = payout_order(&keyed);
        prop_assert_eq!(order.len(), keyed.len());
        let mut sorted_idx = order.clone();
        sorted_idx.sort_unstable();
        prop_assert_eq!(sorted_idx, (0..keyed.len()).collect::<Vec<_>>());
        for pair in order.windows(2) {
            let (s_a, id_a) = keyed[pair[0]];
            let (s_b, id_b) = keyed[pair[1]];
            prop_assert!(s_a > s_b || (s_a == s_b && id_a <= id_b));
        }
    }

    #[test]
    fn network_fee_and_ticket_price_conserve_sums_and_monotonicity(
        rate1 in 0.0f64..500.0,
        rate_delta in 0.0f64..500.0,
        mult1 in 100u64..=300,
        mult_delta in 0u64..=200,
        entry_fee in 1_000usize..=1_000_000,
        coord_bps in 0u32..=2_000,
        net_fee in 0u64..=100_000,
        pause_bps in 0u64..=5_000,
    ) {
        let rate2 = rate1 + rate_delta;
        let s1 = NetworkFeeSettings {
            multiplier_percent: mult1,
            ..NetworkFeeSettings::default()
        };
        let s2 = NetworkFeeSettings {
            multiplier_percent: mult1 + mult_delta,
            ..s1.clone()
        };
        let f_r1 = network_fee_sats(&s1, rate1).unwrap();
        let f_r2 = network_fee_sats(&s1, rate2).unwrap();
        let f_m2 = network_fee_sats(&s2, rate1).unwrap();
        prop_assert!(f_r1 <= f_r2);
        prop_assert!(f_r1 <= f_m2);

        let disabled = NetworkFeeSettings {
            enabled: false,
            ..s1.clone()
        };
        prop_assert_eq!(network_fee_sats(&disabled, rate2).unwrap(), 0);

        // TicketPrice sum conservation
        let now = OffsetDateTime::now_utc();
        let comp = Competition::new(&CreateEvent {
            id: Uuid::now_v7(),
            signing_date: now + time::Duration::hours(3),
            start_observation_date: now + time::Duration::hours(1),
            end_observation_date: now + time::Duration::hours(2),
            locations: vec!["KDEN".into()],
            number_of_values_per_entry: 3,
            number_of_places_win: 1,
            total_allowed_entries: 2,
            entry_fee,
            coordinator_fee: CoordinatorFee::from_basis_points(coord_bps).unwrap(),
            total_competition_pool: entry_fee * 2,
            relative_locktime_block_delta: Some(72),
            unlisted: false,
            scoring_rules: None,
            scoring_fields: None,
            max_entries_per_player: 1,
            contract_options: None,
            streak: None,
        });
        let price = TicketPrice::new(&comp, net_fee).unwrap();
        prop_assert_eq!(
            price.entry_fee_sats + price.coordinator_fee_sats + price.network_fee_sats,
            price.ticket_price_sats
        );
        prop_assert_eq!(
            price.escrow_fee_sats(),
            price.coordinator_fee_sats + price.network_fee_sats
        );

        // NetworkFeeQuote::pauses monotonicity in fee and anti-monotonicity in entry_fee
        let q_low = NetworkFeeQuote {
            enabled: true,
            network_fee_sats: f_r1,
            sat_per_vb: rate1,
            conf_target: 2,
            pool_players: 5,
            multiplier_percent: mult1,
            pause_above_entry_bps: pause_bps,
            arkade_unavailable: false,
        };
        let q_high = NetworkFeeQuote {
            network_fee_sats: f_r2,
            sat_per_vb: rate2,
            ..q_low
        };
        if pause_bps == 0 {
            prop_assert!(!q_low.pauses(entry_fee as u64));
            prop_assert!(!q_high.pauses(entry_fee as u64));
        }
        if q_low.pauses(entry_fee as u64) {
            prop_assert!(q_high.pauses(entry_fee as u64));
        }
        if q_low.pauses((entry_fee as u64).saturating_add(10_000)) {
            prop_assert!(q_low.pauses(entry_fee as u64));
        }
        let q_off = NetworkFeeQuote {
            enabled: false,
            ..q_high
        };
        prop_assert!(!q_off.pauses(entry_fee as u64));
    }
}
