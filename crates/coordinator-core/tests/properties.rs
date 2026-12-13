//! Property tests for `coordinator-core` types serde round-trips, `deny_unknown_fields`,
//! and `verify_registration_policy` tamper rejection.

use coordinator_core::types::{
    Comparison, CompetitionStatusKind, DataSourceConfig, DataSourceType, MetricConfig,
    ObservationChoice, ObservationWindow, PayoutRegistrationRequest, RegistrationAssignment,
    ScoringConfig, Tiebreaker,
};
use proptest::prelude::*;
use uuid::Uuid;

proptest! {
    #[test]
    fn registration_assignment_json_round_trips(
        session_id in "[a-z0-9-]{1,36}",
        user_id_raw in any::<u128>(),
        manifest_hash in prop::collection::vec(any::<u8>(), 0..=32),
        enclave_id in any::<u32>(),
        enclave_key_epoch in any::<u64>(),
        enclave_public_key in "[0-9a-f]{0,66}",
        gateway_url in "https://[a-z]{1,12}\\.example",
        trusted_pcrs in prop::collection::btree_map(0u16..16, "[0-9a-f]{8,16}", 0..4),
        dangerous in any::<bool>(),
        payout_policy in proptest::option::of("[a-zA-Z0-9{}:\",]{0,32}"),
    ) {
        let orig = RegistrationAssignment {
            session_id,
            user_id: Uuid::from_u128(user_id_raw),
            manifest_hash,
            enclave_id,
            enclave_key_epoch,
            enclave_public_key,
            gateway_url,
            trusted_pcrs,
            dangerous_trust_unattested_enclaves: dangerous,
            payout_policy,
        };
        let encoded = serde_json::to_string(&orig).unwrap();
        let decoded: RegistrationAssignment = serde_json::from_str(&encoded).unwrap();
        prop_assert_eq!(decoded.session_id, orig.session_id);
        prop_assert_eq!(decoded.user_id, orig.user_id);
        prop_assert_eq!(decoded.manifest_hash, orig.manifest_hash);
        prop_assert_eq!(decoded.enclave_id, orig.enclave_id);
        prop_assert_eq!(decoded.enclave_key_epoch, orig.enclave_key_epoch);
        prop_assert_eq!(decoded.enclave_public_key, orig.enclave_public_key);
        prop_assert_eq!(decoded.gateway_url, orig.gateway_url);
        prop_assert_eq!(decoded.trusted_pcrs, orig.trusted_pcrs);
        prop_assert_eq!(
            decoded.dangerous_trust_unattested_enclaves,
            orig.dangerous_trust_unattested_enclaves
        );
        prop_assert_eq!(decoded.payout_policy, orig.payout_policy);
    }

    #[test]
    fn payout_registration_request_round_trips_and_denies_unknown_fields(
        entry_id_raw in any::<u128>(),
        payout_hash in "[0-9a-f]{64}",
        lightning_address in proptest::option::of("[a-z]{1,12}@[a-z]{1,12}\\.example"),
        allow_fallback in any::<bool>(),
        release_key in any::<bool>(),
        extra_key in "[a-z_]{3,16}",
    ) {
        prop_assume!(
            ![
                "entry_id",
                "payout_hash",
                "lightning_address",
                "allow_invoice_fallback",
                "release_entry_key_after_payment",
            ]
            .contains(&extra_key.as_str())
        );
        let orig = PayoutRegistrationRequest {
            entry_id: Uuid::from_u128(entry_id_raw),
            payout_hash,
            lightning_address,
            allow_invoice_fallback: allow_fallback,
            release_entry_key_after_payment: release_key,
        };
        let mut val = serde_json::to_value(&orig).unwrap();
        let decoded: PayoutRegistrationRequest = serde_json::from_value(val.clone()).unwrap();
        prop_assert_eq!(decoded.entry_id, orig.entry_id);
        prop_assert_eq!(decoded.payout_hash, orig.payout_hash);
        prop_assert_eq!(decoded.lightning_address, orig.lightning_address);
        prop_assert_eq!(decoded.allow_invoice_fallback, orig.allow_invoice_fallback);
        prop_assert_eq!(
            decoded.release_entry_key_after_payment,
            orig.release_entry_key_after_payment
        );

        // Unknown field must be rejected by `deny_unknown_fields`.
        val.as_object_mut()
            .unwrap()
            .insert(extra_key, serde_json::json!(true));
        prop_assert!(serde_json::from_value::<PayoutRegistrationRequest>(val).is_err());
    }

    #[test]
    fn core_config_and_window_types_round_trip(
        station in "[A-Z]{4}",
        id in "[a-z0-9_-]{1,16}",
        metric in "[a-z_]{1,16}",
        comp_idx in 0usize..3,
        status_idx in 0usize..15,
        exact_pts in any::<u32>(),
        dir_pts in any::<u32>(),
        tb_idx in 0u8..3,
        seed in any::<[u8; 32]>(),
        start_ts in 1_600_000_000i64..=1_900_000_000i64,
        span_secs in 0i64..=86_400 * 30,
        tol in proptest::option::of(-100.0f64..100.0f64),
    ) {
        let comparison = [Comparison::Over, Comparison::Equal, Comparison::Under][comp_idx];
        let choice = ObservationChoice {
            source_id: station.clone(),
            metric: metric.clone(),
            prediction: comparison,
        };
        let choice_rt: ObservationChoice =
            serde_json::from_str(&serde_json::to_string(&choice).unwrap()).unwrap();
        prop_assert_eq!(choice_rt.prediction, comparison);

        let ds = DataSourceConfig {
            id,
            source_type: DataSourceType::Weather {
                station_code: station.clone(),
            },
        };
        let ds_rt: DataSourceConfig =
            serde_json::from_str(&serde_json::to_string(&ds).unwrap()).unwrap();
        prop_assert_eq!(ds_rt.id, ds.id);
        let DataSourceType::Weather { station_code } = ds_rt.source_type;
        prop_assert_eq!(station_code, station);

        let tiebreaker = match tb_idx {
            0 => Tiebreaker::EarliestEntry,
            1 => Tiebreaker::HighestScore,
            _ => Tiebreaker::Random { seed },
        };
        let scoring = ScoringConfig {
            exact_match_points: exact_pts,
            direction_match_points: dir_pts,
            tiebreaker,
        };
        let scoring_rt: ScoringConfig =
            serde_json::from_str(&serde_json::to_string(&scoring).unwrap()).unwrap();
        prop_assert_eq!(scoring_rt.exact_match_points, exact_pts);
        prop_assert_eq!(scoring_rt.direction_match_points, dir_pts);

        let window = ObservationWindow {
            start: time::OffsetDateTime::from_unix_timestamp(start_ts).unwrap(),
            end: time::OffsetDateTime::from_unix_timestamp(start_ts + span_secs).unwrap(),
        };
        let window_rt: ObservationWindow =
            serde_json::from_str(&serde_json::to_string(&window).unwrap()).unwrap();
        prop_assert_eq!(window_rt.start, window.start);
        prop_assert_eq!(window_rt.end, window.end);

        let mc = MetricConfig {
            name: metric,
            comparison_tolerance: tol,
        };
        let mc_rt: MetricConfig =
            serde_json::from_str(&serde_json::to_string(&mc).unwrap()).unwrap();
        prop_assert_eq!(mc_rt.name, mc.name);
        prop_assert_eq!(mc_rt.comparison_tolerance, mc.comparison_tolerance);

        let statuses = [
            CompetitionStatusKind::Created,
            CompetitionStatusKind::CollectingEntries,
            CompetitionStatusKind::AwaitingEscrow,
            CompetitionStatusKind::EscrowConfirmed,
            CompetitionStatusKind::AwaitingKeygen,
            CompetitionStatusKind::AwaitingSigning,
            CompetitionStatusKind::FundingReady,
            CompetitionStatusKind::FundingBroadcasted,
            CompetitionStatusKind::FundingConfirmed,
            CompetitionStatusKind::AwaitingAttestation,
            CompetitionStatusKind::OutcomeBroadcasted,
            CompetitionStatusKind::DeltaBroadcasted,
            CompetitionStatusKind::Completed,
            CompetitionStatusKind::Failed,
            CompetitionStatusKind::Cancelled,
        ];
        let st = statuses[status_idx];
        let st_rt: CompetitionStatusKind =
            serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        prop_assert_eq!(st_rt, st);
    }
}

#[cfg(feature = "keymeld")]
mod keymeld_policy_properties {
    use std::collections::BTreeMap;

    use coordinator_core::keymeld::{
        payout::{
            self,
            dlctix::{
                bitcoin::{Amount, FeeRate, Network},
                secp::Scalar,
                EventLockingConditions, MarketMaker, Outcome,
            },
        },
        verify_registration_policy, PayoutPolicy,
    };
    use coordinator_escrow::{
        escrow::{ApplicationContext, EscrowContext, PublicKeyBytes, Recipient},
        generic,
    };
    use keymeld_sdk::{types::RegistrationContext, SessionId, UserCredentials, UserId};
    use proptest::prelude::*;
    use uuid::Uuid;

    proptest! {
        #[test]
        fn verify_registration_policy_accepts_valid_and_rejects_any_tamper(
            privkey_seed in 1u8..=200,
            preimage_seed in 1u8..=200,
            manifest_hash in any::<[u8; 32]>(),
            funding_sats in 10_000u64..=10_000_000,
            sig_flip_idx in 0usize..64,
            hash_flip_idx in 0usize..32,
            xor_mask in 1u8..=255,
        ) {
            let privkey = [privkey_seed; 32];
            let preimage = [preimage_seed; 32];
            let credentials = UserCredentials::from_private_key(&privkey).unwrap();
            let context = RegistrationContext {
                keygen_session_id: SessionId::new_v7(),
                manifest_hash: manifest_hash.to_vec(),
                user_id: UserId::new_v7(),
                enclave_id: 1.into(),
                enclave_key_epoch: 1,
                public_key: credentials.public_key_bytes(),
                auth_pubkey: credentials.public_key_bytes(),
                require_signing_approval: false,
            };
            let terms = payout::ContractAuthorization {
                competition_id: Uuid::now_v7(),
                entry_id: Uuid::now_v7(),
                network: Network::Regtest,
                player_index: 0,
                player_count: 1,
                ticket_hash: [5; 32],
                payout_hash: coordinator_escrow::escrow::sha256(&preimage),
                market_maker: MarketMaker {
                    pubkey: Scalar::from_slice(&[3; 32]).unwrap().base_point_mul(),
                },
                event: EventLockingConditions {
                    locking_points: vec![Scalar::from_slice(&[4; 32])
                        .unwrap()
                        .base_point_mul()
                        .into()],
                    expiry: Some(500_000),
                },
                outcome_payouts: BTreeMap::from([(
                    Outcome::Attestation(0),
                    BTreeMap::from([(0, 100)]),
                )]),
                funding_value: Amount::from_sat(funding_sats),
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
            let reg = generic::registration(
                EscrowContext {
                    keygen_session_id: context.keygen_session_id.clone(),
                    user_id: context.user_id.clone(),
                    escrow_id: terms.entry_id,
                    manifest_digest: manifest_hash,
                    application: ApplicationContext::commit("placeholder".into(), 1, &[]).unwrap(),
                },
                &privkey,
                policy.clone(),
                &preimage,
                Recipient {
                    encryption_public_key: PublicKeyBytes::new(
                        &terms.market_maker.pubkey.serialize(),
                    )
                    .unwrap(),
                },
            )
            .unwrap();
            let signed = reg.policy.clone();

            // Exact match succeeds; (None, None) succeeds; mismatched presence fails.
            prop_assert!(verify_registration_policy(&context, Some(&policy), Some(&signed)).is_ok());
            prop_assert!(verify_registration_policy(&context, None, None).is_ok());
            prop_assert!(verify_registration_policy(&context, Some(&policy), None).is_err());
            prop_assert!(verify_registration_policy(&context, None, Some(&signed)).is_err());

            // Flipping any bit in signature fails.
            let mut bad_sig = signed.clone();
            bad_sig.signature[sig_flip_idx] ^= xor_mask;
            prop_assert!(
                verify_registration_policy(&context, Some(&policy), Some(&bad_sig)).is_err()
            );

            // Flipping any bit in manifest_hash fails.
            let mut bad_ctx = context.clone();
            bad_ctx.manifest_hash[hash_flip_idx] ^= xor_mask;
            prop_assert!(
                verify_registration_policy(&bad_ctx, Some(&policy), Some(&signed)).is_err()
            );

            // Mutating policy payout choice fails.
            let mut bad_policy = policy;
            bad_policy.allow_invoice_fallback = !bad_policy.allow_invoice_fallback;
            prop_assert!(
                verify_registration_policy(&context, Some(&bad_policy), Some(&signed)).is_err()
            );
        }
    }
}
