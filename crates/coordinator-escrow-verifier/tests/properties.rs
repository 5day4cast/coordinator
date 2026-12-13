//! Property tests for `CoordinatorVerifier` registration/policy invariants and
//! `lnurl_transport::validate_address` canonicalization & SSRF rejection.

use std::collections::BTreeMap;

use coordinator_escrow::authorization::PayoutPolicy;
use coordinator_escrow::generic::{registration, SIGN_CONTRACT};
use coordinator_escrow::payout::dlctix::{
    bitcoin::{Amount, FeeRate, Network},
    secp::Scalar,
    ContractParameters, EventLockingConditions, MarketMaker, Outcome, Player,
};
use coordinator_escrow::payout::{self, ContractAuthorization};
use coordinator_escrow_verifier::CoordinatorVerifier;
use keymeld_core::authorization::{SessionAuthorizationManifest, SignedSessionManifest};
use keymeld_core::escrow::{
    ApplicationContext, EscrowContext, PublicKeyBytes, Recipient, SignedEscrowPolicy,
};
use keymeld_core::protocol::SubsetDefinition;
use keymeld_core::{SessionId, UserId};
use keymeld_enclave::escrow_verifier::{EscrowVerifier, RegistrationView};
use proptest::prelude::*;
use uuid::Uuid;

fn public_key_bytes(secret: u8) -> Vec<u8> {
    secp256k1::PublicKey::from_secret_key(
        &secp256k1::Secp256k1::new(),
        &secp256k1::SecretKey::from_byte_array([secret; 32]).unwrap(),
    )
    .serialize()
    .to_vec()
}

fn build_registration_fixture(
    funding_sats: u64,
    locktime_delta: u16,
    automatic_address: Option<String>,
) -> (SignedSessionManifest, SignedEscrowPolicy) {
    let user = UserId::new_v7();
    let maker = UserId::new_v7();
    let manifest = SignedSessionManifest::sign(
        SessionAuthorizationManifest {
            keygen_session_id: SessionId::new_v7(),
            coordinator_user_id: maker.clone(),
            creator_pubkey: public_key_bytes(11),
            signing_pubkey: public_key_bytes(12),
            session_public_key: public_key_bytes(10),
            participant_verifiers: BTreeMap::from([
                (user.clone(), public_key_bytes(13)),
                (maker.clone(), public_key_bytes(17)),
            ]),
            timeout_secs: 3600,
            max_signing_sessions: None,
            encrypted_taproot_tweak: "encrypted".into(),
            subset_definitions: vec![SubsetDefinition {
                subset_id: Uuid::from_u128(1),
                participants: vec![user.clone()],
            }],
            deposit_scope: None,
        },
        &[11; 32],
    )
    .unwrap();
    let params = ContractParameters {
        market_maker: MarketMaker {
            pubkey: Scalar::from_slice(&[18; 32]).unwrap().base_point_mul(),
        },
        players: vec![Player {
            pubkey: Scalar::from_slice(&[14; 32]).unwrap().base_point_mul(),
            ticket_hash: payout::sha256(&[5; 32]),
            payout_hash: payout::sha256(&[6; 32]),
        }],
        event: EventLockingConditions {
            locking_points: vec![Scalar::from_slice(&[4; 32])
                .unwrap()
                .base_point_mul()
                .into()],
            expiry: Some(500_000),
        },
        outcome_payouts: BTreeMap::from([
            (Outcome::Attestation(0), BTreeMap::from([(0, 100)])),
            (Outcome::Expiry, BTreeMap::from([(0, 100)])),
        ]),
        fee_rate: FeeRate::from_sat_per_vb_u32(1),
        funding_value: Amount::from_sat(funding_sats),
        relative_locktime_block_delta: locktime_delta,
        anchor: None,
        outcome_bound_splits: false,
    };
    let terms = ContractAuthorization {
        competition_id: Uuid::now_v7(),
        entry_id: Uuid::now_v7(),
        network: Network::Regtest,
        player_index: 0,
        player_count: 1,
        ticket_hash: params.players[0].ticket_hash,
        payout_hash: params.players[0].payout_hash,
        market_maker: params.market_maker.clone(),
        event: params.event.clone(),
        outcome_payouts: params.outcome_payouts.clone(),
        funding_value: params.funding_value,
        relative_locktime_block_delta: locktime_delta,
        max_fee_rate: params.fee_rate,
    };
    let context = EscrowContext {
        keygen_session_id: manifest.manifest.keygen_session_id.clone(),
        user_id: user,
        escrow_id: terms.entry_id,
        manifest_digest: manifest.digest().unwrap().try_into().unwrap(),
        application: ApplicationContext::commit("placeholder".into(), 1, &[]).unwrap(),
    };
    let reg = registration(
        context,
        &[14; 32],
        PayoutPolicy {
            queued_entry: None,
            automatic_lightning_address: automatic_address,
            allow_invoice_fallback: true,
            release_entry_key_after_payment: true,
            contract_terms: serde_json::to_string(&terms).unwrap(),
            ark_escrow: None,
        },
        &[6; 32],
        Recipient {
            encryption_public_key: PublicKeyBytes::new(&public_key_bytes(18)).unwrap(),
        },
    )
    .unwrap();
    (manifest, reg.policy.clone())
}

proptest! {
    #[test]
    fn verifier_accepts_valid_registration_and_rejects_any_policy_tampering(
        funding_sats in 10_000u64..=10_000_000,
        locktime_delta in 1u16..=1000,
        tamper_kind in 0u8..4,
        byte_idx in 0usize..32,
        xor_mask in 1u8..=255,
    ) {
        let verifier = CoordinatorVerifier::default();
        let (manifest, policy) = build_registration_fixture(funding_sats, locktime_delta, None);
        let valid_view = RegistrationView {
            manifest: &manifest,
            policy: &policy,
            restoring: false,
        };
        prop_assert!(verifier.validate_registration(valid_view).is_ok());

        let mut tampered = policy.clone();
        match tamper_kind {
            0 => {
                // Flip a bit in application commitment
                tampered.policy.context.application.commitment[byte_idx] ^= xor_mask;
            }
            1 => {
                // Bump verifier version
                if let Some(v) = tampered.policy.verifier.as_mut() {
                    v.version = v.version.wrapping_add(1);
                }
            }
            2 => {
                // Remove a required permission grant
                tampered.policy.grants.remove(SIGN_CONTRACT);
            }
            _ => {
                // Flip a byte in the manifest digest bound in context
                tampered.policy.context.manifest_digest[byte_idx] ^= xor_mask;
            }
        }
        let tampered_view = RegistrationView {
            manifest: &manifest,
            policy: &tampered,
            restoring: false,
        };
        prop_assert!(verifier.validate_registration(tampered_view).is_err());
    }

    #[test]
    fn default_verifier_rejects_automatic_lnurl_on_fresh_registration_but_allows_restore(
        funding_sats in 10_000u64..=1_000_000,
    ) {
        let verifier = CoordinatorVerifier::default();
        let (manifest, policy) = build_registration_fixture(
            funding_sats,
            72,
            Some("alice+prize@wallet.example".into()),
        );
        let fresh_view = RegistrationView {
            manifest: &manifest,
            policy: &policy,
            restoring: false,
        };
        prop_assert!(verifier.validate_registration(fresh_view).is_err());
        let restore_view = RegistrationView {
            manifest: &manifest,
            policy: &policy,
            restoring: true,
        };
        prop_assert!(verifier.validate_registration(restore_view).is_ok());
    }
}

#[cfg(feature = "lnurl")]
mod lnurl_address_properties {
    use coordinator_escrow_verifier::lnurl_transport::validate_address;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn valid_lightning_addresses_canonicalize_idempotently(
            user in "[a-z0-9][a-z0-9._+-]{0,20}",
            label1 in "[A-Za-z0-9]{1,12}",
            label2 in "[A-Za-z]{2,8}",
            pad_left in "[ ]{0,3}",
            pad_right in "[ ]{0,3}",
        ) {
            prop_assume!(user != "." && user != "..");
            let tld_lower = label2.to_ascii_lowercase();
            prop_assume!(tld_lower != "onion");
            let raw = format!("{pad_left}{user}@{label1}.{label2}{pad_right}");
            let canon = validate_address(&raw).unwrap();
            let expected = format!(
                "{user}@{}.{}",
                label1.to_ascii_lowercase(),
                label2.to_ascii_lowercase()
            );
            prop_assert_eq!(&canon, &expected);
            // Idempotency
            prop_assert_eq!(validate_address(&canon).unwrap(), canon);
        }

        #[test]
        fn rejects_ssrf_private_ipv4_onion_and_path_traversal_addresses(
            user in "[a-z0-9]{1,12}",
            a in prop_oneof![Just(10u8), Just(127u8)],
            b in any::<u8>(),
            c in any::<u8>(),
            d in any::<u8>(),
            onion_label in "[a-z2-7]{8,16}",
        ) {
            let candidates = [
                format!("{user}@{a}.{b}.{c}.{d}"),
                format!("{user}@169.254.{c}.{d}"),
                format!("{user}@192.168.{c}.{d}"),
                format!("{user}@{onion_label}.onion"),
                format!("{user}@localhost"),
                format!("{user}/../x@wallet.example"),
                format!("{user}@wallet.example:443"),
            ];
            for candidate in &candidates {
                prop_assert!(validate_address(candidate).is_err());
            }
        }
    }
}
