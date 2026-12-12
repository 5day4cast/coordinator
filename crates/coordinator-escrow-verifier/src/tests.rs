use super::*;
use coordinator_escrow::authorization::ArkEscrowPolicy;
use coordinator_escrow::generic::{
    registration, ContractItem, ARK_ESCROW_RULE, ARK_REFUND_RULE, CONTRACT_RULE, RELEASE_ENTRY_KEY,
    RELEASE_PREIMAGE, SETTLEMENT_RULE, SIGN_ARK_ESCROW, SIGN_ARK_REFUND, SIGN_CONTRACT,
};
use coordinator_escrow::payout::dlctix::{
    self,
    bitcoin::{hashes::Hash, Amount, FeeRate, Network, OutPoint},
    secp::{Point, Scalar},
    ContractParameters, EventLockingConditions, MarketMaker, Outcome, Player, TicketedDLC,
};
use coordinator_escrow::payout::lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
use coordinator_escrow::payout_protocol::SignedInvoiceAuthorization;
use keymeld_core::authorization::SessionAuthorizationManifest;
use keymeld_core::escrow::{
    ActionAttempt, ApplicationContext, EscrowContext, Recipient, ScopeSigner,
};
use keymeld_core::protocol::SubsetDefinition;
use std::time::Duration;

fn public(secret: u8) -> Vec<u8> {
    secp256k1::PublicKey::from_secret_key(
        &secp256k1::Secp256k1::new(),
        &secp256k1::SecretKey::from_byte_array([secret; 32]).unwrap(),
    )
    .serialize()
    .to_vec()
}
struct Fixture {
    manifest: SignedSessionManifest,
    policy: SignedEscrowPolicy,
    policies: BTreeMap<UserId, SignedEscrowPolicy>,
    keys: BTreeMap<UserId, PublicKeyBytes>,
    contract: ContractCommitment,
}
fn fixture(automatic: bool) -> Fixture {
    fixture_with(automatic, None)
}
fn fixture_with(automatic: bool, ark_escrow: Option<ArkEscrowPolicy>) -> Fixture {
    fixture_with_players(automatic, ark_escrow, 1)
}
fn fixture_with_players(
    automatic: bool,
    ark_escrow: Option<ArkEscrowPolicy>,
    player_count: usize,
) -> Fixture {
    let user = UserId::new_v7();
    let maker = UserId::new_v7();
    let extra_users: Vec<(UserId, u8)> = (1..player_count)
        .map(|extra| (UserId::new_v7(), 20 + extra as u8))
        .collect();
    let mut participant_verifiers =
        BTreeMap::from([(user.clone(), public(13)), (maker.clone(), public(17))]);
    for (uid, seed) in &extra_users {
        participant_verifiers.insert(uid.clone(), public(seed.wrapping_add(30)));
    }
    let manifest = SignedSessionManifest::sign(
        SessionAuthorizationManifest {
            keygen_session_id: SessionId::new_v7(),
            coordinator_user_id: maker.clone(),
            creator_pubkey: public(11),
            signing_pubkey: public(12),
            session_public_key: public(10),
            participant_verifiers,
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
    let mut players = vec![Player {
        pubkey: Scalar::from_slice(&[14; 32]).unwrap().base_point_mul(),
        ticket_hash: payout::sha256(&[5; 32]),
        payout_hash: payout::sha256(&[6; 32]),
    }];
    for (_, seed) in &extra_users {
        players.push(Player {
            pubkey: Scalar::from_slice(&[*seed; 32]).unwrap().base_point_mul(),
            ticket_hash: payout::sha256(&[seed.wrapping_add(10); 32]),
            payout_hash: payout::sha256(&[seed.wrapping_add(20); 32]),
        });
    }
    let params = ContractParameters {
        market_maker: MarketMaker {
            pubkey: Scalar::from_slice(&[18; 32]).unwrap().base_point_mul(),
        },
        players,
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
        funding_value: Amount::from_sat(100_000),
        relative_locktime_block_delta: 72,
        anchor: None,
        outcome_bound_splits: false,
    };
    let competition_id = Uuid::now_v7();
    let make_policy = |uid: &UserId,
                       idx: usize,
                       secret: u8,
                       preimage_byte: u8,
                       escrow: Option<ArkEscrowPolicy>| {
        let terms = ContractAuthorization {
            competition_id,
            entry_id: Uuid::now_v7(),
            network: Network::Regtest,
            player_index: idx,
            player_count,
            ticket_hash: params.players[idx].ticket_hash,
            payout_hash: params.players[idx].payout_hash,
            market_maker: params.market_maker.clone(),
            event: params.event.clone(),
            outcome_payouts: params.outcome_payouts.clone(),
            funding_value: params.funding_value,
            relative_locktime_block_delta: 72,
            max_fee_rate: params.fee_rate,
        };
        let context = EscrowContext {
            keygen_session_id: manifest.manifest.keygen_session_id.clone(),
            user_id: uid.clone(),
            escrow_id: terms.entry_id,
            manifest_digest: manifest.digest().unwrap().try_into().unwrap(),
            application: ApplicationContext::commit("placeholder".into(), 1, &[]).unwrap(),
        };
        registration(
            context,
            &[secret; 32],
            PayoutPolicy {
                queued_entry: None,
                automatic_lightning_address: automatic.then(|| "alice+prize@wallet.example".into()),
                allow_invoice_fallback: true,
                release_entry_key_after_payment: true,
                contract_terms: serde_json::to_string(&terms).unwrap(),
                ark_escrow: escrow,
            },
            &[preimage_byte; 32],
            Recipient {
                encryption_public_key: PublicKeyBytes::new(&public(18)).unwrap(),
            },
        )
        .unwrap()
        .policy
        .clone()
    };
    let policy = make_policy(&user, 0, 14, 6, ark_escrow);
    let mut policies = BTreeMap::from([(user.clone(), policy.clone())]);
    let mut keys = BTreeMap::from([
        (user, PublicKeyBytes::new(&public(14)).unwrap()),
        (maker, PublicKeyBytes::new(&public(18)).unwrap()),
    ]);
    for (offset, (uid, seed)) in extra_users.into_iter().enumerate() {
        let extra_policy = make_policy(&uid, offset + 1, seed, seed.wrapping_add(20), None);
        policies.insert(uid.clone(), extra_policy);
        keys.insert(uid, PublicKeyBytes::new(&public(seed)).unwrap());
    }
    Fixture {
        manifest,
        policies,
        policy,
        keys,
        contract: ContractCommitment {
            contract_parameters: params,
            funding_outpoint: OutPoint::null(),
        },
    }
}
impl Fixture {
    fn bind(&self, verifier: &CoordinatorVerifier) -> Payload {
        verifier
            .bind(
                BindView {
                    manifest: &self.manifest,
                    policy: &self.policy,
                    participant_policies: &self.policies,
                    participant_public_keys: &self.keys,
                },
                &Payload::encode(&ContractBinding {
                    statement: None,
                    contract: self.contract.clone(),
                })
                .unwrap(),
            )
            .unwrap()
    }
    fn settlement_parameters(&self, attempt: &ActionAttempt) -> Payload {
        self.settlement_parameters_with_invoice(attempt, invoice())
    }
    fn settlement_parameters_with_invoice(
        &self,
        attempt: &ActionAttempt,
        invoice: String,
    ) -> Payload {
        let (_, consent) = policy(&self.policy).unwrap();
        let authorization = SignedInvoiceAuthorization::sign(
            &[14; 32],
            InvoiceAuthorizationContext {
                keygen_session_id: self.manifest.manifest.keygen_session_id.clone(),
                user_id: self.policy.policy.context.user_id.clone(),
                claim_id: attempt.attempt_id,
                competition_id: consent.competition_id(),
                entry_id: consent.entry_id(),
                contract_digest: payout::contract_digest(&self.contract).unwrap(),
                invoice_digest: payout::invoice_digest(&invoice),
                amount_msat: 100_000_000,
                expires_at: now().unwrap() + 600,
            },
        )
        .unwrap();
        Payload::encode(&ActionParameters::PrepareSettlement {
            ark_funding: None,
            claim_id: attempt.attempt_id,
            contract_signatures: serde_json::to_string(&sign_contract(&self.contract)).unwrap(),
            attestation: Some(hex::encode([4; 32])),
            method: PayoutMethod::Invoice {
                invoice,
                authorization,
            },
        })
        .unwrap()
    }
    fn prepare_view<'a>(
        &'a self,
        bound: &'a Payload,
        attempt: &'a ActionAttempt,
        permission: &'a str,
        prior: &'a BTreeMap<String, PreparedAction>,
    ) -> PreparationView<'a> {
        PreparationView {
            manifest: &self.manifest,
            policy: &self.policy,
            rule: rule(permission),
            permission_id: permission,
            attempt,
            bound_state: bound,
            participant_public_keys: &self.keys,
            prior_preparations: prior,
        }
    }
    fn execute_view<'a>(
        &'a self,
        bound: &'a Payload,
        attempt: &'a ActionAttempt,
        permission: &'a str,
    ) -> ExecutionView<'a> {
        ExecutionView {
            manifest: &self.manifest,
            policy: &self.policy,
            rule: rule(permission),
            permission_id: permission,
            attempt,
            bound_state: bound,
        }
    }
    fn scope(&self) -> SigningScope {
        self.scope_for(&self.contract)
    }
    fn scope_for(&self, contract: &ContractCommitment) -> SigningScope {
        let batch = payout::signing_requirements(contract)
            .unwrap()
            .into_iter()
            .map(|(message, requirement)| {
                let signers = requirement
                    .signers
                    .iter()
                    .map(|key| {
                        let (user, public_key) = self
                            .keys
                            .iter()
                            .find(|(_, value)| value.as_bytes() == key)
                            .unwrap();
                        ScopeSigner {
                            user_id: user.clone(),
                            public_key: public_key.clone(),
                        }
                    })
                    .collect::<Vec<_>>();
                escrow::SigningItem {
                    item_id: Uuid::now_v7(),
                    message_digest: escrow::sha256(&message),
                    subset_id: (signers.len() == 1).then_some(Uuid::from_u128(1)),
                    signers,
                    tweak: KeyTweak::None,
                    adaptor: requirement
                        .adaptor_point
                        .map(|point| AdaptorContext::Single {
                            adaptor_id: Uuid::now_v7(),
                            point: PublicKeyBytes::new(&point).unwrap(),
                        })
                        .unwrap_or(AdaptorContext::None),
                }
            })
            .collect();
        SigningScope {
            session_tweak: KeyTweak::None,
            batch,
        }
    }
}
fn rule(permission: &str) -> &'static str {
    match permission {
        SIGN_CONTRACT => CONTRACT_RULE,
        SIGN_ARK_ESCROW => ARK_ESCROW_RULE,
        SIGN_ARK_REFUND => ARK_REFUND_RULE,
        _ => SETTLEMENT_RULE,
    }
}
fn sign_contract(contract: &ContractCommitment) -> ContractSignatures {
    use dlctix::musig2::{self, AggNonce, KeyAggContext, PartialSignature, SecNonce};
    let dlc = TicketedDLC::new(
        contract.contract_parameters.clone(),
        contract.funding_outpoint,
    )
    .unwrap();
    let data = dlc.signing_data().unwrap();
    let secrets: BTreeMap<Point, Scalar> = [14, 18, 24]
        .into_iter()
        .map(|n| {
            let sk = Scalar::from_slice(&[n; 32]).unwrap();
            (sk.base_point_mul(), sk)
        })
        .collect();
    let mut signatures = ContractSignatures {
        expiry_tx_signature: None,
        outcome_tx_signatures: BTreeMap::new(),
        split_tx_signatures: BTreeMap::new(),
    };
    let sign = |signers: Vec<Point>, hash: &[u8; 32], adaptor: Option<dlctix::secp::MaybePoint>| {
        let ctx = KeyAggContext::new(signers.clone()).unwrap();
        let nonces: Vec<_> = signers
            .iter()
            .map(|pk| {
                SecNonce::generate(
                    &mut rand::rng(),
                    secrets[pk],
                    ctx.aggregated_pubkey::<Point>(),
                    hash,
                    [],
                )
            })
            .collect();
        let aggregate = AggNonce::sum(nonces.iter().map(|n| n.public_nonce()));
        let partials: Vec<PartialSignature> = signers
            .iter()
            .zip(nonces)
            .map(|(pk, nonce)| match adaptor {
                Some(point) => {
                    musig2::adaptor::sign_partial(&ctx, secrets[pk], nonce, &aggregate, point, hash)
                        .unwrap()
                }
                None => musig2::sign_partial(&ctx, secrets[pk], nonce, &aggregate, hash).unwrap(),
            })
            .collect();
        (ctx, aggregate, partials)
    };
    for (outcome, hash) in &data.outcome_sighashes {
        let adaptor = data.adaptor_point(outcome).unwrap();
        let (ctx, nonce, partials) = sign(data.funding_signers.clone(), hash, adaptor);
        match outcome {
            Outcome::Attestation(index) => {
                signatures.outcome_tx_signatures.insert(
                    *index,
                    musig2::adaptor::aggregate_partial_signatures(
                        &ctx,
                        &nonce,
                        adaptor.unwrap(),
                        partials,
                        hash,
                    )
                    .unwrap(),
                );
            }
            Outcome::Expiry => {
                signatures.expiry_tx_signature = Some(
                    musig2::aggregate_partial_signatures(&ctx, &nonce, partials, hash).unwrap(),
                )
            }
        }
    }
    for (win, hash) in &data.split_sighashes {
        let (ctx, nonce, partials) = sign(data.split_signers[&win.outcome].clone(), hash, None);
        signatures.split_tx_signatures.insert(
            *win,
            musig2::aggregate_partial_signatures(&ctx, &nonce, partials, hash).unwrap(),
        );
    }
    signatures
}
fn invoice() -> String {
    invoice_with_preimage([9; 32])
}
fn invoice_with_preimage(preimage: [u8; 32]) -> String {
    invoice_for(100_000, preimage)
}
/// An invoice for `sats`, settled by `preimage`, issued for a Lightning Address: it commits
/// to the provider's metadata for that address, as LUD-06 requires.
#[cfg(feature = "lnurl")]
fn address_invoice_for(sats: u64, preimage: [u8; 32], metadata: &str) -> String {
    use dlctix::bitcoin::{
        hashes::sha256,
        secp256k1::{Secp256k1, SecretKey},
    };
    InvoiceBuilder::new(Currency::Regtest)
        .amount_milli_satoshis(sats * 1000)
        .description_hash(sha256::Hash::from_byte_array(payout::sha256(
            metadata.as_bytes(),
        )))
        .payment_hash(sha256::Hash::from_byte_array(payout::sha256(&preimage)))
        .payment_secret(PaymentSecret([10; 32]))
        .duration_since_epoch(Duration::from_secs(now().unwrap()))
        .expiry_time(Duration::from_secs(600))
        .min_final_cltv_expiry_delta(18)
        .build_signed(|hash| {
            Secp256k1::new()
                .sign_ecdsa_recoverable(hash, &SecretKey::from_slice(&[11; 32]).unwrap())
        })
        .unwrap()
        .to_string()
}
/// An invoice for `sats`, settled by `preimage`.
fn invoice_for(sats: u64, preimage: [u8; 32]) -> String {
    use dlctix::bitcoin::{
        hashes::sha256,
        secp256k1::{Secp256k1, SecretKey},
    };
    InvoiceBuilder::new(Currency::Regtest)
        .amount_milli_satoshis(sats * 1000)
        .description("Direct fallback invoice".into())
        .payment_hash(sha256::Hash::from_byte_array(payout::sha256(&preimage)))
        .payment_secret(PaymentSecret([10; 32]))
        .duration_since_epoch(Duration::from_secs(now().unwrap()))
        .expiry_time(Duration::from_secs(600))
        .min_final_cltv_expiry_delta(18)
        .build_signed(|hash| {
            Secp256k1::new()
                .sign_ecdsa_recoverable(hash, &SecretKey::from_slice(&[11; 32]).unwrap())
        })
        .unwrap()
        .to_string()
}

#[test]
fn registration_rejects_disabled_automatic_policy_but_retains_recovery() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let fallback = fixture(false);
    assert!(verifier
        .validate_registration(RegistrationView {
            manifest: &fallback.manifest,
            policy: &fallback.policy,
            restoring: false
        })
        .is_ok());
    let automatic = fixture(true);
    assert!(verifier
        .validate_registration(RegistrationView {
            manifest: &automatic.manifest,
            policy: &automatic.policy,
            restoring: false
        })
        .is_err());
    assert!(verifier
        .validate_registration(RegistrationView {
            manifest: &automatic.manifest,
            policy: &automatic.policy,
            restoring: true
        })
        .is_ok());
    for mutation in 0..6 {
        let mut policy = fallback.policy.clone();
        match mutation {
            0 => {
                policy.policy.grants.remove(RELEASE_ENTRY_KEY);
            }
            1 => policy.policy.context.escrow_id = Uuid::now_v7(),
            4 | 5 => {
                let id = if mutation == 4 {
                    RELEASE_PREIMAGE
                } else {
                    RELEASE_ENTRY_KEY
                };
                policy.policy.grants.get_mut(id).unwrap().preparation =
                    escrow::PreparationPolicy::Single;
            }
            2 | 3 => {
                let id = if mutation == 2 {
                    RELEASE_PREIMAGE
                } else {
                    RELEASE_ENTRY_KEY
                };
                match &mut policy.policy.grants.get_mut(id).unwrap().operation {
                    Permission::ReleaseSecret { recipient, .. }
                    | Permission::ReleaseSigningKey { recipient, .. } => {
                        recipient.encryption_public_key = PublicKeyBytes::new(&public(19)).unwrap();
                    }
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
        policy = SignedEscrowPolicy::sign(policy.policy, &[14; 32]).unwrap();
        assert!(
            verifier
                .validate_registration(RegistrationView {
                    manifest: &fallback.manifest,
                    policy: &policy,
                    restoring: false
                })
                .is_err(),
            "mutation {mutation}"
        );
    }
}

#[test]
fn binding_rejects_missing_policies_changed_economics_and_wrong_roster() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let f = fixture(false);
    let data = Payload::encode(&ContractBinding {
        statement: None,
        contract: f.contract.clone(),
    })
    .unwrap();
    let empty = BTreeMap::new();
    assert!(verifier
        .bind(
            BindView {
                manifest: &f.manifest,
                policy: &f.policy,
                participant_policies: &empty,
                participant_public_keys: &f.keys
            },
            &data
        )
        .is_err());
    let mut changed = f.contract.clone();
    changed.contract_parameters.funding_value = Amount::from_sat(99_000);
    assert!(verifier
        .bind(
            BindView {
                manifest: &f.manifest,
                policy: &f.policy,
                participant_policies: &f.policies,
                participant_public_keys: &f.keys
            },
            &Payload::encode(&ContractBinding {
                contract: changed,
                statement: None
            })
            .unwrap()
        )
        .is_err());
    let mut keys = f.keys.clone();
    keys.insert(
        f.policy.policy.context.user_id.clone(),
        PublicKeyBytes::new(&public(20)).unwrap(),
    );
    assert!(verifier
        .bind(
            BindView {
                manifest: &f.manifest,
                policy: &f.policy,
                participant_policies: &f.policies,
                participant_public_keys: &keys
            },
            &data
        )
        .is_err());
}

#[tokio::test]
async fn signing_derives_messages_keys_subsets_tweaks_and_adaptors_from_bound_contract() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let f = fixture(false);
    let bound = f.bind(&verifier);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: Some(SessionId::new_v7()),
    };
    let prior = BTreeMap::new();
    let scope = f.scope();
    let params = Payload::encode(&ActionParameters::SignContract {
        scope: scope.clone(),
        ark_funding: None,
    })
    .unwrap();
    let prepared = verifier
        .prepare(
            f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
            &params,
        )
        .await
        .unwrap();
    verifier
        .verify_execution(
            f.execute_view(&bound, &attempt, SIGN_CONTRACT),
            &prepared,
            &Payload::default(),
        )
        .await
        .unwrap();
    for field in 0..6 {
        let mut bad = scope.clone();
        match field {
            0 => bad.batch[0].message_digest[0] ^= 1,
            1 => bad.batch[0].signers[0].public_key = PublicKeyBytes::new(&public(21)).unwrap(),
            2 => bad.batch[0].subset_id = Some(Uuid::now_v7()),
            3 => bad.batch[0].tweak = KeyTweak::TaprootKeyPath,
            4 => {
                let item = bad
                    .batch
                    .iter_mut()
                    .find(|item| matches!(item.adaptor, AdaptorContext::Single { .. }))
                    .unwrap();
                item.adaptor = AdaptorContext::None;
            }
            _ => {
                bad.batch.pop();
            }
        }
        let params = Payload::encode(&ActionParameters::SignContract {
            scope: bad,
            ark_funding: None,
        })
        .unwrap();
        assert!(
            verifier
                .prepare(
                    f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                    &params
                )
                .await
                .is_err(),
            "mutation {field}"
        );
    }
    let wrong_attempt = ActionAttempt {
        attempt_id: attempt.attempt_id,
        signing_session_id: None,
    };
    assert!(verifier
        .prepare(
            f.prepare_view(&bound, &wrong_attempt, SIGN_CONTRACT, &prior),
            &params
        )
        .await
        .is_err());
}

#[tokio::test]
async fn payment_releases_only_independent_grants_and_restores_the_same_invoice() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let f = fixture(false);
    let bound = f.bind(&verifier);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let empty = BTreeMap::new();
    let params = f.settlement_parameters(&attempt);
    assert!(verifier
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_ENTRY_KEY, &empty),
            &params
        )
        .await
        .is_err());
    let first = verifier
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &empty),
            &params,
        )
        .await
        .unwrap();
    let prior = BTreeMap::from([(RELEASE_PREIMAGE.into(), first.clone())]);
    // A fresh verifier has no network client or preparation cache. The engine's
    // authenticated sibling state is sufficient for the distinct key permission.
    let restored = CoordinatorVerifier::default().with_test_ledger();
    let second = restored
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_ENTRY_KEY, &prior),
            &params,
        )
        .await
        .unwrap();
    assert_eq!(first.output, second.output);
    assert!(matches!(first.action, Action::ReleaseSecret { .. }));
    assert!(matches!(second.action, Action::ReleaseSigningKey { .. }));
    let wrong = Payload::encode(&PaymentEvidence {
        payment_preimage: [8; 32],
    })
    .unwrap();
    assert!(restored
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_PREIMAGE),
            &first,
            &wrong
        )
        .await
        .is_err());
    let proof = Payload::encode(&PaymentEvidence {
        payment_preimage: [9; 32],
    })
    .unwrap();
    restored
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_PREIMAGE),
            &first,
            &proof,
        )
        .await
        .unwrap();
    restored
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_ENTRY_KEY),
            &second,
            &proof,
        )
        .await
        .unwrap();
    assert!(restored
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_ENTRY_KEY),
            &first,
            &proof
        )
        .await
        .is_err());
    let mut changed = first.clone();
    changed.output = Payload::default();
    assert!(restored
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_PREIMAGE),
            &changed,
            &proof
        )
        .await
        .is_err());
    let attempt2 = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let params2 = f.settlement_parameters(&attempt2);
    assert!(restored
        .prepare(
            f.prepare_view(&bound, &attempt2, RELEASE_PREIMAGE, &empty),
            &params2
        )
        .await
        .is_err());
}

#[tokio::test]
async fn preparation_rejects_forged_invoice_authorization_incomplete_signatures_and_outcome() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let f = fixture(false);
    let bound = f.bind(&verifier);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let prior = BTreeMap::new();
    for field in 0..4 {
        let mut params: ActionParameters = f.settlement_parameters(&attempt).decode().unwrap();
        let ActionParameters::PrepareSettlement {
            contract_signatures,
            attestation,
            method,
            ..
        } = &mut params
        else {
            unreachable!()
        };
        match field {
            0 => *contract_signatures = "{}".into(),
            1 => *attestation = Some(hex::encode([7; 32])),
            2 => {
                let PayoutMethod::Invoice { authorization, .. } = method else {
                    unreachable!()
                };
                authorization.signature[0] ^= 1;
            }
            _ => {
                let PayoutMethod::Invoice { authorization, .. } = method else {
                    unreachable!()
                };
                authorization.context.amount_msat += 1;
            }
        }
        assert!(verifier
            .prepare(
                f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &prior),
                &Payload::encode(&params).unwrap()
            )
            .await
            .is_err());
    }
}

#[cfg(feature = "lnurl")]
#[tokio::test]
async fn enclave_tls_prepares_automatic_invoice_and_disabled_instance_recovers_paid_claim() {
    let f = fixture(true);
    let (client, server) =
        crate::lnurl_transport::fixtures::automatic_payout_tls_fixture(invoice()).await;
    let verifier = CoordinatorVerifier::with_lnurl(client).with_test_ledger();
    verifier
        .validate_registration(RegistrationView {
            manifest: &f.manifest,
            policy: &f.policy,
            restoring: false,
        })
        .unwrap();
    let bound = f.bind(&verifier);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let mut params: ActionParameters = f.settlement_parameters(&attempt).decode().unwrap();
    let ActionParameters::PrepareSettlement { method, .. } = &mut params else {
        unreachable!()
    };
    *method = PayoutMethod::Automatic;
    let params = Payload::encode(&params).unwrap();
    let first = verifier
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &BTreeMap::new()),
            &params,
        )
        .await
        .unwrap();
    server.await.unwrap();
    let disabled = CoordinatorVerifier::default().with_test_ledger();
    let prior = BTreeMap::from([(RELEASE_PREIMAGE.into(), first.clone())]);
    let second = disabled
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_ENTRY_KEY, &prior),
            &params,
        )
        .await
        .unwrap();
    assert_eq!(first.output, second.output);
    let proof = Payload::encode(&PaymentEvidence {
        payment_preimage: [9; 32],
    })
    .unwrap();
    disabled
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_PREIMAGE),
            &first,
            &proof,
        )
        .await
        .unwrap();
    disabled
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_ENTRY_KEY),
            &second,
            &proof,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn renewed_invoice_keeps_late_paid_candidate_and_freezes_both_releases() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let f = fixture(false);
    let bound = f.bind(&verifier);
    let first_attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let renewed_attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let empty = BTreeMap::new();
    let first_params = f.settlement_parameters(&first_attempt);
    let first_preimage = verifier
        .prepare(
            f.prepare_view(&bound, &first_attempt, RELEASE_PREIMAGE, &empty),
            &first_params,
        )
        .await
        .unwrap();
    let first_prior = BTreeMap::from([(RELEASE_PREIMAGE.into(), first_preimage.clone())]);
    let first_key = verifier
        .prepare(
            f.prepare_view(&bound, &first_attempt, RELEASE_ENTRY_KEY, &first_prior),
            &first_params,
        )
        .await
        .unwrap();
    let renewed_params =
        f.settlement_parameters_with_invoice(&renewed_attempt, invoice_with_preimage([22; 32]));
    // The generic engine authenticates the previous same-permission candidate.
    let renewed_preimage = verifier
        .prepare(
            f.prepare_view(&bound, &renewed_attempt, RELEASE_PREIMAGE, &first_prior),
            &renewed_params,
        )
        .await
        .unwrap();
    assert_eq!(first_preimage.action, renewed_preimage.action);
    assert_ne!(first_preimage.output, renewed_preimage.output);
    let renewed_prior = BTreeMap::from([
        (RELEASE_PREIMAGE.into(), renewed_preimage.clone()),
        (RELEASE_ENTRY_KEY.into(), first_key.clone()),
    ]);
    let renewed_key = verifier
        .prepare(
            f.prepare_view(&bound, &renewed_attempt, RELEASE_ENTRY_KEY, &renewed_prior),
            &renewed_params,
        )
        .await
        .unwrap();
    assert_eq!(first_key.action, renewed_key.action);
    assert_eq!(renewed_preimage.output, renewed_key.output);
    // A key candidate must use its sibling invoice, never a previous candidate's
    // valid receipt, even when both candidates authorize the same release action.
    assert!(verifier
        .prepare(
            f.prepare_view(&bound, &renewed_attempt, RELEASE_ENTRY_KEY, &first_prior),
            &renewed_params
        )
        .await
        .is_err());
    let late_proof = Payload::encode(&PaymentEvidence {
        payment_preimage: [9; 32],
    })
    .unwrap();
    verifier
        .verify_execution(
            f.execute_view(&bound, &first_attempt, RELEASE_PREIMAGE),
            &first_preimage,
            &late_proof,
        )
        .await
        .unwrap();
    verifier
        .verify_execution(
            f.execute_view(&bound, &first_attempt, RELEASE_ENTRY_KEY),
            &first_key,
            &late_proof,
        )
        .await
        .unwrap();
    // A late valid proof for the old invoice remains valid after renewal. Once
    // it wins, neither grant may release under the competing candidate.
    let renewed_proof = Payload::encode(&PaymentEvidence {
        payment_preimage: [22; 32],
    })
    .unwrap();
    for (permission, prepared) in [
        (RELEASE_PREIMAGE, &renewed_preimage),
        (RELEASE_ENTRY_KEY, &renewed_key),
    ] {
        assert!(verifier
            .verify_execution(
                f.execute_view(&bound, &renewed_attempt, permission),
                prepared,
                &renewed_proof
            )
            .await
            .is_err());
    }
    // Authenticated Executed-receipt recovery has no original payment evidence.
    // Rehydrate the same claim fence before the engine recovers the first grant,
    // so the other grant cannot execute under a different paid candidate.
    let restored = CoordinatorVerifier::default().with_test_ledger();
    let mut substituted = first_preimage.clone();
    substituted.output = renewed_preimage.output.clone();
    assert!(restored
        .restore_execution(
            f.execute_view(&bound, &first_attempt, RELEASE_PREIMAGE),
            &substituted,
        )
        .await
        .is_err());
    restored
        .restore_execution(
            f.execute_view(&bound, &first_attempt, RELEASE_PREIMAGE),
            &first_preimage,
        )
        .await
        .unwrap();
    assert!(restored
        .verify_execution(
            f.execute_view(&bound, &renewed_attempt, RELEASE_ENTRY_KEY),
            &renewed_key,
            &renewed_proof,
        )
        .await
        .is_err());
    restored
        .restore_execution(
            f.execute_view(&bound, &first_attempt, RELEASE_ENTRY_KEY),
            &first_key,
        )
        .await
        .unwrap();
}

/// The compact scope expands to the full one, and both forms get the same decisions: the same
/// prepared action for a good scope, and a refusal for each tampered one.
#[tokio::test]
async fn a_compact_scope_expands_to_the_full_scope_with_the_same_decisions() {
    let verifier = CoordinatorVerifier::default().with_test_ledger();
    let f = fixture(false);
    let bound = f.bind(&verifier);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: Some(SessionId::new_v7()),
    };
    let prior = BTreeMap::new();
    let scope = f.scope();
    let full = |scope: &SigningScope| {
        Payload::encode(&ActionParameters::SignContract {
            scope: scope.clone(),
            ark_funding: None,
        })
        .unwrap()
    };
    let compact = |scope: &SigningScope| {
        Payload::encode(&ActionParameters::SignContractCompact {
            items: ContractItem::compact(scope),
            ark_funding: None,
        })
        .unwrap()
    };
    let (restored, _, _) = restore_binding(&f.manifest, &f.policy, &bound).unwrap();
    assert_eq!(
        expand_signing_scope(
            &f.manifest,
            &restored,
            &payout::signing_requirements(&f.contract).unwrap(),
            &ContractItem::compact(&scope)
        )
        .unwrap(),
        scope
    );

    // An older coordinator's full form is still accepted, and prepares the same action.
    let from_full = verifier
        .prepare(
            f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
            &full(&scope),
        )
        .await
        .unwrap();
    let from_compact = verifier
        .prepare(
            f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
            &compact(&scope),
        )
        .await
        .unwrap();
    assert_eq!(from_compact, from_full);
    verifier
        .verify_execution(
            f.execute_view(&bound, &attempt, SIGN_CONTRACT),
            &from_compact,
            &Payload::default(),
        )
        .await
        .unwrap();
    verifier
        .restore_execution(
            f.execute_view(&bound, &attempt, SIGN_CONTRACT),
            &from_compact,
        )
        .await
        .unwrap();

    for mutation in 0..6 {
        let mut bad = scope.clone();
        match mutation {
            // A tampered digest.
            0 => bad.batch[0].message_digest[0] ^= 1,
            // An item for a message outside the contract.
            1 => {
                let mut unknown = bad.batch[0].clone();
                unknown.item_id = Uuid::now_v7();
                unknown.message_digest = [7; 32];
                bad.batch.push(unknown);
            }
            // A subset the manifest does not define.
            2 => bad.batch[0].subset_id = Some(Uuid::now_v7()),
            // A defined subset that is not the message's signers.
            3 => {
                let item = bad
                    .batch
                    .iter_mut()
                    .find(|item| item.subset_id.is_none())
                    .unwrap();
                item.subset_id = Some(Uuid::from_u128(1));
            }
            // An adaptor message without its adaptor.
            4 => {
                let item = bad
                    .batch
                    .iter_mut()
                    .find(|item| matches!(item.adaptor, AdaptorContext::Single { .. }))
                    .unwrap();
                item.adaptor = AdaptorContext::None;
            }
            // A required message left out.
            _ => {
                bad.batch.pop();
            }
        }
        for (form, params) in [("full", full(&bad)), ("compact", compact(&bad))] {
            assert!(
                verifier
                    .prepare(
                        f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                        &params
                    )
                    .await
                    .is_err(),
                "{form} form, mutation {mutation}"
            );
        }
    }
    // The compact form cannot name an adaptor where the contract has none.
    let mut items = ContractItem::compact(&scope);
    let item = items
        .iter_mut()
        .find(|item| item.adaptor_id.is_none())
        .unwrap();
    item.adaptor_id = Some(Uuid::now_v7());
    let params = Payload::encode(&ActionParameters::SignContractCompact {
        items,
        ark_funding: None,
    })
    .unwrap();
    assert!(verifier
        .prepare(
            f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
            &params
        )
        .await
        .is_err());
}

/// Verifying a completed contract through the cache answers as verifying it directly does,
/// and a changed signature is verified again rather than found.
#[test]
fn a_verified_contract_is_remembered_only_for_its_exact_signatures() {
    let f = fixture(false);
    let signed = sign_contract(&f.contract);
    let mut changed = signed.clone();
    changed.expiry_tx_signature = changed.split_tx_signatures.values().next().cloned();
    let mut elsewhere = f.contract.clone();
    elsewhere.funding_outpoint.vout = 1;
    let contracts = payout::VerifiedContracts::default();
    for _ in 0..2 {
        for (contract, signatures) in [
            (&f.contract, &signed),
            (&f.contract, &changed),
            (&elsewhere, &signed),
        ] {
            assert_eq!(
                contracts.verify(contract, signatures).is_ok(),
                payout::verify_completed_contract(contract, signatures).is_ok()
            );
        }
    }
    assert!(contracts.verify(&f.contract, &signed).is_ok());
    assert!(contracts.verify(&f.contract, &changed).is_err());
    assert!(contracts.verify(&elsewhere, &signed).is_err());
}

#[path = "queued_tests.rs"]
mod queued_pools;

mod ark_escrow {
    use super::*;
    use coordinator_ark_escrow::{
        EntryEscrow, EscrowPath, EscrowTerms, RefundSwap, RelativeTimelock, SwapTerms,
    };
    use coordinator_escrow::ark::{psbt_hex, ArkEscrowSpend, ArkFunding, RefundPurpose};
    use dlctix::bitcoin::{
        absolute::LockTime, taproot::LeafVersion, transaction::Version, Psbt, ScriptBuf,
        Transaction, TxIn, TxOut, Txid, XOnlyPublicKey,
    };

    const ESCROW_SATS: u64 = 20_000;
    /// The escrow's refund locktime, which a refund's transaction must wait for.
    const REFUND_AT: u32 = 1_790_000_000;
    /// Stands in for the Arkade server's checkpoint exit script.
    const EXIT_SCRIPT: &str =
        "20aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaac";
    /// A refunded escrow's value. The shared LNURL fixture answers one exact amount, so this
    /// leaves the player the 100,000 sats it expects to be asked for.
    pub(super) const REFUNDED_SATS: u64 = 100_000 + MAX_REFUND_FEE_SATS;
    pub(super) const MAX_FEE_SATS: u64 = 500;
    pub(super) const MAX_REFUND_FEE_SATS: u64 = 100;

    fn xonly(secret: u8) -> XOnlyPublicKey {
        XOnlyPublicKey::from_slice(&public(secret)[1..]).unwrap()
    }
    /// The entry key 14's escrow, with the market maker 18 as its coordinator.
    pub(super) fn escrow_with(player: u8, coordinator: u8) -> EntryEscrow {
        EntryEscrow::new(EscrowTerms {
            player: xonly(player),
            coordinator: xonly(coordinator),
            server: xonly(21),
            refund_locktime: LockTime::from_consensus(REFUND_AT),
            exit_delay: RelativeTimelock::Seconds(2048),
            unilateral_refund_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
        })
        .unwrap()
    }
    pub(super) fn policy_for(escrow: &EntryEscrow) -> ArkEscrowPolicy {
        ArkEscrowPolicy {
            escrow_tap_tree: hex::encode(escrow.vtxo_script().encode_tap_tree()),
            max_fee_sats: MAX_FEE_SATS,
            max_refund_fee_sats: MAX_REFUND_FEE_SATS,
            checkpoint_exit_script: EXIT_SCRIPT.into(),
        }
    }
    fn ark_fixture() -> (Fixture, EntryEscrow) {
        let escrow = escrow_with(14, 18);
        (fixture_with(false, Some(policy_for(&escrow))), escrow)
    }
    pub(super) fn p2tr(secret: u8) -> ScriptBuf {
        ScriptBuf::new_p2tr_tweaked(
            dlctix::bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(xonly(secret)),
        )
    }
    fn spend_leaf(input: &mut dlctix::bitcoin::psbt::Input, escrow: &EntryEscrow) {
        input.tap_scripts.insert(
            escrow.control_block(EscrowPath::Funding),
            (
                escrow.script(EscrowPath::Funding).clone(),
                LeafVersion::TapScript,
            ),
        );
    }
    fn outpoint(byte: u8) -> OutPoint {
        OutPoint::new(Txid::from_byte_array([byte; 32]), 0)
    }
    /// A BIP322-style proof: the message input, this escrow, and another player's escrow.
    pub(super) fn intent_proof(escrow: &EntryEscrow, outputs: Vec<TxOut>) -> Psbt {
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: [1, 2, 3]
                .into_iter()
                .map(|byte| TxIn {
                    previous_output: outpoint(byte),
                    ..Default::default()
                })
                .collect(),
            output: outputs,
        })
        .unwrap();
        psbt.inputs[0].witness_utxo = Some(TxOut {
            value: Amount::ZERO,
            script_pubkey: escrow.script_pubkey(),
        });
        psbt.inputs[1].witness_utxo = Some(TxOut {
            value: Amount::from_sat(ESCROW_SATS),
            script_pubkey: escrow.script_pubkey(),
        });
        psbt.inputs[2].witness_utxo = Some(TxOut {
            value: Amount::from_sat(ESCROW_SATS),
            script_pubkey: p2tr(30),
        });
        spend_leaf(&mut psbt.inputs[0], escrow);
        spend_leaf(&mut psbt.inputs[1], escrow);
        psbt
    }
    pub(super) fn funding_output(f: &Fixture) -> TxOut {
        f.contract.contract_parameters.funding_output().unwrap()
    }
    pub(super) fn attempt() -> ActionAttempt {
        ActionAttempt {
            attempt_id: Uuid::now_v7(),
            signing_session_id: None,
        }
    }
    pub(super) async fn prepare(
        verifier: &CoordinatorVerifier,
        f: &Fixture,
        bound: &Payload,
        spend: ArkEscrowSpend,
    ) -> Result<(PreparedAction, ActionAttempt), VerificationError> {
        let attempt = attempt();
        let prior = BTreeMap::new();
        let params = Payload::encode(&ActionParameters::SignArkEscrow { spend }).unwrap();
        let prepared = verifier
            .prepare(
                f.prepare_view(bound, &attempt, SIGN_ARK_ESCROW, &prior),
                &params,
            )
            .await?;
        Ok((prepared, attempt))
    }
    pub(super) fn digests(action: &Action) -> Vec<[u8; 32]> {
        let Action::SignBip340 { scope } = action else {
            panic!("expected a BIP340 action")
        };
        scope.items.iter().map(|item| item.digest).collect()
    }

    /// The batch: a commitment paying the pool and a connector, the connector transaction, and a forfeit.
    struct Batch {
        commitment: Transaction,
        connector: Transaction,
        forfeit: Psbt,
    }
    fn new_batch(f: &Fixture, escrow: &EntryEscrow) -> Batch {
        let commitment = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: outpoint(9),
                ..Default::default()
            }],
            output: vec![
                funding_output(f),
                TxOut {
                    value: Amount::from_sat(330),
                    script_pubkey: p2tr(31),
                },
            ],
        };
        let connector = Transaction {
            version: Version::non_standard(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(commitment.compute_txid(), 1),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(330),
                script_pubkey: p2tr(32),
            }],
        };
        let mut forfeit = Psbt::from_unsigned_tx(Transaction {
            version: Version::non_standard(3),
            lock_time: LockTime::ZERO,
            input: vec![
                TxIn {
                    previous_output: OutPoint::new(connector.compute_txid(), 0),
                    ..Default::default()
                },
                TxIn {
                    previous_output: outpoint(2),
                    ..Default::default()
                },
            ],
            output: vec![TxOut {
                value: Amount::from_sat(ESCROW_SATS + 330),
                script_pubkey: p2tr(33),
            }],
        })
        .unwrap();
        forfeit.inputs[0].witness_utxo = Some(connector.output[0].clone());
        forfeit.inputs[1].witness_utxo = Some(TxOut {
            value: Amount::from_sat(ESCROW_SATS),
            script_pubkey: escrow.script_pubkey(),
        });
        spend_leaf(&mut forfeit.inputs[1], escrow);
        Batch {
            commitment,
            connector,
            forfeit,
        }
    }
    fn funded(f: &Fixture, commitment: &Transaction) -> ContractCommitment {
        ContractCommitment {
            contract_parameters: f.contract.contract_parameters.clone(),
            funding_outpoint: OutPoint::new(commitment.compute_txid(), 0),
        }
    }
    fn forfeit_spend(batch: &Batch, signatures: &ContractSignatures) -> ArkEscrowSpend {
        ArkEscrowSpend::Forfeit {
            forfeit_psbt: psbt_hex(&batch.forfeit),
            funding: ArkFunding::new(&batch.commitment, 0),
            connector_txs: vec![dlctix::bitcoin::consensus::encode::serialize_hex(
                &batch.connector,
            )],
            contract_signatures: serde_json::to_string(signatures).unwrap(),
        }
    }

    #[test]
    fn the_escrow_must_belong_to_the_entry_key_and_the_market_maker() {
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        for escrow in [escrow_with(15, 18), escrow_with(14, 19)] {
            let f = fixture_with(false, Some(policy_for(&escrow)));
            assert!(verifier
                .validate_registration(RegistrationView {
                    manifest: &f.manifest,
                    policy: &f.policy,
                    restoring: false,
                })
                .is_err());
        }
        let (f, _) = ark_fixture();
        verifier
            .validate_registration(RegistrationView {
                manifest: &f.manifest,
                policy: &f.policy,
                restoring: false,
            })
            .unwrap();
        assert!(f.policy.policy.grants.contains_key(SIGN_ARK_ESCROW));
        assert!(!fixture(false)
            .policy
            .policy
            .grants
            .contains_key(SIGN_ARK_ESCROW));
    }

    #[tokio::test]
    async fn an_intent_proof_signs_only_this_escrow_into_the_pool() {
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let escrow = escrow_with(14, 18);
        let f = fixture_with_players(false, Some(policy_for(&escrow)), 2);
        let bound = f.bind(&verifier);

        let fee = TxOut {
            value: Amount::from_sat(2 * MAX_FEE_SATS),
            script_pubkey: p2tr(40),
        };
        let proof = intent_proof(&escrow, vec![funding_output(&f), fee.clone()]);
        let spend = ArkEscrowSpend::IntentProof {
            proof_psbt: psbt_hex(&proof),
        };
        let (prepared, attempt) = prepare(&verifier, &f, &bound, spend).await.unwrap();
        // The message input and this escrow's input; never the other player's.
        let inputs: Vec<usize> = prepared.output.decode().unwrap();
        assert_eq!(inputs, vec![0, 1]);
        assert_eq!(digests(&prepared.action).len(), 2);
        verifier
            .verify_execution(
                f.execute_view(&bound, &attempt, SIGN_ARK_ESCROW),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();

        // Adding a 3rd dummy escrow input beyond contract players.len() (2) must be rejected.
        let (f_one, _) = ark_fixture();
        let bound_one = f_one.bind(&verifier);
        assert!(prepare(
            &verifier,
            &f_one,
            &bound_one,
            ArkEscrowSpend::IntentProof {
                proof_psbt: psbt_hex(&proof),
            },
        )
        .await
        .is_err());

        let over_fee = TxOut {
            value: Amount::from_sat(2 * MAX_FEE_SATS + 1),
            ..fee
        };
        let elsewhere = TxOut {
            script_pubkey: p2tr(41),
            ..funding_output(&f)
        };
        for outputs in [
            vec![funding_output(&f), over_fee],
            vec![elsewhere],
            vec![funding_output(&f), funding_output(&f)],
        ] {
            let spend = ArkEscrowSpend::IntentProof {
                proof_psbt: psbt_hex(&intent_proof(&escrow, outputs)),
            };
            assert!(prepare(&verifier, &f, &bound, spend).await.is_err());
        }

        // The escrow must be spent through its funding leaf.
        let mut refund_leaf = intent_proof(&escrow, vec![funding_output(&f)]);
        refund_leaf.inputs[1].tap_scripts.clear();
        refund_leaf.inputs[1].tap_scripts.insert(
            escrow.control_block(EscrowPath::Refund),
            (
                escrow.script(EscrowPath::Refund).clone(),
                LeafVersion::TapScript,
            ),
        );
        let spend = ArkEscrowSpend::IntentProof {
            proof_psbt: psbt_hex(&refund_leaf),
        };
        assert!(prepare(&verifier, &f, &bound, spend).await.is_err());
    }

    #[tokio::test]
    async fn a_forfeit_needs_the_signed_contract_and_a_connector_from_the_commitment() {
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let (f, escrow) = ark_fixture();
        let bound = f.bind(&verifier);
        let batch = new_batch(&f, &escrow);
        let signed = sign_contract(&funded(&f, &batch.commitment));

        let (prepared, attempt) = prepare(&verifier, &f, &bound, forfeit_spend(&batch, &signed))
            .await
            .unwrap();
        let inputs: Vec<usize> = prepared.output.decode().unwrap();
        assert_eq!(inputs, vec![1]);
        verifier
            .verify_execution(
                f.execute_view(&bound, &attempt, SIGN_ARK_ESCROW),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();

        // Signatures for another funding outpoint leave the players without a way out.
        let elsewhere = sign_contract(&f.contract);
        assert!(
            prepare(&verifier, &f, &bound, forfeit_spend(&batch, &elsewhere))
                .await
                .is_err()
        );
        // So does a set without the expiry transaction.
        let mut no_expiry = signed.clone();
        no_expiry.expiry_tx_signature = None;
        assert!(
            prepare(&verifier, &f, &bound, forfeit_spend(&batch, &no_expiry))
                .await
                .is_err()
        );

        // A connector that does not descend from the commitment makes the forfeit unconditional.
        let mut detached = new_batch(&f, &escrow);
        detached.connector.input[0].previous_output = outpoint(8);
        detached.forfeit.unsigned_tx.input[0].previous_output =
            OutPoint::new(detached.connector.compute_txid(), 0);
        assert!(
            prepare(&verifier, &f, &bound, forfeit_spend(&detached, &signed))
                .await
                .is_err()
        );

        // A commitment that does not pay the pool is refused.
        let mut unfunded = new_batch(&f, &escrow);
        unfunded.commitment.output[0].script_pubkey = p2tr(42);
        assert!(
            prepare(&verifier, &f, &bound, forfeit_spend(&unfunded, &signed))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn contract_signing_uses_the_batch_outpoint() {
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let (f, escrow) = ark_fixture();
        let bound = f.bind(&verifier);
        let batch = new_batch(&f, &escrow);
        let contract = funded(&f, &batch.commitment);
        let attempt = ActionAttempt {
            attempt_id: Uuid::now_v7(),
            signing_session_id: Some(SessionId::new_v7()),
        };
        let prior = BTreeMap::new();
        let sign = |ark_funding: Option<ArkFunding>, scope: SigningScope| {
            Payload::encode(&ActionParameters::SignContract { scope, ark_funding }).unwrap()
        };

        let params = sign(
            Some(ArkFunding::new(&batch.commitment, 0)),
            f.scope_for(&contract),
        );
        let prepared = verifier
            .prepare(
                f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                &params,
            )
            .await
            .unwrap();
        verifier
            .verify_execution(
                f.execute_view(&bound, &attempt, SIGN_CONTRACT),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();

        // Without the commitment, an Arkade-funded pool has no outpoint to sign against.
        let params = sign(None, f.scope());
        assert!(verifier
            .prepare(
                f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                &params
            )
            .await
            .is_err());
        // A commitment that does not pay the pool is refused.
        let mut unfunded = batch.commitment.clone();
        unfunded.output[0].script_pubkey = p2tr(42);
        let params = sign(Some(ArkFunding::new(&unfunded, 0)), f.scope_for(&contract));
        assert!(verifier
            .prepare(
                f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                &params
            )
            .await
            .is_err());
    }

    fn anchor() -> TxOut {
        TxOut {
            value: Amount::ZERO,
            script_pubkey: coordinator_ark_escrow::anchor_script_pubkey(),
        }
    }

    /// One transaction of an offchain spend, spending the escrow's refund leaf.
    fn offchain_tx(escrow: &EntryEscrow, prevout: (OutPoint, TxOut), outputs: Vec<TxOut>) -> Psbt {
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: Version::non_standard(3),
            lock_time: LockTime::from_consensus(REFUND_AT),
            input: vec![TxIn {
                previous_output: prevout.0,
                sequence: dlctix::bitcoin::Sequence::ENABLE_LOCKTIME_NO_RBF,
                ..Default::default()
            }],
            output: outputs,
        })
        .unwrap();
        psbt.inputs[0].witness_utxo = Some(prevout.1);
        psbt.inputs[0].tap_scripts.insert(
            escrow.control_block(EscrowPath::Refund),
            (
                escrow.script(EscrowPath::Refund).clone(),
                LeafVersion::TapScript,
            ),
        );
        psbt
    }

    /// A refund's two transactions: the escrow into a checkpoint, the checkpoint into the swap.
    fn refund_txs(escrow: &EntryEscrow, swap: &RefundSwap, value_sats: u64) -> (Psbt, Psbt) {
        let value = Amount::from_sat(value_sats);
        let checkpoint_output = TxOut {
            value,
            script_pubkey: coordinator_ark_escrow::checkpoint_script_pubkey(
                escrow.script(EscrowPath::Refund),
                &ScriptBuf::from_bytes(hex::decode(EXIT_SCRIPT).unwrap()),
            )
            .unwrap(),
        };
        let checkpoint = offchain_tx(
            escrow,
            (
                outpoint(11),
                TxOut {
                    value,
                    script_pubkey: escrow.script_pubkey(),
                },
            ),
            vec![checkpoint_output.clone(), anchor()],
        );
        let ark = offchain_tx(
            escrow,
            (
                OutPoint::new(checkpoint.unsigned_tx.compute_txid(), 0),
                checkpoint_output,
            ),
            vec![
                TxOut {
                    value,
                    script_pubkey: swap.script_pubkey(),
                },
                anchor(),
            ],
        );
        (ark, checkpoint)
    }

    /// The swap a refund pays, committing to the invoice `preimage` settles.
    pub(super) fn refund_swap(preimage: [u8; 32]) -> RefundSwap {
        let deadline = LockTime::from_consensus(now().unwrap() as u32 + 3_600);
        let exit_delay = RelativeTimelock::Seconds(2048);
        RefundSwap::new(SwapTerms {
            player: xonly(14),
            swapper: xonly(30),
            server: xonly(21),
            payment_hash: payout::sha256(&preimage),
            deadline,
            exit_delay,
            unilateral_reclaim_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
        })
        .unwrap()
    }

    /// The Ark transaction is signed first, before the server co-signs it; the checkpoint after.
    pub(super) fn refund_of(escrow: &EntryEscrow, swap: &RefundSwap) -> ArkEscrowSpend {
        refund_signing(escrow, swap, RefundPurpose::ArkTransaction)
    }

    fn refund_signing(
        escrow: &EntryEscrow,
        swap: &RefundSwap,
        purpose: RefundPurpose,
    ) -> ArkEscrowSpend {
        let (ark, checkpoint) = refund_txs(escrow, swap, REFUNDED_SATS);
        ArkEscrowSpend::Refund {
            purpose,
            ark_psbt: psbt_hex(&ark),
            checkpoint_psbt: psbt_hex(&checkpoint),
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        }
    }

    fn register_message(expire_at: u64) -> String {
        format!(
            r#"{{"type":"register","onchain_output_indexes":[],"valid_at":{},"expire_at":{expire_at},"cosigners_public_keys":["02{}"]}}"#,
            expire_at.saturating_sub(120),
            "7b".repeat(32),
        )
    }

    /// The same refund made in a batch, as for an escrow whose VTXO expired: an intent proof
    /// spending the message input and the escrow through the refund leaf, paying the swap.
    fn refund_intent_of(escrow: &EntryEscrow, swap: &RefundSwap, message: &str) -> ArkEscrowSpend {
        let value = Amount::from_sat(REFUNDED_SATS);
        let spent = [
            coordinator_escrow::ark::intent_message_outpoint(message, escrow.script_pubkey()),
            outpoint(11),
        ];
        let mut proof = Psbt::from_unsigned_tx(Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(REFUND_AT),
            input: spent
                .into_iter()
                .map(|previous_output| TxIn {
                    previous_output,
                    sequence: dlctix::bitcoin::Sequence::ENABLE_LOCKTIME_NO_RBF,
                    ..Default::default()
                })
                .collect(),
            output: vec![TxOut {
                value,
                script_pubkey: swap.script_pubkey(),
            }],
        })
        .unwrap();
        for (input, value) in proof.inputs.iter_mut().zip([Amount::ZERO, value]) {
            input.witness_utxo = Some(TxOut {
                value,
                script_pubkey: escrow.script_pubkey(),
            });
            input.tap_scripts.insert(
                escrow.control_block(EscrowPath::Refund),
                (
                    escrow.script(EscrowPath::Refund).clone(),
                    LeafVersion::TapScript,
                ),
            );
        }
        ArkEscrowSpend::RefundIntent {
            proof_psbt: psbt_hex(&proof),
            message: message.into(),
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        }
    }

    #[cfg(feature = "lnurl")]
    #[tokio::test]
    async fn refund_invoice_authorization_commits_to_the_provider_invoice_and_policy() {
        use crate::lnurl_transport::fixtures::{automatic_payout_tls_fixture, FIXTURE_METADATA};
        let escrow = escrow_with(14, 18);
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let owed_sats = REFUNDED_SATS - MAX_REFUND_FEE_SATS;
        let invoice = address_invoice_for(owed_sats, [9; 32], FIXTURE_METADATA);
        // Providers may return uppercase BOLT11. The receipt and later database
        // lookup must use the same canonical representation.
        let (client, provider) = automatic_payout_tls_fixture(invoice.to_uppercase()).await;
        let verifier = CoordinatorVerifier::with_lnurl(client).with_test_ledger();
        let unbound = Payload::default();
        let attempt = attempt();
        let prepared = verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &Payload::encode(&ActionParameters::RequestArkRefundInvoice { owed_sats }).unwrap(),
            )
            .await
            .unwrap();
        provider.await.unwrap();
        assert_eq!(prepared.output.decode::<String>().unwrap(), invoice);
        verifier
            .verify_execution(
                f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();
        verifier
            .restore_execution(
                f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                &prepared,
            )
            .await
            .unwrap();
        assert!(verifier
            .verify_execution(
                f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                &prepared,
                &Payload::encode(&"unexpected evidence").unwrap(),
            )
            .await
            .is_err());
        let key = secp256k1::Keypair::from_secret_key(
            &secp256k1::Secp256k1::new(),
            &secp256k1::SecretKey::from_byte_array([14; 32]).unwrap(),
        );
        let digest = coordinator_escrow::refund_invoice::digest(&f.policy, &invoice).unwrap();
        assert_eq!(digests(&prepared.action), vec![digest]);
        let signature = secp256k1::Secp256k1::new()
            .sign_schnorr_no_aux_rand(&digest, &key)
            .to_string();
        coordinator_escrow::refund_invoice::verify(&f.policy, &invoice, &signature).unwrap();
        // The attacker chooses another payment hash while retaining the same public metadata.
        let substituted = address_invoice_for(owed_sats, [8; 32], FIXTURE_METADATA);
        assert!(
            coordinator_escrow::refund_invoice::verify(&f.policy, &substituted, &signature)
                .is_err()
        );
        let other = fixture_with(true, Some(policy_for(&escrow)));
        assert_ne!(
            f.policy.policy.digest().unwrap(),
            other.policy.policy.digest().unwrap()
        );
        assert!(
            coordinator_escrow::refund_invoice::verify(&other.policy, &invoice, &signature)
                .is_err()
        );
    }

    pub(super) fn refund_parameters(
        f: &Fixture,
        spend: ArkEscrowSpend,
        invoice: String,
        fee_sats: u64,
    ) -> Payload {
        let key = secp256k1::Keypair::from_secret_key(
            &secp256k1::Secp256k1::new(),
            &secp256k1::SecretKey::from_byte_array([14; 32]).unwrap(),
        );
        let digest = coordinator_escrow::refund_invoice::digest(&f.policy, &invoice).unwrap();
        let invoice_authorization = secp256k1::Secp256k1::new()
            .sign_schnorr_no_aux_rand(&digest, &key)
            .to_string();
        Payload::encode(&ActionParameters::RefundArkEscrow {
            spend,
            invoice,
            invoice_authorization,
            fee_sats,
        })
        .unwrap()
    }

    #[cfg(feature = "lnurl")]
    #[tokio::test]
    async fn legacy_and_restored_refunds_require_recipient_authorization() {
        use crate::lnurl_transport::fixtures::FIXTURE_METADATA;

        let escrow = escrow_with(14, 18);
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let preimage = [9; 32];
        let invoice = address_invoice_for(
            REFUNDED_SATS - MAX_REFUND_FEE_SATS,
            preimage,
            FIXTURE_METADATA,
        );
        let parameters = refund_parameters(
            &f,
            refund_of(&escrow, &refund_swap(preimage)),
            invoice,
            MAX_REFUND_FEE_SATS,
        );
        let mut legacy: serde_json::Value = parameters.decode().unwrap();
        assert!(legacy
            .as_object_mut()
            .unwrap()
            .remove("invoice_authorization")
            .is_some());
        let legacy = Payload::encode(&legacy).unwrap();
        assert!(legacy.decode::<ActionParameters>().is_err());

        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let attempt = attempt();
        let unbound = Payload::default();
        assert!(verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &legacy,
            )
            .await
            .is_err());
        let prepared = verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &parameters,
            )
            .await
            .unwrap();

        for authorization in [None, Some("00".repeat(64))] {
            let mut restored = prepared.clone();
            let mut state: serde_json::Value = restored.application_state.decode().unwrap();
            let fields = state.as_object_mut().unwrap();
            match authorization {
                Some(signature) => {
                    fields.insert("invoice_authorization".into(), signature.into());
                }
                None => {
                    assert!(fields.remove("invoice_authorization").is_some());
                }
            }
            restored.application_state = Payload::encode(&state).unwrap();
            assert!(verifier
                .verify_execution(
                    f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                    &restored,
                    &Payload::default(),
                )
                .await
                .is_err());
            assert!(verifier
                .restore_execution(
                    f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                    &restored,
                )
                .await
                .is_err());
        }
    }

    #[cfg(feature = "lnurl")]
    #[tokio::test]
    async fn a_refund_pays_the_players_own_address_through_a_swap_committed_to_its_invoice() {
        use crate::lnurl_transport::fixtures::FIXTURE_METADATA;

        let escrow = escrow_with(14, 18);
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let preimage = [9u8; 32];
        let paid_sats = REFUNDED_SATS - MAX_REFUND_FEE_SATS;
        let invoice = address_invoice_for(paid_sats, preimage, FIXTURE_METADATA);

        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let swap = refund_swap(preimage);
        let first = attempt();
        let unbound = Payload::default();
        let prepared = verifier
            .prepare(
                f.prepare_view(&unbound, &first, SIGN_ARK_REFUND, &BTreeMap::new()),
                &refund_parameters(
                    &f,
                    refund_of(&escrow, &swap),
                    invoice.clone(),
                    MAX_REFUND_FEE_SATS,
                ),
            )
            .await
            .unwrap();

        assert_eq!(digests(&prepared.action).len(), 1);

        // The server co-signs between the two, so the checkpoint is signed in its own attempt,
        // over its own digest.

        let second = CoordinatorVerifier::default().with_test_ledger();
        let later = attempt();
        let checkpoint = second
            .prepare(
                f.prepare_view(&unbound, &later, SIGN_ARK_REFUND, &BTreeMap::new()),
                &refund_parameters(
                    &f,
                    refund_signing(&escrow, &swap, RefundPurpose::Checkpoint),
                    invoice.clone(),
                    MAX_REFUND_FEE_SATS,
                ),
            )
            .await
            .unwrap();

        assert_ne!(digests(&checkpoint.action), digests(&prepared.action));

        // Executing and restoring recheck the refund without resolving the address again.
        verifier
            .verify_execution(
                f.execute_view(&unbound, &first, SIGN_ARK_REFUND),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();
        verifier
            .restore_execution(f.execute_view(&unbound, &first, SIGN_ARK_REFUND), &prepared)
            .await
            .unwrap();
    }

    /// Once an escrow's VTXO has expired, the server spends it only in a batch. The refund
    /// permission signs the intent that pays the same swap there, under the same checks.
    #[cfg(feature = "lnurl")]
    #[tokio::test]
    async fn a_refund_of_an_expired_escrow_is_signed_as_a_batch_intent_paying_its_swap() {
        use crate::lnurl_transport::fixtures::FIXTURE_METADATA;

        let escrow = escrow_with(14, 18);
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let preimage = [9u8; 32];
        let paid_sats = REFUNDED_SATS - MAX_REFUND_FEE_SATS;
        let invoice = address_invoice_for(paid_sats, preimage, FIXTURE_METADATA);
        let swap = refund_swap(preimage);
        let message = register_message(now().unwrap() + 120);
        let unbound = Payload::default();

        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let first = attempt();
        let prepared = verifier
            .prepare(
                f.prepare_view(&unbound, &first, SIGN_ARK_REFUND, &BTreeMap::new()),
                &refund_parameters(
                    &f,
                    refund_intent_of(&escrow, &swap, &message),
                    invoice.clone(),
                    MAX_REFUND_FEE_SATS,
                ),
            )
            .await
            .unwrap();

        // The message input and the escrow, both signed by the entry key.
        let inputs: Vec<usize> = prepared.output.decode().unwrap();
        assert_eq!(inputs, vec![0, 1]);
        assert_eq!(digests(&prepared.action).len(), 2);
        verifier
            .verify_execution(
                f.execute_view(&unbound, &first, SIGN_ARK_REFUND),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();
        verifier
            .restore_execution(f.execute_view(&unbound, &first, SIGN_ARK_REFUND), &prepared)
            .await
            .unwrap();

        // A swap that commits to a different invoice cannot be claimed by paying this one.

        let other = refund_swap([1u8; 32]);
        assert!(CoordinatorVerifier::default()
            .with_test_ledger()
            .prepare(
                f.prepare_view(&unbound, &attempt(), SIGN_ARK_REFUND, &BTreeMap::new()),
                &refund_parameters(
                    &f,
                    refund_intent_of(&escrow, &other, &message),
                    invoice.clone(),
                    MAX_REFUND_FEE_SATS,
                ),
            )
            .await
            .is_err());

        // An intent that expired, or one valid for longer than a batch needs, is refused
        // before the address is resolved at all.
        for expire_at in [now().unwrap() - 1, now().unwrap() + 24 * 60 * 60] {
            let stale = register_message(expire_at);
            assert!(CoordinatorVerifier::default()
                .with_test_ledger()
                .prepare(
                    f.prepare_view(&unbound, &attempt(), SIGN_ARK_REFUND, &BTreeMap::new()),
                    &refund_parameters(
                        &f,
                        refund_intent_of(&escrow, &swap, &stale),
                        invoice.clone(),
                        MAX_REFUND_FEE_SATS,
                    ),
                )
                .await
                .is_err());
        }
    }

    /// The server does not hold an intent that spends a swept VTXO to the escrow's refund
    /// locktime, so the verifier does, by its own clock.
    #[tokio::test]
    async fn a_refund_intent_is_refused_before_the_escrows_refund_locktime() {
        let later = now().unwrap() as u32 + 3_600;
        let escrow = EntryEscrow::new(EscrowTerms {
            refund_locktime: LockTime::from_consensus(later),
            ..*escrow_with(14, 18).terms()
        })
        .unwrap();
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let message = register_message(now().unwrap() + 120);
        let swap = refund_swap([9u8; 32]);
        // Even a proof that claims the locktime has passed.
        let ArkEscrowSpend::RefundIntent {
            proof_psbt,
            message,
            swap_tap_tree,
        } = refund_intent_of(&escrow, &swap, &message)
        else {
            unreachable!()
        };
        let mut proof = Psbt::deserialize(&hex::decode(proof_psbt).unwrap()).unwrap();
        proof.unsigned_tx.lock_time = LockTime::from_consensus(later);
        let spend = ArkEscrowSpend::RefundIntent {
            proof_psbt: psbt_hex(&proof),
            message,
            swap_tap_tree,
        };
        let refused = CoordinatorVerifier::default()
            .with_test_ledger()
            .prepare(
                f.prepare_view(
                    &Payload::default(),
                    &attempt(),
                    SIGN_ARK_REFUND,
                    &BTreeMap::new(),
                ),
                &refund_parameters(&f, spend, invoice_for(1_000, [9u8; 32]), 0),
            )
            .await;
        let Err(error) = refused else {
            panic!("a refund intent was authorized before its escrow's locktime");
        };
        assert!(
            format!("{error:?}").contains("locktime has not passed"),
            "{error:?}"
        );
    }

    /// The pool's escrow permission signs the pool's batch, and never a refund, offchain or in
    /// a batch: only the refund permission checks the swap against an invoice from the
    /// player's own Lightning Address. Signed here, a refund could pay a swap the caller made
    /// for itself, once the escrow's locktime had passed.
    #[tokio::test]
    async fn the_escrow_permission_does_not_sign_a_refund_even_for_a_bound_pool() {
        let (f, escrow) = ark_fixture();
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let bound = f.bind(&verifier);
        let swap = refund_swap([9u8; 32]);
        let message = register_message(now().unwrap() + 120);
        for spend in [
            refund_signing(&escrow, &swap, RefundPurpose::ArkTransaction),
            refund_signing(&escrow, &swap, RefundPurpose::Checkpoint),
            refund_intent_of(&escrow, &swap, &message),
        ] {
            // Each is a refund the refund's own rules accept.
            coordinator_escrow::ark::refund_from(&escrow, &policy_for(&escrow), &spend).unwrap();
            assert!(prepare(&verifier, &f, &bound, spend).await.is_err());
        }
    }

    #[cfg(feature = "lnurl")]
    #[tokio::test]
    async fn a_refund_is_refused_unless_the_invoice_and_swap_are_the_players() {
        use crate::lnurl_transport::fixtures::FIXTURE_METADATA;

        let escrow = escrow_with(14, 18);
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let preimage = [9u8; 32];
        let paid_sats = REFUNDED_SATS - MAX_REFUND_FEE_SATS;
        let attempt = attempt();
        let unbound = Payload::default();
        let refund = |swap: &RefundSwap, invoice: String, fee: u64| {
            refund_parameters(&f, refund_of(&escrow, swap), invoice, fee)
        };
        let prepare = |verifier: CoordinatorVerifier, params: Payload| {
            let f = &f;
            let attempt = &attempt;
            let unbound = &unbound;
            async move {
                verifier
                    .prepare(
                        f.prepare_view(unbound, attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                        &params,
                    )
                    .await
            }
        };

        // Public metadata copied into an attacker invoice cannot replace a valid authorization.

        let params = refund(
            &refund_swap(preimage),
            address_invoice_for(paid_sats, preimage, FIXTURE_METADATA),
            MAX_REFUND_FEE_SATS,
        );
        let mut copied_metadata: ActionParameters = params.decode().unwrap();
        if let ActionParameters::RefundArkEscrow {
            invoice_authorization,
            ..
        } = &mut copied_metadata
        {
            *invoice_authorization = "00".repeat(64);
        }
        assert!(prepare(
            CoordinatorVerifier::default().with_test_ledger(),
            Payload::encode(&copied_metadata).unwrap()
        )
        .await
        .is_err());

        // A swap that commits to a different invoice cannot be claimed by paying this one.

        let params = refund(
            &refund_swap([1u8; 32]),
            address_invoice_for(paid_sats, preimage, FIXTURE_METADATA),
            MAX_REFUND_FEE_SATS,
        );
        assert!(
            prepare(CoordinatorVerifier::default().with_test_ledger(), params)
                .await
                .is_err()
        );

        // A fee above the player's cap is refused before the address is resolved at all.

        let params = refund(
            &refund_swap(preimage),
            address_invoice_for(paid_sats, preimage, FIXTURE_METADATA),
            MAX_REFUND_FEE_SATS + 1,
        );
        assert!(
            prepare(CoordinatorVerifier::default().with_test_ledger(), params)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn only_the_refund_permission_signs_a_refund() {
        let escrow = escrow_with(14, 18);
        let f = fixture_with(true, Some(policy_for(&escrow)));
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let attempt = attempt();
        let unbound = Payload::default();
        // The escrow spending permission may not sign a refund, and the refund permission may
        // not sign a batch.
        assert!(verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_ESCROW, &BTreeMap::new()),
                &refund_parameters(
                    &f,
                    refund_of(&escrow, &refund_swap([9u8; 32])),
                    invoice_for(1_000, [9u8; 32]),
                    0
                ),
            )
            .await
            .is_err());
        assert!(verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &Payload::encode(&ActionParameters::SignArkEscrow {
                    spend: ArkEscrowSpend::IntentProof {
                        proof_psbt: String::new()
                    }
                })
                .unwrap(),
            )
            .await
            .is_err());
    }

    fn delete_message(expire_at: u64) -> String {
        format!(r#"{{"type":"delete","expire_at":{expire_at}}}"#)
    }
    fn fresh_delete_message() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        delete_message(now + 120)
    }
    fn pays_nothing() -> Vec<TxOut> {
        vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return([]),
        }]
    }
    /// A proof like [`intent_proof`] whose message input commits to `message`.
    fn delete_proof(escrow: &EntryEscrow, message: &str, outputs: Vec<TxOut>) -> ArkEscrowSpend {
        let mut proof = intent_proof(escrow, outputs);
        proof.unsigned_tx.input[0].previous_output =
            coordinator_escrow::ark::intent_message_outpoint(message, escrow.script_pubkey());
        ArkEscrowSpend::DeleteIntent {
            proof_psbt: psbt_hex(&proof),
            message: message.into(),
        }
    }
    fn delete_parameters(spend: ArkEscrowSpend) -> Payload {
        Payload::encode(&ActionParameters::DeleteArkIntent { spend }).unwrap()
    }

    #[tokio::test]
    async fn an_intent_delete_signs_this_escrow_under_the_refund_permission_unbound() {
        let (f, escrow) = ark_fixture();
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let attempt = attempt();
        let unbound = Payload::default();
        let spend = delete_proof(&escrow, &fresh_delete_message(), pays_nothing());
        let prepared = verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &delete_parameters(spend.clone()),
            )
            .await
            .unwrap();
        // The message input and this escrow's input; never the other player's.
        let inputs: Vec<usize> = prepared.output.decode().unwrap();
        assert_eq!(inputs, vec![0, 1]);
        assert_eq!(digests(&prepared.action).len(), 2);
        verifier
            .verify_execution(
                f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                &prepared,
                &Payload::default(),
            )
            .await
            .unwrap();
        verifier
            .restore_execution(
                f.execute_view(&unbound, &attempt, SIGN_ARK_REFUND),
                &prepared,
            )
            .await
            .unwrap();

        // A kickoff deletes its own intent under the escrow permission, with its binding.
        let bound = f.bind(&verifier);
        let (in_pool, _) = prepare(&verifier, &f, &bound, spend).await.unwrap();
        assert_eq!(digests(&in_pool.action), digests(&prepared.action));
    }

    #[tokio::test]
    async fn an_intent_delete_is_refused_if_it_pays_anything_or_proves_another_message() {
        let (f, escrow) = ark_fixture();
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let attempt = attempt();
        let unbound = Payload::default();
        let bound = f.bind(&verifier);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let register = format!(
            r#"{{"type":"register","onchain_output_indexes":[0],"valid_at":{now},"expire_at":{},"cosigners_public_keys":[]}}"#,
            now + 120
        );
        let refused = [
            // Outputs that move the escrow, whether to the pool or with value in an OP_RETURN.
            delete_proof(&escrow, &fresh_delete_message(), vec![funding_output(&f)]),
            delete_proof(
                &escrow,
                &fresh_delete_message(),
                vec![TxOut {
                    value: Amount::from_sat(1),
                    ..pays_nothing()[0].clone()
                }],
            ),
            // A registration, even one paying nothing, would put the escrow in a batch.
            delete_proof(&escrow, &register, pays_nothing()),
            // A delete that expired, or that stays valid for too long.
            delete_proof(&escrow, &delete_message(now - 1), pays_nothing()),
            delete_proof(&escrow, &delete_message(now + 24 * 60 * 60), pays_nothing()),
        ];
        for spend in refused {
            assert!(verifier
                .prepare(
                    f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                    &delete_parameters(spend.clone()),
                )
                .await
                .is_err());
            assert!(prepare(&verifier, &f, &bound, spend).await.is_err());
        }

        // The message the proof commits to, not another the request names.
        let ArkEscrowSpend::DeleteIntent { proof_psbt, .. } =
            delete_proof(&escrow, &fresh_delete_message(), pays_nothing())
        else {
            unreachable!()
        };
        let swapped = ArkEscrowSpend::DeleteIntent {
            proof_psbt,
            message: delete_message(now + 60),
        };
        assert!(verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &delete_parameters(swapped),
            )
            .await
            .is_err());

        // Only the refund permission deletes without a binding, and only a delete proof.
        let spend = delete_proof(&escrow, &fresh_delete_message(), pays_nothing());
        assert!(verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_ESCROW, &BTreeMap::new()),
                &delete_parameters(spend),
            )
            .await
            .is_err());
        let intent = ArkEscrowSpend::IntentProof {
            proof_psbt: psbt_hex(&intent_proof(&escrow, vec![funding_output(&f)])),
        };
        assert!(verifier
            .prepare(
                f.prepare_view(&unbound, &attempt, SIGN_ARK_REFUND, &BTreeMap::new()),
                &delete_parameters(intent),
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_compact_scope_signs_against_the_batch_outpoint_as_the_full_one_does() {
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let (f, escrow) = ark_fixture();
        let bound = f.bind(&verifier);
        let batch = new_batch(&f, &escrow);
        let contract = funded(&f, &batch.commitment);
        let attempt = ActionAttempt {
            attempt_id: Uuid::now_v7(),
            signing_session_id: Some(SessionId::new_v7()),
        };
        let prior = BTreeMap::new();
        let scope = f.scope_for(&contract);
        let funding = Some(ArkFunding::new(&batch.commitment, 0));
        let full = Payload::encode(&ActionParameters::SignContract {
            scope: scope.clone(),
            ark_funding: funding.clone(),
        })
        .unwrap();
        let compact = |ark_funding: Option<ArkFunding>, scope: &SigningScope| {
            Payload::encode(&ActionParameters::SignContractCompact {
                items: ContractItem::compact(scope),
                ark_funding,
            })
            .unwrap()
        };
        let from_full = verifier
            .prepare(
                f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                &full,
            )
            .await
            .unwrap();
        let from_compact = verifier
            .prepare(
                f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                &compact(funding, &scope),
            )
            .await
            .unwrap();
        assert_eq!(from_compact, from_full);
        verifier
            .verify_execution(
                f.execute_view(&bound, &attempt, SIGN_CONTRACT),
                &from_compact,
                &Payload::default(),
            )
            .await
            .unwrap();
        // Messages of the unfunded contract, or no commitment at all, are refused.
        for (ark_funding, scope) in [
            (Some(ArkFunding::new(&batch.commitment, 0)), f.scope()),
            (None, scope),
        ] {
            assert!(verifier
                .prepare(
                    f.prepare_view(&bound, &attempt, SIGN_CONTRACT, &prior),
                    &compact(ark_funding, &scope)
                )
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn a_kickoffs_forfeits_verify_its_contract_once_but_never_a_changed_one() {
        let verifier = CoordinatorVerifier::default().with_test_ledger();
        let (f, escrow) = ark_fixture();
        let bound = f.bind(&verifier);
        let batch = new_batch(&f, &escrow);
        let signed = sign_contract(&funded(&f, &batch.commitment));
        let (first, _) = prepare(&verifier, &f, &bound, forfeit_spend(&batch, &signed))
            .await
            .unwrap();
        let (again, attempt) = prepare(&verifier, &f, &bound, forfeit_spend(&batch, &signed))
            .await
            .unwrap();
        assert_eq!(again.action, first.action);
        verifier
            .verify_execution(
                f.execute_view(&bound, &attempt, SIGN_ARK_ESCROW),
                &again,
                &Payload::default(),
            )
            .await
            .unwrap();
        let mut changed = signed.clone();
        changed.expiry_tx_signature = changed.split_tx_signatures.values().next().cloned();
        assert!(
            prepare(&verifier, &f, &bound, forfeit_spend(&batch, &changed))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn missing_durable_witness_refuses_preparation_execution_and_restoration() {
    let verifier = CoordinatorVerifier::default();
    let f = fixture(false);
    let prepared_by = CoordinatorVerifier::default().with_test_ledger();
    let bound = f.bind(&prepared_by);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let params = f.settlement_parameters(&attempt);
    let prior = BTreeMap::new();
    assert!(verifier
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &prior),
            &params
        )
        .await
        .is_err());
    let prepared = prepared_by
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &prior),
            &params,
        )
        .await
        .unwrap();
    let proof = Payload::encode(&PaymentEvidence {
        payment_preimage: [9; 32],
    })
    .unwrap();
    assert!(verifier
        .verify_execution(
            f.execute_view(&bound, &attempt, RELEASE_PREIMAGE),
            &prepared,
            &proof
        )
        .await
        .is_err());
    assert!(verifier
        .restore_execution(
            f.execute_view(&bound, &attempt, RELEASE_PREIMAGE),
            &prepared
        )
        .await
        .is_err());
}

#[test]
fn signing_derivations_are_shared_only_for_the_exact_funded_contract() {
    let cache = crate::signing_requirements::SigningRequirements::default();
    let mut contract = fixture(false).contract;
    let first = cache.get(&contract).unwrap();
    assert_eq!(*first, payout::signing_requirements(&contract).unwrap());
    assert!(Arc::ptr_eq(&first, &cache.get(&contract).unwrap()));
    contract.funding_outpoint.vout = 1;
    let moved = cache.get(&contract).unwrap();
    assert!(!Arc::ptr_eq(&first, &moved));
    assert_ne!(
        *first, *moved,
        "the actual funding outpoint changes the messages"
    );
    contract.contract_parameters.players[0].ticket_hash = payout::sha256(&[99; 32]);
    let changed = cache.get(&contract).unwrap();
    assert_ne!(*changed, *moved);
    for vout in 2..7 {
        contract.funding_outpoint.vout = vout;
        cache.get(&contract).unwrap();
    }
    assert!(
        !Arc::ptr_eq(&first, &cache.get(&fixture(false).contract).unwrap()),
        "old contracts are evicted from the bounded cache"
    );
    contract.contract_parameters.players.clear();
    assert!(cache.get(&contract).is_err());
    assert!(
        cache.get(&contract).is_err(),
        "a failed derivation is never cached as success"
    );
}

#[cfg(feature = "lnurl")]
#[tokio::test]
async fn automatic_expiry_downgrade_is_rejected_when_attested_outcome_pays_more() {
    let mut f = fixture(true);
    let user = f.policy.policy.context.user_id.clone();
    let user2 = UserId::new_v7();
    let maker = f.manifest.manifest.coordinator_user_id.clone();
    // Rebuild manifest including both players so `bind()` validates all participant keys/policies.
    let mut manifest_body = f.manifest.manifest.clone();
    manifest_body
        .participant_verifiers
        .insert(user2.clone(), public(23));
    f.manifest = SignedSessionManifest::sign(manifest_body, &[11; 32]).unwrap();

    // Two-player contract: player 0 wins 100% on Attestation(0), but only 50% on Expiry.
    let player_two = Player {
        pubkey: Scalar::from_slice(&[24; 32]).unwrap().base_point_mul(),
        ticket_hash: payout::sha256(&[55; 32]),
        payout_hash: payout::sha256(&[66; 32]),
    };
    let params = &mut f.contract.contract_parameters;
    params.players.push(player_two);
    params.outcome_payouts = BTreeMap::from([
        (Outcome::Attestation(0), BTreeMap::from([(0, 100)])),
        (Outcome::Expiry, BTreeMap::from([(0, 50), (1, 50)])),
    ]);
    // Put expiry in the past so Outcome::Expiry is eligible.
    params.event.expiry = Some(1_600_000_000);
    let competition_id = Uuid::now_v7();
    let make_reg = |uid: &UserId, idx: usize, secret: u8, preimage_byte: u8| {
        let terms = ContractAuthorization {
            competition_id,
            entry_id: Uuid::now_v7(),
            network: Network::Regtest,
            player_index: idx,
            player_count: 2,
            ticket_hash: params.players[idx].ticket_hash,
            payout_hash: params.players[idx].payout_hash,
            market_maker: params.market_maker.clone(),
            event: params.event.clone(),
            outcome_payouts: params.outcome_payouts.clone(),
            funding_value: params.funding_value,
            relative_locktime_block_delta: 72,
            max_fee_rate: params.fee_rate,
        };
        let context = EscrowContext {
            keygen_session_id: f.manifest.manifest.keygen_session_id.clone(),
            user_id: uid.clone(),
            escrow_id: terms.entry_id,
            manifest_digest: f.manifest.digest().unwrap().try_into().unwrap(),
            application: ApplicationContext::commit("placeholder".into(), 1, &[]).unwrap(),
        };
        registration(
            context,
            &[secret; 32],
            PayoutPolicy {
                queued_entry: None,
                automatic_lightning_address: Some("alice+prize@wallet.example".into()),
                allow_invoice_fallback: true,
                release_entry_key_after_payment: true,
                contract_terms: serde_json::to_string(&terms).unwrap(),
                ark_escrow: None,
            },
            &[preimage_byte; 32],
            Recipient {
                encryption_public_key: PublicKeyBytes::new(&public(18)).unwrap(),
            },
        )
        .unwrap()
        .policy
        .clone()
    };
    let policy0 = make_reg(&user, 0, 14, 6);
    let policy1 = make_reg(&user2, 1, 24, 66);
    f.policy = policy0.clone();
    f.policies = BTreeMap::from([(user.clone(), policy0), (user2.clone(), policy1)]);
    f.keys = BTreeMap::from([
        (user, PublicKeyBytes::new(&public(14)).unwrap()),
        (user2, PublicKeyBytes::new(&public(24)).unwrap()),
        (maker, PublicKeyBytes::new(&public(18)).unwrap()),
    ]);

    let expiry_owed = payout::owed_sats(
        &f.contract.contract_parameters,
        &Outcome::Expiry,
        &public(14),
    )
    .unwrap();
    let expiry_invoice = invoice_for(expiry_owed, [9; 32]);

    let (client, server) =
        crate::lnurl_transport::fixtures::automatic_payout_tls_fixture(expiry_invoice.clone())
            .await;
    let verifier = CoordinatorVerifier::with_lnurl(client).with_test_ledger();
    let bound = f.bind(&verifier);
    let attempt = ActionAttempt {
        attempt_id: Uuid::now_v7(),
        signing_session_id: None,
    };
    let sigs_json = serde_json::to_string(&sign_contract(&f.contract)).unwrap();

    // 1. PayoutMethod::Automatic on Outcome::Expiry MUST be rejected when an attested outcome pays more.
    let auto_payload = Payload::encode(&ActionParameters::PrepareSettlement {
        ark_funding: None,
        claim_id: attempt.attempt_id,
        contract_signatures: sigs_json.clone(),
        attestation: None,
        method: PayoutMethod::Automatic,
    })
    .unwrap();
    let err = verifier
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &BTreeMap::new()),
            &auto_payload,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Automatic expiry settlement"),
        "unexpected error: {err}"
    );
    server.abort();

    // 2. Player-authorized PayoutMethod::Invoice on Outcome::Expiry remains permitted.
    let (_, consent) = policy(&f.policy).unwrap();
    let authorization = SignedInvoiceAuthorization::sign(
        &[14; 32],
        InvoiceAuthorizationContext {
            keygen_session_id: f.manifest.manifest.keygen_session_id.clone(),
            user_id: f.policy.policy.context.user_id.clone(),
            claim_id: attempt.attempt_id,
            competition_id: consent.competition_id(),
            entry_id: consent.entry_id(),
            contract_digest: payout::contract_digest(&f.contract).unwrap(),
            invoice_digest: payout::invoice_digest(&expiry_invoice),
            amount_msat: expiry_owed * 1_000,
            expires_at: now().unwrap() + 600,
        },
    )
    .unwrap();
    let invoice_payload = Payload::encode(&ActionParameters::PrepareSettlement {
        ark_funding: None,
        claim_id: attempt.attempt_id,
        contract_signatures: sigs_json,
        attestation: None,
        method: PayoutMethod::Invoice {
            invoice: expiry_invoice,
            authorization,
        },
    })
    .unwrap();
    verifier
        .prepare(
            f.prepare_view(&bound, &attempt, RELEASE_PREIMAGE, &BTreeMap::new()),
            &invoice_payload,
        )
        .await
        .unwrap();
}

/// Measures the public derivation work for one enclave's seven participants,
/// each expanded, validated and executed. No signing authorization is skipped.
#[test]
#[ignore = "20-player, two-place performance measurement"]
fn twenty_player_signing_derivation_benchmark() {
    let mut contract = fixture(false).contract;
    let params = &mut contract.contract_parameters;
    params.players = (0..20)
        .map(|i| Player {
            pubkey: Scalar::from_slice(&[20 + i; 32]).unwrap().base_point_mul(),
            ticket_hash: payout::sha256(&[50 + i; 32]),
            payout_hash: payout::sha256(&[80 + i; 32]),
        })
        .collect();
    params.outcome_payouts.clear();
    params.event.locking_points.clear();
    for winner in 0..20 {
        for runner_up in 0..20 {
            if winner == runner_up {
                continue;
            }
            let index = params.event.locking_points.len();
            let mut secret = [0u8; 32];
            secret[28..].copy_from_slice(&(index as u32 + 1).to_be_bytes());
            params
                .event
                .locking_points
                .push(Scalar::from_slice(&secret).unwrap().base_point_mul().into());
            params.outcome_payouts.insert(
                Outcome::Attestation(index),
                BTreeMap::from([(winner, 2), (runner_up, 1)]),
            );
        }
    }
    params
        .outcome_payouts
        .insert(Outcome::Expiry, (0..20).map(|i| (i, 1)).collect());
    params.funding_value = Amount::from_sat(100_000);
    params.outcome_bound_splits = true;
    let started = std::time::Instant::now();
    let expected = payout::signing_requirements(&contract).unwrap();
    let one = started.elapsed();
    let started = std::time::Instant::now();
    for _ in 0..21 {
        std::hint::black_box(payout::signing_requirements(&contract).unwrap());
    }
    let before = started.elapsed();
    let cache = crate::signing_requirements::SigningRequirements::default();
    let started = std::time::Instant::now();
    for _ in 0..21 {
        assert_eq!(*cache.get(&contract).unwrap(), expected);
    }
    eprintln!("20 players / 2 places: {} requirements, one derivation {:?}, 21 uncached {:?}, 21 cached {:?}",
        expected.len(), one, before, started.elapsed());
}
