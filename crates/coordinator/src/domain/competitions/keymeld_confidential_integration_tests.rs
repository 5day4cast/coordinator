//! Production Coordinator service and trusted DLC verifier, connected through the
//! real encrypted HTTP transport. Deterministic enclave keys simulate custody;
//! this test does not exercise Nitro attestation, KMS, or a Lightning node.
use crate::{
    config::{CheckpointFormat, KeymeldSettings},
    infra::{
        db::{DBConnection, DatabasePoolConfig, DatabaseType},
        keymeld::*,
    },
};
use async_trait::async_trait;
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use coordinator_escrow::{
    authorization::PayoutPolicy,
    generic,
    payout::{self, ContractAuthorization},
    payout_protocol::{InvoiceAuthorizationContext, PayoutMethod, SignedInvoiceAuthorization},
};
use coordinator_escrow_verifier::CoordinatorVerifier;
use dlctix::{
    bitcoin::{hashes::Hash, Amount, FeeRate, Network, OutPoint},
    secp::Scalar,
    ContractParameters, ContractSignatures, EventLockingConditions, MarketMaker, Outcome, Player,
    TicketedDLC,
};
use keymeld_core::{
    confidential::EnclaveEnvelope,
    protocol::{Command, EnclaveCommand, EnclaveOutcome},
    EnclaveId,
};
use keymeld_enclave::{escrow_verifier::VerifierRegistry, EnclaveOperator};
use keymeld_sdk::dlctix::DlcSubsetBuilder;
use keymeld_sdk::{prelude::*, types::RegistrationContext};
use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
use std::sync::Mutex;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;

#[derive(Clone)]
struct Relay {
    operator: Arc<Mutex<Arc<EnclaveOperator>>>,
    requests: Arc<Mutex<Vec<String>>>,
    responses: Arc<Mutex<Vec<String>>>,
}
fn operator() -> Arc<EnclaveOperator> {
    operator_verifying(CoordinatorVerifier::default().with_test_ledger())
}
fn operator_verifying(verifier: CoordinatorVerifier) -> Arc<EnclaveOperator> {
    enclave_verifying(1, verifier)
}
fn enclave_verifying(id: u32, verifier: CoordinatorVerifier) -> Arc<EnclaveOperator> {
    let operator = EnclaveOperator::with_verifiers(
        EnclaveId::new(id),
        VerifierRegistry::new(vec![Arc::new(verifier)]).unwrap(),
    )
    .unwrap();
    operator.set_test_keys([14 + id as u8; 32]);
    Arc::new(operator)
}
async fn relay(
    State(state): State<Relay>,
    Json(envelope): Json<EnclaveEnvelope>,
) -> Json<EnclaveEnvelope> {
    state
        .requests
        .lock()
        .unwrap()
        .push(serde_json::to_string(&envelope).unwrap());
    let operator = state.operator.lock().unwrap().clone();
    let outcome = operator
        .handle_command(Command::new(EnclaveCommand::Confidential(Box::new(
            envelope,
        ))))
        .await
        .unwrap();
    let EnclaveOutcome::Confidential(response) = outcome.response else {
        panic!("application response escaped encryption")
    };
    state
        .responses
        .lock()
        .unwrap()
        .push(serde_json::to_string(&response).unwrap());
    Json(*response)
}
async fn public_key(State(state): State<Relay>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "enclave_id":1,"public_key":hex::encode(state.operator.lock().unwrap().get_public_key()),
        "attestation_document":"","pcr_measurements":{},"timestamp":0,"healthy":true,"key_epoch":1
    }))
}
async fn enclaves(State(state): State<Relay>) -> Json<serde_json::Value> {
    Json(serde_json::json!({"enclaves":[{
        "enclave_id":1,"public_key":hex::encode(state.operator.lock().unwrap().get_public_key()),
        "attestation_document":"","active_sessions":0,"uptime_seconds":0,
        "healthy":true,"key_epoch":1,"key_generation_time":0,"last_health_check":0
    }],"total_enclaves":1,"healthy_enclaves":1}))
}
/// A pool's enclaves behind one relay, as a gateway fronts them. It counts the requests each
/// enclave has in flight, and can hold every request for `delay`. It refuses the requests of the
/// enclave `down` names while another request is in flight, as if that enclave failed while the
/// enclaves' shares of a step ran side by side.
#[derive(Clone)]
struct PoolRelay {
    operators: Arc<BTreeMap<EnclaveId, Arc<EnclaveOperator>>>,
    delay: Arc<Mutex<Duration>>,
    down: Arc<Mutex<Option<EnclaveId>>>,
    load: Arc<Mutex<Load>>,
}

/// The requests in flight through a [`PoolRelay`].
#[derive(Default)]
struct Load {
    in_flight: BTreeMap<EnclaveId, usize>,
    /// The most requests in flight at once, over all enclaves.
    most: usize,
    /// The most requests in flight at once to any one enclave.
    most_on_one: usize,
}

impl PoolRelay {
    fn admit_request(&self, enclave: EnclaveId, down: bool) -> Result<(), axum::http::StatusCode> {
        let mut load = self.load.lock().unwrap();
        // A step's work before it splits by enclave goes one request at a time, so this fails
        // only the enclave's share.
        if down && load.in_flight.values().any(|count| *count > 0) {
            return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
        let on_one = load.in_flight.entry(enclave).or_default();
        *on_one += 1;
        let on_one = *on_one;
        let total: usize = load.in_flight.values().sum();
        load.most = load.most.max(total);
        load.most_on_one = load.most_on_one.max(on_one);
        Ok(())
    }

    fn reset_load_peaks(&self) {
        let mut load = self.load.lock().unwrap();
        load.most = 0;
        load.most_on_one = 0;
    }
}

async fn pool_relay(
    State(relay): State<PoolRelay>,
    Json(envelope): Json<EnclaveEnvelope>,
) -> Result<Json<EnclaveEnvelope>, axum::http::StatusCode> {
    let enclave = envelope.destination_enclave;
    let down = *relay.down.lock().unwrap() == Some(enclave);
    relay.admit_request(enclave, down)?;
    let delay = *relay.delay.lock().unwrap();
    tokio::time::sleep(delay).await;
    let outcome = relay.operators[&enclave]
        .handle_command(Command::new(EnclaveCommand::Confidential(Box::new(
            envelope,
        ))))
        .await
        .unwrap();
    *relay
        .load
        .lock()
        .unwrap()
        .in_flight
        .get_mut(&enclave)
        .unwrap() -= 1;
    let EnclaveOutcome::Confidential(response) = outcome.response else {
        panic!("application response escaped encryption")
    };
    Ok(Json(*response))
}
async fn pool_public_key(
    State(relay): State<PoolRelay>,
    axum::extract::Path(id): axum::extract::Path<u32>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "enclave_id":id,"public_key":hex::encode(relay.operators[&EnclaveId::new(id)].get_public_key()),
        "attestation_document":"","pcr_measurements":{},"timestamp":0,"healthy":true,"key_epoch":1
    }))
}
async fn pool_enclaves(State(relay): State<PoolRelay>) -> Json<serde_json::Value> {
    let listed: Vec<_> = relay
        .operators
        .iter()
        .map(|(id, operator)| {
            serde_json::json!({
                "enclave_id":id.as_u32(),"public_key":hex::encode(operator.get_public_key()),
                "attestation_document":"","active_sessions":0,"uptime_seconds":0,
                "healthy":true,"key_epoch":1,"key_generation_time":0,"last_health_check":0
            })
        })
        .collect();
    Json(serde_json::json!({
        "total_enclaves":listed.len(),"healthy_enclaves":listed.len(),"enclaves":listed
    }))
}
fn parameters() -> ContractParameters {
    ContractParameters {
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
        funding_value: Amount::from_sat(100_000),
        relative_locktime_block_delta: 72,
        anchor: None,
        outcome_bound_splits: false,
    }
}
fn invoice(preimage: [u8; 32]) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    InvoiceBuilder::new(Currency::Regtest)
        .amount_milli_satoshis(100_000_000)
        .description("confidential service settlement".into())
        .payment_hash(dlctix::bitcoin::hashes::sha256::Hash::from_byte_array(
            payout::sha256(&preimage),
        ))
        .payment_secret(PaymentSecret([10; 32]))
        .duration_since_epoch(now)
        .expiry_time(Duration::from_secs(600))
        .min_final_cltv_expiry_delta(18)
        .build_signed(|hash| {
            dlctix::bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(
                hash,
                &dlctix::bitcoin::secp256k1::SecretKey::from_slice(&[11; 32]).unwrap(),
            )
        })
        .unwrap()
        .to_string()
}
fn settlement_request(
    session: &DlcKeygenSession,
    user: &UserId,
    terms: &ContractAuthorization,
    binding: &PayoutContractBoundResponse,
    signatures: &ContractSignatures,
    preimage: [u8; 32],
) -> PreparePayoutRequest {
    let claim_id = Uuid::now_v7();
    let invoice = invoice(preimage);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let authorization = SignedInvoiceAuthorization::sign(
        &[14; 32],
        InvoiceAuthorizationContext {
            keygen_session_id: session.session_id.clone(),
            user_id: user.clone(),
            claim_id,
            competition_id: terms.competition_id,
            entry_id: terms.entry_id,
            contract_digest: binding.contract_digest.clone(),
            invoice_digest: payout::invoice_digest(&invoice),
            amount_msat: 100_000_000,
            expires_at: now + 600,
        },
    )
    .unwrap();
    PreparePayoutRequest {
        claim_id,
        binding_receipt: binding.binding_receipt.clone(),
        contract_signatures: serde_json::to_string(signatures).unwrap(),
        attestation: Some(hex::encode([4; 32])),
        method: PayoutMethod::Invoice {
            invoice,
            authorization,
        },
        ark_funding: None,
    }
}

async fn prepare_candidates_before_restart(
    service: Arc<dyn Keymeld>,
    session: &DlcKeygenSession,
    player: UserId,
    first_request: PreparePayoutRequest,
    renewed_request: PreparePayoutRequest,
) -> (PayoutPreparedResponse, PayoutPreparedResponse) {
    let first = service
        .prepare_payout(session, player.clone(), first_request)
        .await
        .unwrap();
    let renewed = service
        .prepare_payout(session, player, renewed_request)
        .await
        .unwrap();
    assert_ne!(first.invoice, renewed.invoice);
    assert_ne!(first.claim_id, renewed.claim_id);
    (first, renewed)
}

#[tokio::test]
async fn coordinator_service_executes_confidential_dlc_and_recovers_late_paid_candidate() {
    executes_dlc_and_recovers_late_paid_candidate(CheckpointFormat::Monolithic).await;
}

/// The restarted service resumes from format-2 checkpoints, and every save is read back.
#[tokio::test]
async fn coordinator_service_recovers_late_paid_candidate_from_partitioned_checkpoints() {
    executes_dlc_and_recovers_late_paid_candidate(CheckpointFormat::Parts).await;
}

/// The same in format 3, whose test shape keeps even this state's manifest in many nodes.
#[tokio::test]
async fn coordinator_service_recovers_late_paid_candidate_from_tree_checkpoints() {
    executes_dlc_and_recovers_late_paid_candidate(CheckpointFormat::Tree).await;
}

async fn executes_dlc_and_recovers_late_paid_candidate(format: CheckpointFormat) {
    let relay_state = Relay {
        operator: Arc::new(Mutex::new(operator())),
        requests: Default::default(),
        responses: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/api/v1/confidential", post(relay))
        .route("/api/v1/enclaves/1/public-key", get(public_key))
        .route("/api/v1/enclaves", get(enclaves))
        .with_state(relay_state.clone())
        .layer(tower_http::decompression::RequestDecompressionLayer::new());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let directory = tempfile::tempdir().unwrap();
    let db = DBConnection::new(
        directory.path().to_str().unwrap(),
        "confidential-dlc",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    )
    .await
    .unwrap();
    let maker = Uuid::now_v7();
    let player = UserId::new_v7();
    let competition = Uuid::now_v7();
    let settings = KeymeldSettings {
        enabled: true,
        dangerous_trust_unattested_enclaves: true,
        gateway_url: url,
        initial_polling_delay_ms: 1,
        max_polling_delay_ms: 10,
        checkpoint_format: format,
        ..Default::default()
    };
    let service = create_keymeld_service(settings.clone(), maker, &[18; 32], db.clone()).unwrap();
    let capabilities = service.payout_capabilities().await.unwrap();
    assert!(capabilities.payout);
    assert!(!capabilities.lnurl);
    let params = parameters();
    let subsets = DlcSubsetBuilder::new(&params, UserId::from(maker), vec![player.clone()])
        .build()
        .unwrap();
    let session = service
        .init_keygen_session(
            competition,
            vec![player.clone()],
            DlcSubsetInfo {
                definitions: subsets.definitions,
                outcome_subset_ids: subsets.outcome_subset_ids,
            },
        )
        .await
        .unwrap();
    let terms = ContractAuthorization {
        competition_id: competition,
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
        relative_locktime_block_delta: 72,
        max_fee_rate: params.fee_rate,
    };
    let policy = PayoutPolicy {
        queued_entry: None,
        automatic_lightning_address: None,
        allow_invoice_fallback: true,
        release_entry_key_after_payment: true,
        contract_terms: serde_json::to_string(&terms).unwrap(),
        ark_escrow: None,
    };
    let mut assignment = service
        .get_registration_assignment(&session, player.clone())
        .await
        .unwrap();
    assignment.payout_policy = Some(serde_json::to_string(&policy).unwrap());
    let prepared =
        coordinator_core::keymeld::prepare_payout_registration(&[14; 32], &[6; 32], &assignment)
            .await
            .unwrap();
    // The lifecycle starts keygen only once this reports every participant registered.
    let waiting = service.get_keygen_status(&session).await.unwrap();
    assert!(!waiting.is_completed);
    assert_eq!(waiting.status, "collecting_participants");
    service
        .register_participant(
            &session,
            player.clone(),
            &ParticipantRegistrationData {
                encrypted_private_key: prepared.encrypted_private_key,
                public_key: hex::encode(&prepared.context.public_key),
                auth_pubkey: prepared.auth_pubkey,
                context: prepared.context,
                payout_policy: Some(policy.clone()),
                escrow_policy: prepared.escrow_policy,
            },
        )
        .await
        .unwrap();
    let registered = service.get_keygen_status(&session).await.unwrap();
    assert!(
        registered.is_completed,
        "a fully registered session must let the lifecycle start keygen"
    );
    assert_eq!(registered.status, "participants_registered");
    service.wait_for_keygen_completion(&session).await.unwrap();
    assert_eq!(
        service.get_keygen_status(&session).await.unwrap().status,
        "completed"
    );
    let contract = ContractCommitment {
        contract_parameters: params.clone(),
        funding_outpoint: OutPoint::null(),
    };
    let expected_policies = BTreeMap::from([(player.clone(), policy)]);
    let mut changed_contract = contract.clone();
    changed_contract.contract_parameters.fee_rate = FeeRate::from_sat_per_vb_u32(2);
    let before_rejection = relay_state.requests.lock().unwrap().len();
    assert!(service
        .bind_payout_contract(&session, &changed_contract, &expected_policies)
        .await
        .is_err());
    assert!(relay_state.requests.lock().unwrap().len() > before_rejection);
    let bindings = service
        .bind_payout_contract(&session, &contract, &expected_policies)
        .await
        .unwrap();
    assert_eq!(bindings.len(), 1);
    let binding = &bindings[0];
    assert_eq!(binding.user_id, player);
    let dlc = TicketedDLC::new(params.clone(), contract.funding_outpoint).unwrap();
    let signing = dlc.signing_data().unwrap();
    let result = service
        .sign_dlc_batch(&session, &signing, &params, vec![player.clone()])
        .await
        .unwrap();
    let signatures = ContractSignatures {
        outcome_tx_signatures: result.outcome_signatures,
        split_tx_signatures: result.split_signatures,
        expiry_tx_signature: result.expiry_signature,
    };
    payout::verify_completed_contract(&contract, &signatures).unwrap();
    let first_request =
        settlement_request(&session, &player, &terms, binding, &signatures, [9; 32]);
    let renewed_request =
        settlement_request(&session, &player, &terms, binding, &signatures, [22; 32]);
    let (first, renewed) = prepare_candidates_before_restart(
        service,
        &session,
        player.clone(),
        first_request,
        renewed_request,
    )
    .await;
    // Replace both enclave state and the service. The database and authenticated
    // generic receipts are the only continuity for policy, candidate and custody.
    *relay_state.operator.lock().unwrap() = operator();
    let restored = create_keymeld_service(settings, maker, &[18; 32], db.clone()).unwrap();
    let wrong = ReleasePayoutRequest {
        claim_id: first.claim_id,
        state_receipt: first.state_receipt.clone(),
        payment_preimage: hex::encode([8; 32]),
    };
    assert!(restored
        .release_payout(&session, player.clone(), wrong)
        .await
        .is_err());
    let release = ReleasePayoutRequest {
        claim_id: first.claim_id,
        state_receipt: first.state_receipt.clone(),
        payment_preimage: hex::encode([9; 32]),
    };
    let released = restored
        .release_payout(&session, player.clone(), release.clone())
        .await
        .unwrap();
    assert_eq!(released.entry_private_key, hex::encode([14; 32]));
    assert_eq!(released.payout_preimage, hex::encode([6; 32]));
    let retry = restored
        .release_payout(&session, player.clone(), release)
        .await
        .unwrap();
    assert_eq!(retry.entry_private_key, released.entry_private_key);
    assert_eq!(retry.payout_preimage, released.payout_preimage);
    assert!(restored
        .release_payout(
            &session,
            player.clone(),
            ReleasePayoutRequest {
                claim_id: renewed.claim_id,
                state_receipt: renewed.state_receipt,
                payment_preimage: hex::encode([22; 32])
            }
        )
        .await
        .is_err());
    let wire = format!(
        "{:?}{:?}",
        relay_state.requests.lock().unwrap(),
        relay_state.responses.lock().unwrap()
    );
    for private in [
        generic::VERIFIER_ID.to_owned(),
        competition.to_string(),
        player.to_string(),
        first.invoice,
        hex::encode([14; 32]),
        hex::encode([6; 32]),
        hex::encode([9; 32]),
        "contract_signatures".into(),
        "policy_data".into(),
        "payment_preimage".into(),
    ] {
        assert!(
            !wire.contains(&private),
            "private application data exposed in relay envelopes"
        );
    }
    db.close().await.unwrap();
    server.abort();
}

/// Binds and signs through the confidential service, as the Arkade kickoff hook does.
struct ServiceContractSigner {
    service: Arc<dyn Keymeld>,
    session: DlcKeygenSession,
    players: Vec<UserId>,
    policies: BTreeMap<UserId, PayoutPolicy>,
}

#[async_trait]
impl coordinator_ark::ContractSigner for ServiceContractSigner {
    async fn sign_contract(
        &self,
        dlc: &TicketedDLC,
        _commitment_tx: &dlctix::bitcoin::Psbt,
    ) -> Result<ContractSignatures, coordinator_ark::BoxError> {
        let contract = ContractCommitment {
            contract_parameters: dlc.params().clone(),
            funding_outpoint: dlc.funding_outpoint(),
        };
        self.service
            .bind_payout_contract(&self.session, &contract, &self.policies)
            .await?;
        let result = self
            .service
            .sign_dlc_batch(
                &self.session,
                &dlc.signing_data()?,
                dlc.params(),
                self.players.clone(),
            )
            .await?;
        Ok(ContractSignatures {
            outcome_tx_signatures: result.outcome_signatures,
            split_tx_signatures: result.split_signatures,
            expiry_tx_signature: result.expiry_signature,
        })
    }
}

/// A pool of `count` players, each winning one outcome, with an expiry that splits the pot.
fn pool_parameters(count: usize) -> ContractParameters {
    let players = (0..count)
        .map(|index| Player {
            pubkey: Scalar::from_slice(&[index as u8 + 20; 32])
                .unwrap()
                .base_point_mul(),
            ticket_hash: payout::sha256(&[index as u8 + 100; 32]),
            payout_hash: payout::sha256(&[index as u8 + 150; 32]),
        })
        .collect();
    // Weights are percentages. Expiry splits the pot evenly, with the remainder to the first players.
    let mut outcome_payouts: BTreeMap<Outcome, BTreeMap<usize, u64>> = (0..count)
        .map(|index| (Outcome::Attestation(index), BTreeMap::from([(index, 100)])))
        .collect();
    let (share, remainder) = (100 / count as u64, 100 % count as u64);
    outcome_payouts.insert(
        Outcome::Expiry,
        (0..count)
            .map(|index| (index, share + u64::from((index as u64) < remainder)))
            .collect(),
    );
    ContractParameters {
        market_maker: MarketMaker {
            pubkey: Scalar::from_slice(&[18; 32]).unwrap().base_point_mul(),
        },
        players,
        event: EventLockingConditions {
            locking_points: (0..count)
                .map(|index| {
                    Scalar::from_slice(&[index as u8 + 60; 32])
                        .unwrap()
                        .base_point_mul()
                        .into()
                })
                .collect(),
            expiry: Some(3_500_000),
        },
        outcome_payouts,
        fee_rate: FeeRate::from_sat_per_vb_u32(2),
        funding_value: Amount::from_sat(20_000 * count as u64),
        relative_locktime_block_delta: 144,
        anchor: None,
        outcome_bound_splits: false,
    }
}

/// A running in-process Keymeld with a pool of registered players.
struct PoolHarness {
    service: Arc<dyn Keymeld>,
    session: DlcKeygenSession,
    params: ContractParameters,
    players: Vec<UserId>,
    policies: BTreeMap<UserId, PayoutPolicy>,
    relay: PoolRelay,
    /// The registrations of the players left unregistered, as their browsers prepared them.
    unregistered: Vec<(UserId, ParticipantRegistrationData)>,
    db: DBConnection,
    server: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

/// Entry key `index`, which is both the player's DLC key and their escrow key.
fn entry_secret(index: usize) -> [u8; 32] {
    [index as u8 + 20; 32]
}

/// What a harness's players consent to, beyond their contract.
#[derive(Default)]
struct Consent<'a> {
    /// Each player's Arkade escrow, when the pool is funded from escrows.
    escrows: Option<&'a [coordinator_ark_escrow::EntryEscrow]>,
    /// Where a refund pays, and the most its swap may keep.
    lightning_address: Option<String>,
    max_refund_fee_sats: u64,
    /// The Arkade server's checkpoint exit script, hex, which a refund's outputs are built from.
    checkpoint_exit_script: String,
    /// The provider a refund's invoice is checked against, for enclaves that verify one.
    lnurl: Option<coordinator_escrow_verifier::lnurl_transport::LnurlPayClient>,
    /// Leave keygen unfinished, as a competition cancelled before its pool filled does.
    unfinished_keygen: bool,
    /// Register only the first this many players, as a pool that never filled did. All when
    /// unset.
    registered: Option<usize>,
    /// How many enclaves the players spread over: one when unset.
    enclaves: usize,
}

impl<'a> Consent<'a> {
    fn to_escrows(escrows: Option<&'a [coordinator_ark_escrow::EntryEscrow]>) -> Self {
        Self {
            escrows,
            ..Default::default()
        }
    }
}

impl PoolHarness {
    /// Register `count` players. With `escrows`, each consents to its Arkade escrow.
    async fn start(count: usize, escrows: Option<&[coordinator_ark_escrow::EntryEscrow]>) -> Self {
        Self::start_with(pool_parameters(count), Consent::to_escrows(escrows)).await
    }

    /// Register the players of `params`, whose keys are the entry keys from [`entry_secret`].
    async fn start_with(params: ContractParameters, consent: Consent<'_>) -> Self {
        Self::start_in(CheckpointFormat::Monolithic, params, consent).await
    }

    /// As [`PoolHarness::start_with`], with the service writing checkpoints in `format`.
    async fn start_in(
        format: CheckpointFormat,
        params: ContractParameters,
        consent: Consent<'_>,
    ) -> Self {
        let Consent {
            escrows,
            lightning_address,
            max_refund_fee_sats,
            checkpoint_exit_script,
            lnurl,
            unfinished_keygen,
            registered,
            enclaves,
        } = consent;
        let count = params.players.len();
        // Only the first enclave checks refunds against an LNURL provider: those tests use one.
        let mut lnurl = lnurl;
        let relay = PoolRelay {
            operators: Arc::new(
                (1..=enclaves.max(1) as u32)
                    .map(|id| {
                        let verifier = match lnurl.take() {
                            Some(client) => {
                                CoordinatorVerifier::with_lnurl(client).with_test_ledger()
                            }
                            None => CoordinatorVerifier::default().with_test_ledger(),
                        };
                        (EnclaveId::new(id), enclave_verifying(id, verifier))
                    })
                    .collect(),
            ),
            delay: Default::default(),
            down: Default::default(),
            load: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/api/v1/confidential",
                post(pool_relay).layer(axum::extract::DefaultBodyLimit::max(
                    keymeld_core::confidential::MAX_WIRE_BYTES,
                )),
            )
            .route("/api/v1/enclaves/{id}/public-key", get(pool_public_key))
            .route("/api/v1/enclaves", get(pool_enclaves))
            .with_state(relay.clone())
            .layer(tower_http::decompression::RequestDecompressionLayer::new());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            directory.path().to_str().unwrap(),
            "pool",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let settings = KeymeldSettings {
            enabled: true,
            dangerous_trust_unattested_enclaves: true,
            gateway_url: url,
            initial_polling_delay_ms: 1,
            max_polling_delay_ms: 10,
            checkpoint_format: format,
            ..Default::default()
        };
        let maker = Uuid::now_v7();
        let service = create_keymeld_service(settings, maker, &[18; 32], db.clone()).unwrap();
        let competition = Uuid::now_v7();
        let players: Vec<UserId> = (0..count).map(|_| UserId::new_v7()).collect();
        let subsets = DlcSubsetBuilder::new(&params, UserId::from(maker), players.clone())
            .build()
            .unwrap();
        let session = service
            .init_keygen_session(
                competition,
                players.clone(),
                DlcSubsetInfo {
                    definitions: subsets.definitions,
                    outcome_subset_ids: subsets.outcome_subset_ids,
                },
            )
            .await
            .unwrap();
        let mut policies = BTreeMap::new();
        let mut unregistered = Vec::new();
        for (index, player) in players.iter().enumerate() {
            let terms = ContractAuthorization {
                competition_id: competition,
                entry_id: Uuid::now_v7(),
                network: Network::Regtest,
                player_index: index,
                player_count: count,
                ticket_hash: params.players[index].ticket_hash,
                payout_hash: params.players[index].payout_hash,
                market_maker: params.market_maker.clone(),
                event: params.event.clone(),
                outcome_payouts: params.outcome_payouts.clone(),
                funding_value: params.funding_value,
                relative_locktime_block_delta: params.relative_locktime_block_delta,
                max_fee_rate: params.fee_rate,
            };
            let policy = PayoutPolicy {
                queued_entry: None,
                automatic_lightning_address: lightning_address.clone(),
                allow_invoice_fallback: true,
                release_entry_key_after_payment: true,
                contract_terms: serde_json::to_string(&terms).unwrap(),
                ark_escrow: escrows.map(|escrows| {
                    coordinator_escrow::authorization::ArkEscrowPolicy {
                        escrow_tap_tree: hex::encode(
                            escrows[index].vtxo_script().encode_tap_tree(),
                        ),
                        max_fee_sats: 0,
                        max_refund_fee_sats,
                        checkpoint_exit_script: checkpoint_exit_script.clone(),
                    }
                }),
            };
            let mut assignment = service
                .get_registration_assignment(&session, player.clone())
                .await
                .unwrap();
            assignment.payout_policy = Some(serde_json::to_string(&policy).unwrap());
            let prepared = coordinator_core::keymeld::prepare_payout_registration(
                &entry_secret(index),
                &[index as u8 + 150; 32],
                &assignment,
            )
            .await
            .unwrap();
            let registration = ParticipantRegistrationData {
                encrypted_private_key: prepared.encrypted_private_key,
                public_key: hex::encode(&prepared.context.public_key),
                auth_pubkey: prepared.auth_pubkey,
                context: prepared.context,
                payout_policy: Some(policy.clone()),
                escrow_policy: prepared.escrow_policy,
            };
            if index >= registered.unwrap_or(count) {
                unregistered.push((player.clone(), registration));
                continue;
            }
            service
                .register_participant(&session, player.clone(), &registration)
                .await
                .unwrap();
            policies.insert(player.clone(), policy);
        }
        if !unfinished_keygen {
            service.wait_for_keygen_completion(&session).await.unwrap();
        }
        Self {
            service,
            session,
            params,
            players,
            policies,
            relay,
            unregistered,
            db,
            server,
            _directory: directory,
        }
    }

    async fn stop(self) {
        self.db.close().await.unwrap();
        self.server.abort();
    }
}

/// How long Keymeld takes to bind and sign a whole pool inside the Arkade kickoff hook.
///
/// The kickoff must finish this within the rest of the server's session after `BatchFinalization`.
/// This runs the real confidential transport and enclave logic in process, so it excludes network latency.
///
///     KEYMELD_POOL_SIZES=3,10,25 cargo test -p coordinator --release pool_signing_fits -- --ignored --nocapture
#[tokio::test]
#[ignore = "timing measurement; run in release"]
async fn pool_signing_fits_in_the_kickoff_hook() {
    let sizes: Vec<usize> = std::env::var("KEYMELD_POOL_SIZES")
        .unwrap_or_else(|_| "3".into())
        .split(',')
        .map(|size| size.trim().parse().unwrap())
        .collect();
    for count in sizes {
        let registered = std::time::Instant::now();
        let pool = PoolHarness::start(count, None).await;
        let before_batch = registered.elapsed();
        let PoolHarness {
            service,
            session,
            params,
            players,
            policies,
            ..
        } = &pool;
        let (service, session, params, players, policies) = (
            service.clone(),
            session.clone(),
            params.clone(),
            players.clone(),
            policies.clone(),
        );

        let hooks = coordinator_ark::DlcKickoff::new(
            params.clone(),
            ServiceContractSigner {
                service: service.clone(),
                session,
                players,
                policies,
            },
        )
        .unwrap();
        let commitment = dlctix::bitcoin::Transaction {
            version: dlctix::bitcoin::transaction::Version::TWO,
            lock_time: dlctix::bitcoin::absolute::LockTime::ZERO,
            input: vec![dlctix::bitcoin::TxIn {
                previous_output: OutPoint::new(dlctix::bitcoin::Txid::from_byte_array([7; 32]), 0),
                ..Default::default()
            }],
            output: vec![hooks.funding_output().clone()],
        };
        let funding = OutPoint::new(commitment.compute_txid(), 0);
        let commitment = dlctix::bitcoin::Psbt::from_unsigned_tx(commitment).unwrap();

        let started = std::time::Instant::now();
        coordinator_ark::KickoffHooks::before_forfeits(&hooks, funding, &commitment)
            .await
            .unwrap();
        let in_hook = started.elapsed();
        let contract = hooks.signed_contract().unwrap();
        let signatures = contract.all_signatures();
        println!(
            "{count} players: registration and keygen {:.2}s; bind, sign, and verify in the hook {:.2}s \
             ({} outcome, {} split, expiry {})",
            before_batch.as_secs_f64(),
            in_hook.as_secs_f64(),
            signatures.outcome_tx_signatures.len(),
            signatures.split_tx_signatures.len(),
            signatures.expiry_tx_signature.is_some(),
        );
        pool.stop().await;
    }
}

/// Prints how long each Keymeld signing call takes.
struct Timed(Arc<crate::domain::KeymeldArkPool>);

#[async_trait]
impl coordinator_ark::ContractSigner for Timed {
    async fn sign_contract(
        &self,
        dlc: &TicketedDLC,
        commitment_tx: &dlctix::bitcoin::Psbt,
    ) -> Result<ContractSignatures, coordinator_ark::BoxError> {
        let started = std::time::Instant::now();
        let signatures = self.0.sign_contract(dlc, commitment_tx).await;
        println!("  contract: {:.2}s", started.elapsed().as_secs_f64());
        signatures
    }

    async fn keep(
        &self,
        contract: &dlctix::SignedContract,
        commitment_tx: &dlctix::bitcoin::Psbt,
    ) -> Result<(), coordinator_ark::BoxError> {
        self.0.keep(contract, commitment_tx).await
    }
}

#[async_trait]
impl coordinator_ark::EscrowSigner for Timed {
    async fn sign(
        &self,
        requests: &[coordinator_ark::SigningRequest],
    ) -> Result<Vec<dlctix::bitcoin::secp256k1::schnorr::Signature>, coordinator_ark::BoxError>
    {
        let started = std::time::Instant::now();
        let signatures = self.0.sign(requests).await;
        let kind = match requests.first().map(|request| &request.purpose) {
            Some(coordinator_ark::SigningPurpose::IntentProof) => "intent proof",
            _ => "forfeits",
        };
        println!(
            "  {kind}: {} signatures in {:.2}s",
            requests.len(),
            started.elapsed().as_secs_f64()
        );
        signatures
    }
}

/// A pool funded from Arkade escrows, with Keymeld signing every player's escrow spends and the
/// whole contract. The scripted arkd checks every intent proof and forfeit signature itself.
///
///     KEYMELD_ARK_PLAYERS=10 cargo test -p coordinator --lib keymeld_signs -- --nocapture
#[tokio::test]
async fn keymeld_signs_an_arkade_pool_kickoff() {
    use coordinator_ark::testing::{keypair, mock_info, xonly, Commitment, MockArkd};
    use coordinator_ark::{
        escrow_terms, fund_pool, server_rules, DlcKickoff, EscrowInput, KeypairSigner,
        KickoffConfig, PoolFunding,
    };

    let count: usize = std::env::var("KEYMELD_ARK_PLAYERS")
        .ok()
        .map(|count| count.parse().unwrap())
        .unwrap_or(3);
    let info = mock_info(&keypair(7));
    let rules = server_rules(&info).unwrap();
    let market_maker = keypair(18);
    let escrows: Vec<_> = (0..count)
        .map(|index| {
            let entry_key = keypair(entry_secret(index)[0]);
            let terms = escrow_terms(
                &rules,
                xonly(&entry_key),
                xonly(&market_maker),
                1_790_000_000,
                1_789_900_000,
            )
            .unwrap();
            coordinator_ark_escrow::EntryEscrow::new(terms).unwrap()
        })
        .collect();
    let harness = PoolHarness::start(count, Some(&escrows)).await;

    // Arkade-funded: the pool is bound before the batch, without a funding outpoint.
    harness
        .service
        .bind_payout_contract(
            &harness.session,
            &ContractCommitment {
                contract_parameters: harness.params.clone(),
                funding_outpoint: OutPoint::null(),
            },
            &harness.policies,
        )
        .await
        .unwrap();

    let inputs = escrows
        .into_iter()
        .enumerate()
        .map(|(index, escrow)| EscrowInput {
            escrow,
            outpoint: OutPoint::new(
                dlctix::bitcoin::Txid::from_byte_array([index as u8 + 1; 32]),
                0,
            ),
            amount: Amount::from_sat(20_000),
        })
        .collect();
    let keymeld_pool = Arc::new(crate::domain::KeymeldArkPool::new_without_store(
        harness.service.clone(),
        harness.session.clone(),
        (0..count)
            .map(|index| {
                (
                    xonly(&keypair(entry_secret(index)[0])),
                    harness.players[index].clone(),
                )
            })
            .collect(),
    ));
    let timed = Timed(keymeld_pool.clone());
    let hooks = DlcKickoff::new(harness.params.clone(), timed).unwrap();
    let pool = PoolFunding::new(inputs, hooks.funding_output().clone(), &rules, info.dust).unwrap();
    let arkd = MockArkd::new(&pool, &info, Commitment::PaysThePool);

    let started = std::time::Instant::now();
    let kickoff = fund_pool(
        &arkd,
        &info,
        &pool,
        &Timed(keymeld_pool.clone()),
        &KeypairSigner::new([market_maker]),
        &hooks,
        &KickoffConfig {
            intent_lifetime: Duration::from_secs(120),
            timeout: Duration::from_secs(120),
        },
    )
    .await
    .unwrap();
    println!(
        "{count} players: Keymeld signed the intent proof, contract and forfeits in {:.2}s",
        started.elapsed().as_secs_f64()
    );

    let contract = hooks.signed_contract().expect("signed before the forfeits");
    assert_eq!(contract.dlc().funding_outpoint(), kickoff.funding);
    let expiry = contract.expiry_tx().expect("a signed expiry transaction");
    assert_eq!(expiry.input[0].previous_output, kickoff.funding);
    assert_eq!(arkd.forfeits().len(), count);
    assert_eq!(
        keymeld_pool
            .signed_contract()
            .map(|kept| kept.dlc().funding_outpoint()),
        Some(kickoff.funding)
    );

    // A retried batch has a new commitment transaction, so the contract is signed again for the
    // new funding outpoint, in the same keygen session.
    let retry = MockArkd::new(&pool, &info, Commitment::PaysThePool).with_batch_nonce(1);
    let hooks = DlcKickoff::new(harness.params.clone(), Timed(keymeld_pool.clone())).unwrap();
    let second = fund_pool(
        &retry,
        &info,
        &pool,
        &Timed(keymeld_pool.clone()),
        &KeypairSigner::new([market_maker]),
        &hooks,
        &KickoffConfig {
            intent_lifetime: Duration::from_secs(120),
            timeout: Duration::from_secs(120),
        },
    )
    .await
    .unwrap();
    assert_ne!(second.funding, kickoff.funding);
    assert_eq!(
        hooks
            .signed_contract()
            .map(|signed| signed.dlc().funding_outpoint()),
        Some(second.funding)
    );
    harness.stop().await;
}

/// Signs through [`crate::domain::KeymeldArkPool`], noting the most requests the relay had in
/// flight during each step, overall and to any one enclave. With `down`, the relay refuses one
/// enclave's requests during the step it names.
struct Watched {
    pool: Arc<crate::domain::KeymeldArkPool>,
    relay: PoolRelay,
    down: Option<(&'static str, EnclaveId)>,
    seen: Mutex<BTreeMap<&'static str, (usize, usize)>>,
}

impl Watched {
    fn new(
        pool: Arc<crate::domain::KeymeldArkPool>,
        relay: PoolRelay,
        down: Option<(&'static str, EnclaveId)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            relay,
            down,
            seen: Default::default(),
        })
    }

    async fn watch<T>(&self, step: &'static str, run: impl std::future::Future<Output = T>) -> T {
        self.relay.reset_load_peaks();
        *self.relay.down.lock().unwrap() = self
            .down
            .filter(|(during, _)| *during == step)
            .map(|(_, enclave)| enclave);
        let started = std::time::Instant::now();
        let result = run.await;
        println!("  {step}: {:.3}s", started.elapsed().as_secs_f64());
        *self.relay.down.lock().unwrap() = None;
        let load = self.relay.load.lock().unwrap();
        self.seen
            .lock()
            .unwrap()
            .insert(step, (load.most, load.most_on_one));
        result
    }

    fn seen(&self, step: &str) -> (usize, usize) {
        self.seen.lock().unwrap()[step]
    }
}

#[async_trait]
impl coordinator_ark::ContractSigner for Watched {
    async fn sign_contract(
        &self,
        dlc: &TicketedDLC,
        commitment_tx: &dlctix::bitcoin::Psbt,
    ) -> Result<ContractSignatures, coordinator_ark::BoxError> {
        self.watch("contract", self.pool.sign_contract(dlc, commitment_tx))
            .await
    }

    async fn keep(
        &self,
        contract: &dlctix::SignedContract,
        commitment_tx: &dlctix::bitcoin::Psbt,
    ) -> Result<(), coordinator_ark::BoxError> {
        self.pool.keep(contract, commitment_tx).await
    }
}

#[async_trait]
impl coordinator_ark::EscrowSigner for Watched {
    async fn sign(
        &self,
        requests: &[coordinator_ark::SigningRequest],
    ) -> Result<Vec<dlctix::bitcoin::secp256k1::schnorr::Signature>, coordinator_ark::BoxError>
    {
        let step = match requests.first().map(|request| &request.purpose) {
            Some(coordinator_ark::SigningPurpose::IntentProof) => "intent proof",
            Some(coordinator_ark::SigningPurpose::DeleteIntent { .. }) => "intent delete",
            _ => "forfeits",
        };
        self.watch(step, self.pool.sign(requests)).await
    }
}

/// A pool of `count` players funded from Arkade escrows, spread over `enclaves` enclaves, and
/// bound before its batch without a funding outpoint.
struct ArkadePool {
    harness: PoolHarness,
    funding: coordinator_ark::PoolFunding,
    keymeld: Arc<crate::domain::KeymeldArkPool>,
}

impl ArkadePool {
    async fn start(count: usize, enclaves: usize) -> Self {
        Self::start_with(pool_parameters(count), enclaves).await
    }

    async fn start_with(params: ContractParameters, enclaves: usize) -> Self {
        let count = params.players.len();
        use coordinator_ark::testing::{keypair, mock_info, xonly};
        use coordinator_ark::{escrow_terms, server_rules, EscrowInput, PoolFunding};

        let info = mock_info(&keypair(7));
        let rules = server_rules(&info).unwrap();
        let escrows: Vec<_> = (0..count)
            .map(|index| {
                let terms = escrow_terms(
                    &rules,
                    xonly(&keypair(entry_secret(index)[0])),
                    xonly(&keypair(18)),
                    1_790_000_000,
                    1_789_900_000,
                )
                .unwrap();
                coordinator_ark_escrow::EntryEscrow::new(terms).unwrap()
            })
            .collect();
        let harness = PoolHarness::start_with(
            params,
            Consent {
                escrows: Some(&escrows),
                enclaves,
                ..Default::default()
            },
        )
        .await;
        harness
            .service
            .bind_payout_contract(
                &harness.session,
                &ContractCommitment {
                    contract_parameters: harness.params.clone(),
                    funding_outpoint: OutPoint::null(),
                },
                &harness.policies,
            )
            .await
            .unwrap();
        let inputs = escrows
            .into_iter()
            .enumerate()
            .map(|(index, escrow)| EscrowInput {
                escrow,
                outpoint: OutPoint::new(
                    dlctix::bitcoin::Txid::from_byte_array([index as u8 + 1; 32]),
                    0,
                ),
                amount: Amount::from_sat(20_000),
            })
            .collect();
        let keymeld = Arc::new(crate::domain::KeymeldArkPool::new_without_store(
            harness.service.clone(),
            harness.session.clone(),
            (0..count)
                .map(|index| {
                    (
                        xonly(&keypair(entry_secret(index)[0])),
                        harness.players[index].clone(),
                    )
                })
                .collect(),
        ));
        let output = coordinator_ark::DlcKickoff::new(harness.params.clone(), keymeld.clone())
            .unwrap()
            .funding_output()
            .clone();
        let funding = PoolFunding::new(inputs, output, &rules, info.dust).unwrap();
        Self {
            harness,
            funding,
            keymeld,
        }
    }

    /// Kick the pool off in a batch of a scripted arkd, which checks every intent proof and
    /// forfeit signature itself. Returns the kickoff and the forfeits arkd received.
    async fn kick_off(
        &self,
        signer: &Arc<Watched>,
        batch_nonce: u8,
    ) -> (
        Result<coordinator_ark::Kickoff, coordinator_ark::Error>,
        Vec<dlctix::bitcoin::Psbt>,
    ) {
        use coordinator_ark::testing::{keypair, mock_info, Commitment, MockArkd};
        let info = mock_info(&keypair(7));
        let arkd = MockArkd::new(&self.funding, &info, Commitment::PaysThePool)
            .with_batch_nonce(batch_nonce);
        let hooks =
            coordinator_ark::DlcKickoff::new(self.harness.params.clone(), signer.clone()).unwrap();
        let kickoff = coordinator_ark::fund_pool(
            &arkd,
            &info,
            &self.funding,
            &**signer,
            &coordinator_ark::KeypairSigner::new([keypair(18)]),
            &hooks,
            &coordinator_ark::KickoffConfig {
                intent_lifetime: Duration::from_secs(120),
                timeout: Duration::from_secs(120),
            },
        )
        .await;
        (kickoff, arkd.forfeits())
    }

    /// The enclave of the pool's second player.
    fn an_enclave(&self) -> EnclaveId {
        self.harness
            .session
            .recipient_authorization
            .user_enclave_assignments[&self.harness.players[1]]
    }
}

/// Inside a batch, each enclave's share of the contract permits and escrow spends runs beside the
/// others, one request at a time per enclave, and the forfeits arkd checks come back in order.
#[tokio::test]
async fn keymeld_signs_each_enclaves_share_of_an_arkade_kickoff_side_by_side() {
    let pool = ArkadePool::start(6, 3).await;
    assert_eq!(pool.harness.relay.operators.len(), 3);
    // Hold each request, so shares that run side by side overlap at the relay.
    *pool.harness.relay.delay.lock().unwrap() = Duration::from_millis(20);
    let signer = Watched::new(pool.keymeld.clone(), pool.harness.relay.clone(), None);

    let (kickoff, forfeits) = pool.kick_off(&signer, 0).await;
    let kickoff = kickoff.unwrap();
    assert_eq!(forfeits.len(), 6);
    assert_eq!(
        pool.keymeld
            .signed_contract()
            .map(|kept| kept.dlc().funding_outpoint()),
        Some(kickoff.funding)
    );
    for step in ["intent proof", "contract", "forfeits"] {
        let (most, most_on_one) = signer.seen(step);
        assert_eq!(most_on_one, 1, "{step}: one request at a time per enclave");
        assert!(most > 1, "{step}: the enclaves' shares ran side by side");
    }
    pool.harness.stop().await;
}

/// An enclave that fails its share fails the whole step, and nothing its peers signed is used:
/// no forfeit reaches arkd. The next batch signs afresh.
#[tokio::test]
async fn an_enclave_failing_its_share_fails_the_kickoff_step() {
    let pool = ArkadePool::start(6, 3).await;
    let enclave = pool.an_enclave();
    *pool.harness.relay.delay.lock().unwrap() = Duration::from_millis(20);

    let signer = Watched::new(
        pool.keymeld.clone(),
        pool.harness.relay.clone(),
        Some(("contract", enclave)),
    );
    let (kickoff, forfeits) = pool.kick_off(&signer, 0).await;
    assert!(matches!(kickoff, Err(coordinator_ark::Error::Hook(_))));
    assert!(forfeits.is_empty());
    assert!(pool.keymeld.signed_contract().is_none());

    let signer = Watched::new(
        pool.keymeld.clone(),
        pool.harness.relay.clone(),
        Some(("forfeits", enclave)),
    );
    let (kickoff, forfeits) = pool.kick_off(&signer, 1).await;
    assert!(kickoff.is_err());
    assert!(forfeits.is_empty());

    let signer = Watched::new(pool.keymeld.clone(), pool.harness.relay.clone(), None);
    let (kickoff, forfeits) = pool.kick_off(&signer, 2).await;
    kickoff.unwrap();
    assert_eq!(forfeits.len(), 6);
    pool.harness.stop().await;
}

#[tokio::test]
async fn durable_contract_signing_checkpoints_concurrent_rounds_and_replays_them() {
    contract_signing_replays_its_rounds(CheckpointFormat::Monolithic).await;
}

/// The same signing in format 2. Every save is read back and compared with the SDK's journal,
/// after each round's outcomes change their entries in place while the writer reuses the
/// other entries' parts.
#[tokio::test]
async fn durable_contract_signing_replays_rounds_from_partitioned_checkpoints() {
    contract_signing_replays_its_rounds(CheckpointFormat::Parts).await;
}

/// The same signing in format 3: each save also stores and drops manifest nodes.
#[tokio::test]
async fn durable_contract_signing_replays_rounds_from_tree_checkpoints() {
    contract_signing_replays_its_rounds(CheckpointFormat::Tree).await;
}

/// Outside a batch, permits remain sequential and each concurrent signing round
/// checkpoints all of its requests. A completed retry reloads the saved results.
async fn contract_signing_replays_its_rounds(format: CheckpointFormat) {
    let pool = PoolHarness::start_in(
        format,
        pool_parameters(6),
        Consent {
            enclaves: 3,
            ..Default::default()
        },
    )
    .await;
    *pool.relay.delay.lock().unwrap() = Duration::from_millis(5);
    pool.relay.load.lock().unwrap().most = 0;
    let hooks = coordinator_ark::DlcKickoff::new(
        pool.params.clone(),
        ServiceContractSigner {
            service: pool.service.clone(),
            session: pool.session.clone(),
            players: pool.players.clone(),
            policies: pool.policies.clone(),
        },
    )
    .unwrap();
    let commitment = dlctix::bitcoin::Transaction {
        version: dlctix::bitcoin::transaction::Version::TWO,
        lock_time: dlctix::bitcoin::absolute::LockTime::ZERO,
        input: vec![dlctix::bitcoin::TxIn {
            previous_output: OutPoint::new(dlctix::bitcoin::Txid::from_byte_array([7; 32]), 0),
            ..Default::default()
        }],
        output: vec![hooks.funding_output().clone()],
    };
    let funding = OutPoint::new(commitment.compute_txid(), 0);
    let commitment = dlctix::bitcoin::Psbt::from_unsigned_tx(commitment).unwrap();
    coordinator_ark::KickoffHooks::before_forfeits(&hooks, funding, &commitment)
        .await
        .unwrap();
    payout::verify_completed_contract(
        &ContractCommitment {
            contract_parameters: pool.params.clone(),
            funding_outpoint: funding,
        },
        hooks.signed_contract().unwrap().all_signatures(),
    )
    .unwrap();
    {
        let load = pool.relay.load.lock().unwrap();
        assert!(load.most > 1 && load.most <= 3);
        assert_eq!(load.most_on_one, 1);
    }
    let original = hooks.signed_contract().unwrap().all_signatures().clone();
    pool.relay.reset_load_peaks();
    coordinator_ark::KickoffHooks::before_forfeits(&hooks, funding, &commitment)
        .await
        .unwrap();
    assert_eq!(hooks.signed_contract().unwrap().all_signatures(), &original);
    // Keygen liveness probes may still contact enclaves. The completed nonce
    // and partial rounds must come from the durable journal on this retry.
    assert!(pool.relay.load.lock().unwrap().most <= 1);
    pool.stop().await;
}

/// A run of [`keymeld_kicks_off_a_pool_on_mutinynet`], kept between its steps.
#[derive(serde::Serialize, serde::Deserialize)]
struct MutinynetRun {
    players: usize,
    escrow_sats: u64,
    created_at: u32,
    refund_at: u32,
    kickoff: Option<MutinynetKickoff>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MutinynetKickoff {
    batch_id: String,
    commitment_txid: String,
    funding: String,
    expiry_height: u32,
    /// Consensus hex of the contract's expiry transaction, signed by Keymeld.
    expiry_tx: String,
    seconds_in_batch: f64,
}

/// Keymeld signs a pool's kickoff on Arkade's Mutinynet server: every intent proof, the contract,
/// and every forfeit. The run is kept in `ARK_KEYMELD_STATE`, and each step is a new run:
///
/// 1. With no state, print each escrow's address. Fund each with `escrow_sats`, through `ark-swapd`.
/// 2. Once every escrow holds a VTXO, kick off the pool in the next batch.
/// 3. Once the tip reaches the contract's expiry, broadcast Keymeld's expiry transaction.
///
/// Set `ELECTRUM_URL` to your electrs instance indexing Mutinynet; there is no public fallback.
///
///     ELECTRUM_URL=tcp://127.0.0.1:50001 ARK_KEYMELD_STATE=run.json cargo test -p coordinator --lib keymeld_kicks_off -- --ignored --nocapture
#[tokio::test]
#[ignore = "needs Arkade's Mutinynet server, a configured electrs instance, and funded escrows"]
async fn keymeld_kicks_off_a_pool_on_mutinynet() {
    use coordinator_ark::testing::{keypair, xonly};
    use coordinator_ark::{
        fund_pool, ArkServer, DlcKickoff, EscrowInput, KeypairSigner, KickoffConfig, PoolFunding,
    };
    use electrum_client::ElectrumApi;

    const SERVER: &str = "https://mutinynet.arkade.sh";
    const EXPIRY_BLOCKS: u32 = 6;

    let path = std::path::PathBuf::from(
        std::env::var("ARK_KEYMELD_STATE").expect("ARK_KEYMELD_STATE names the run's state file"),
    );
    let save = |run: &MutinynetRun| {
        std::fs::write(&path, serde_json::to_string_pretty(run).unwrap()).unwrap()
    };
    let electrum_url = std::env::var("ELECTRUM_URL")
        .expect("ELECTRUM_URL names your electrs instance indexing Mutinynet");
    let electrum = electrum_client::Client::from_config(
        &electrum_url,
        electrum_client::ConfigBuilder::new()
            .timeout(Some(10))
            .retry(0)
            .build(),
    )
    .unwrap();
    assert_eq!(
        electrum.block_header(0).unwrap().block_hash(),
        bitcoin::blockdata::constants::genesis_block(bitcoin::Network::Signet).block_hash(),
        "ELECTRUM_URL must index the Signet network used by Mutinynet"
    );
    let tip = || u32::try_from(electrum.block_headers_subscribe().unwrap().height).unwrap();
    let server = ArkServer::connect(SERVER).await.unwrap();
    let mut run: MutinynetRun = if path.exists() {
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
    } else {
        let created_at = time::OffsetDateTime::now_utc().unix_timestamp() as u32;
        let run = MutinynetRun {
            players: 3,
            escrow_sats: 2_000,
            created_at,
            refund_at: created_at + 2 * 24 * 60 * 60,
            kickoff: None,
        };
        save(&run);
        run
    };
    let market_maker = keypair(18);
    let escrows: Vec<_> = (0..run.players)
        .map(|index| {
            let terms = server
                .escrow_terms(
                    xonly(&keypair(entry_secret(index)[0])),
                    xonly(&market_maker),
                    run.refund_at,
                    run.created_at,
                )
                .unwrap();
            server.entry_escrow(terms).unwrap()
        })
        .collect();

    if let Some(kickoff) = &run.kickoff {
        let tip = tip();
        if tip < kickoff.expiry_height {
            println!(
                "the expiry transaction is valid from height {}; the tip is {tip}",
                kickoff.expiry_height
            );
            return;
        }
        let txid = electrum
            .transaction_broadcast_raw(&hex::decode(&kickoff.expiry_tx).unwrap())
            .unwrap();
        println!("broadcast Keymeld's expiry transaction: {txid}");
        return;
    }

    let vtxos = server.escrow_vtxos(&escrows).await.unwrap();
    let mut inputs = Vec::new();
    for escrow in &escrows {
        let address = escrow.address(server.hrp()).unwrap().encode();
        let script = escrow.script_pubkey();
        match vtxos
            .iter()
            .find(|vtxo| vtxo.script == script && !vtxo.is_spent && !vtxo.is_swept)
        {
            Some(vtxo) => inputs.push(EscrowInput {
                escrow: escrow.clone(),
                outpoint: vtxo.outpoint,
                amount: vtxo.amount,
            }),
            None => println!("unfunded: {address} {}", run.escrow_sats),
        }
    }
    if inputs.len() < escrows.len() {
        return;
    }

    let total: Amount = inputs.iter().map(|input| input.amount).sum();
    let expiry_height = tip() + EXPIRY_BLOCKS;
    let mut params = pool_parameters(run.players);
    params.funding_value = total;
    params.event.expiry = Some(expiry_height);
    params.relative_locktime_block_delta = 2;
    let harness =
        PoolHarness::start_with(params.clone(), Consent::to_escrows(Some(&escrows))).await;
    harness
        .service
        .bind_payout_contract(
            &harness.session,
            &ContractCommitment {
                contract_parameters: params.clone(),
                funding_outpoint: OutPoint::null(),
            },
            &harness.policies,
        )
        .await
        .unwrap();
    let keymeld_pool = Arc::new(crate::domain::KeymeldArkPool::new_without_store(
        harness.service.clone(),
        harness.session.clone(),
        (0..run.players)
            .map(|index| {
                (
                    xonly(&keypair(entry_secret(index)[0])),
                    harness.players[index].clone(),
                )
            })
            .collect(),
    ));
    let hooks = DlcKickoff::new(params, Timed(keymeld_pool.clone())).unwrap();
    let pool = PoolFunding::new(
        inputs,
        hooks.funding_output().clone(),
        server.rules(),
        server.info().dust,
    )
    .unwrap();
    println!(
        "kicking off {} escrows worth {total}, expiry at height {expiry_height}",
        run.players
    );
    let started = std::time::Instant::now();
    let kickoff = fund_pool(
        server.client(),
        server.info(),
        &pool,
        &Timed(keymeld_pool.clone()),
        &KeypairSigner::new([market_maker]),
        &hooks,
        &KickoffConfig::for_server(server.info()),
    )
    .await
    .unwrap();
    let seconds_in_batch = started.elapsed().as_secs_f64();
    let contract = keymeld_pool
        .signed_contract()
        .expect("signed before the forfeits");
    assert_eq!(contract.dlc().funding_outpoint(), kickoff.funding);
    let expiry = contract.expiry_tx().expect("a signed expiry transaction");
    println!(
        "batch {} committed {} after {seconds_in_batch:.1}s",
        kickoff.batch_id, kickoff.commitment_txid
    );
    run.kickoff = Some(MutinynetKickoff {
        batch_id: kickoff.batch_id,
        commitment_txid: kickoff.commitment_txid.to_string(),
        funding: kickoff.funding.to_string(),
        expiry_height,
        expiry_tx: dlctix::bitcoin::consensus::encode::serialize_hex(&expiry),
        seconds_in_batch,
    });
    save(&run);
    harness.stop().await;
}

/// A competition that never kicked off must still return its players' buy-ins, and its pool has
/// no contract to bind that refund to. This drives one through real enclaves: the unbound
/// permission, the Coordinator verifier's own check of the player's Lightning Address, and both
/// transactions of the Arkade spend.
#[tokio::test]
async fn keymeld_signs_a_refund_for_a_pool_that_never_funded() {
    use coordinator_ark::testing::{keypair, mock_info, xonly};
    use coordinator_ark::{build_refund, escrow_terms, server_rules};
    use coordinator_ark_escrow::{EntryEscrow, RefundSwap, RelativeTimelock, SwapTerms};
    use coordinator_escrow::ark::{psbt_hex, ArkEscrowSpend, RefundPurpose};
    use coordinator_escrow_verifier::lnurl_transport::fixtures::{
        automatic_payout_tls_fixture, FIXTURE_METADATA,
    };
    use dlctix::bitcoin::hashes::sha256;

    const ESCROW_SATS: u64 = 100_100;
    const REFUND_FEE_SATS: u64 = 100;
    const REFUND_AT: u32 = 1_790_000_000;

    let info = mock_info(&keypair(7));
    let rules = server_rules(&info).unwrap();
    let market_maker = keypair(18);
    let entry_key = keypair(entry_secret(0)[0]);
    let escrow = EntryEscrow::new(
        escrow_terms(
            &rules,
            xonly(&entry_key),
            xonly(&market_maker),
            REFUND_AT,
            REFUND_AT - 86_400,
        )
        .unwrap(),
    )
    .unwrap();

    // The invoice the swap service pays, as the player's provider issues it: committed to that
    // provider's metadata, for the escrow less the fee the player capped.
    let preimage = [9u8; 32];
    let paid_sats = ESCROW_SATS - REFUND_FEE_SATS;
    let invoice = InvoiceBuilder::new(Currency::Regtest)
        .amount_milli_satoshis(paid_sats * 1000)
        .description_hash(sha256::Hash::from_byte_array(payout::sha256(
            FIXTURE_METADATA.as_bytes(),
        )))
        .payment_hash(sha256::Hash::from_byte_array(payout::sha256(&preimage)))
        .payment_secret(PaymentSecret([10; 32]))
        .duration_since_epoch(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap(),
        )
        .expiry_time(Duration::from_secs(600))
        .min_final_cltv_expiry_delta(18)
        .build_signed(|hash| {
            dlctix::bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(
                hash,
                &dlctix::bitcoin::secp256k1::SecretKey::from_slice(&[11; 32]).unwrap(),
            )
        })
        .unwrap()
        .to_string();

    let deadline = dlctix::bitcoin::absolute::LockTime::from_consensus(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32
            + 3_600,
    );
    let exit_delay = RelativeTimelock::Seconds(2048);
    let swap = RefundSwap::new(SwapTerms {
        player: xonly(&entry_key),
        swapper: xonly(&keypair(30)),
        server: rules.signer,
        payment_hash: payout::sha256(&preimage),
        deadline,
        exit_delay,
        unilateral_reclaim_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
    })
    .unwrap();

    // The provider is contacted once; later signatures use the persisted authorization:
    // the refund's two transactions, and later the intent of its batch.
    let (client, provider) = automatic_payout_tls_fixture(invoice.clone()).await;
    let consent = |lnurl, unfinished_keygen| Consent {
        escrows: Some(std::slice::from_ref(&escrow)),
        lightning_address: Some("alice+prize@wallet.example".into()),
        max_refund_fee_sats: REFUND_FEE_SATS,
        checkpoint_exit_script: hex::encode(info.checkpoint_tapscript.as_bytes()),
        lnurl,
        unfinished_keygen,
        registered: None,
        enclaves: 1,
    };
    let harness = PoolHarness::start_with(pool_parameters(1), consent(Some(client), false)).await;

    let refund = build_refund(
        &info,
        &escrow,
        OutPoint::new(dlctix::bitcoin::Txid::from_byte_array([3u8; 32]), 0),
        Amount::from_sat(ESCROW_SATS),
        &swap,
    )
    .unwrap();
    let spend = |purpose| ArkEscrowSpend::Refund {
        purpose,
        ark_psbt: psbt_hex(&refund.ark),
        checkpoint_psbt: psbt_hex(&refund.checkpoint),
        swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
    };
    assert_eq!(
        harness
            .service
            .request_ark_refund_invoice(&harness.session, harness.players[0].clone(), paid_sats,)
            .await
            .unwrap(),
        invoice
    );
    let sign = |purpose| {
        let harness = &harness;
        let invoice = invoice.clone();
        async move {
            harness
                .service
                .sign_ark_refund(
                    &harness.session,
                    harness.players[0].clone(),
                    spend(purpose),
                    invoice,
                    REFUND_FEE_SATS,
                )
                .await
        }
    };

    // The Ark transaction is signed first, before the server co-signs it; the checkpoint after.
    let ark = sign(RefundPurpose::ArkTransaction).await.unwrap();
    let checkpoint = sign(RefundPurpose::Checkpoint).await.unwrap();
    assert_ne!(ark, checkpoint, "each transaction signs its own digest");

    // Each signature is the player's entry key over the digest the verifier derived.
    let policy = coordinator_escrow::authorization::ArkEscrowPolicy {
        escrow_tap_tree: hex::encode(escrow.vtxo_script().encode_tap_tree()),
        max_fee_sats: 0,
        max_refund_fee_sats: REFUND_FEE_SATS,
        checkpoint_exit_script: hex::encode(info.checkpoint_tapscript.as_bytes()),
    };
    let secp = dlctix::bitcoin::secp256k1::Secp256k1::verification_only();
    for (purpose, signature) in [
        (RefundPurpose::ArkTransaction, ark),
        (RefundPurpose::Checkpoint, checkpoint),
    ] {
        let (_, spent) =
            coordinator_escrow::ark::refund_from(&escrow, &policy, &spend(purpose)).unwrap();
        secp.verify_schnorr(
            &dlctix::bitcoin::secp256k1::schnorr::Signature::from_slice(&signature).unwrap(),
            &dlctix::bitcoin::secp256k1::Message::from_digest(spent.digests[0].1),
            &xonly(&entry_key),
        )
        .expect("the player's entry key signed the refund");
    }

    // The same escrow, once its VTXO has expired: Arkade spends it only in a batch, so the
    // refund is an intent that receives the same swap there. Keymeld signs its proof under the
    // same permission, held to the same invoice, and the scripted arkd checks the signatures
    // from the proof alone before its batch pays the swap.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let arkd = coordinator_ark::testing::MockArkd::offchain(&info);
    let expired = coordinator_ark::EscrowInput {
        escrow: escrow.clone(),
        outpoint: OutPoint::new(dlctix::bitcoin::Txid::from_byte_array([3u8; 32]), 0),
        amount: Amount::from_sat(ESCROW_SATS),
    };
    let address = escrow
        .address(coordinator_ark::address_hrp(info.network))
        .unwrap()
        .encode();
    arkd.add_vtxo(
        &address,
        expired.outpoint,
        expired.amount,
        now - 7 * 86_400,
        false,
    );
    arkd.expire_vtxo(expired.outpoint, now - 60, true);
    let signer = crate::domain::KeymeldRecovery {
        keymeld: harness.service.as_ref(),
        session: &harness.session,
        user: harness.players[0].clone(),
        swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        invoice: invoice.clone(),
        fee_sats: REFUND_FEE_SATS,
    };
    let recovery = coordinator_ark::recover_escrow(
        &arkd,
        &info,
        &expired,
        &swap,
        &signer,
        &coordinator_ark::KeypairSigner::new([market_maker]),
        &coordinator_ark::KickoffConfig::for_server(&info),
    )
    .await
    .expect("Keymeld signs the intent that recovers an expired escrow into its swap");
    provider.await.unwrap();
    assert_recovered_swap(
        &arkd,
        expired.outpoint,
        recovery.swap_vtxo,
        &swap.script_pubkey(),
        Amount::from_sat(ESCROW_SATS),
    );

    // A competition cancelled before its pool filled never completed keygen, and its escrows
    // must still be refundable.
    let (client, second_provider) = automatic_payout_tls_fixture(invoice.clone()).await;
    let unfinished = PoolHarness::start_with(pool_parameters(1), consent(Some(client), true)).await;
    assert_eq!(
        unfinished
            .service
            .request_ark_refund_invoice(
                &unfinished.session,
                unfinished.players[0].clone(),
                paid_sats,
            )
            .await
            .unwrap(),
        invoice
    );
    let refunded = unfinished
        .service
        .sign_ark_refund(
            &unfinished.session,
            unfinished.players[0].clone(),
            spend(RefundPurpose::ArkTransaction),
            invoice.clone(),
            REFUND_FEE_SATS,
        )
        .await;
    second_provider.await.unwrap();
    refunded.expect("a pool that never completed keygen still refunds");
}

/// A competition that expires before its pool fills registered only the players who entered,
/// and Keymeld must still sign each of their refunds: it registers the partial roster, and signs
/// with each player's own entry key. The roster is then fixed.
#[tokio::test]
async fn keymeld_signs_a_refund_for_a_pool_that_never_filled() {
    use coordinator_ark::testing::{keypair, mock_info, xonly};
    use coordinator_ark::{build_refund, escrow_terms, server_rules};
    use coordinator_ark_escrow::{EntryEscrow, RefundSwap, RelativeTimelock, SwapTerms};
    use coordinator_escrow::ark::{psbt_hex, ArkEscrowSpend, RefundPurpose};
    use coordinator_escrow_verifier::lnurl_transport::fixtures::{
        automatic_payout_tls_fixture, FIXTURE_METADATA,
    };
    use dlctix::bitcoin::hashes::sha256;

    const ESCROW_SATS: u64 = 100_100;
    const REFUND_FEE_SATS: u64 = 100;
    const REFUND_AT: u32 = 1_790_000_000;

    let info = mock_info(&keypair(7));
    let rules = server_rules(&info).unwrap();
    let market_maker = keypair(18);
    let escrows: Vec<EntryEscrow> = (0..2)
        .map(|index| {
            EntryEscrow::new(
                escrow_terms(
                    &rules,
                    xonly(&keypair(entry_secret(index)[0])),
                    xonly(&market_maker),
                    REFUND_AT,
                    REFUND_AT - 86_400,
                )
                .unwrap(),
            )
            .unwrap()
        })
        .collect();

    let preimage = [9u8; 32];
    let invoice = InvoiceBuilder::new(Currency::Regtest)
        .amount_milli_satoshis((ESCROW_SATS - REFUND_FEE_SATS) * 1000)
        .description_hash(sha256::Hash::from_byte_array(payout::sha256(
            FIXTURE_METADATA.as_bytes(),
        )))
        .payment_hash(sha256::Hash::from_byte_array(payout::sha256(&preimage)))
        .payment_secret(PaymentSecret([10; 32]))
        .duration_since_epoch(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap(),
        )
        .expiry_time(Duration::from_secs(600))
        .min_final_cltv_expiry_delta(18)
        .build_signed(|hash| {
            dlctix::bitcoin::secp256k1::Secp256k1::new().sign_ecdsa_recoverable(
                hash,
                &dlctix::bitcoin::secp256k1::SecretKey::from_slice(&[11; 32]).unwrap(),
            )
        })
        .unwrap()
        .to_string();
    let deadline = dlctix::bitcoin::absolute::LockTime::from_consensus(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32
            + 3_600,
    );
    let swap = RefundSwap::new(SwapTerms {
        player: xonly(&keypair(entry_secret(0)[0])),
        swapper: xonly(&keypair(30)),
        server: rules.signer,
        payment_hash: payout::sha256(&preimage),
        deadline,
        exit_delay: RelativeTimelock::Seconds(2048),
        unilateral_reclaim_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
    })
    .unwrap();

    // Two tickets, one entry: only its player registered before the competition expired.
    // The invoice is authenticated before either transaction is signed.
    let (client, provider) = automatic_payout_tls_fixture(invoice.clone()).await;
    let harness = PoolHarness::start_with(
        pool_parameters(2),
        Consent {
            escrows: Some(&escrows),
            lightning_address: Some("alice+prize@wallet.example".into()),
            max_refund_fee_sats: REFUND_FEE_SATS,
            checkpoint_exit_script: hex::encode(info.checkpoint_tapscript.as_bytes()),
            lnurl: Some(client),
            unfinished_keygen: true,
            registered: Some(1),
            enclaves: 1,
        },
    )
    .await;
    let refund = build_refund(
        &info,
        &escrows[0],
        OutPoint::new(dlctix::bitcoin::Txid::from_byte_array([3u8; 32]), 0),
        Amount::from_sat(ESCROW_SATS),
        &swap,
    )
    .unwrap();
    let spend = |purpose| ArkEscrowSpend::Refund {
        purpose,
        ark_psbt: psbt_hex(&refund.ark),
        checkpoint_psbt: psbt_hex(&refund.checkpoint),
        swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
    };
    assert_eq!(
        harness
            .service
            .request_ark_refund_invoice(
                &harness.session,
                harness.players[0].clone(),
                ESCROW_SATS - REFUND_FEE_SATS,
            )
            .await
            .unwrap(),
        invoice
    );
    let sign = |player: usize, purpose| {
        let harness = &harness;
        let invoice = invoice.clone();
        async move {
            harness
                .service
                .sign_ark_refund(
                    &harness.session,
                    harness.players[player].clone(),
                    spend(purpose),
                    invoice,
                    REFUND_FEE_SATS,
                )
                .await
        }
    };

    // The first signature registers the partial roster; the second only replays it.
    let ark = sign(0, RefundPurpose::ArkTransaction)
        .await
        .expect("a pool that never filled still refunds the players who entered");
    let checkpoint = sign(0, RefundPurpose::Checkpoint).await.unwrap();
    provider.await.unwrap();
    let policy = coordinator_escrow::authorization::ArkEscrowPolicy {
        escrow_tap_tree: hex::encode(escrows[0].vtxo_script().encode_tap_tree()),
        max_fee_sats: 0,
        max_refund_fee_sats: REFUND_FEE_SATS,
        checkpoint_exit_script: hex::encode(info.checkpoint_tapscript.as_bytes()),
    };
    let secp = dlctix::bitcoin::secp256k1::Secp256k1::verification_only();
    for (purpose, signature) in [
        (RefundPurpose::ArkTransaction, ark),
        (RefundPurpose::Checkpoint, checkpoint),
    ] {
        let (_, spent) =
            coordinator_escrow::ark::refund_from(&escrows[0], &policy, &spend(purpose)).unwrap();
        secp.verify_schnorr(
            &dlctix::bitcoin::secp256k1::schnorr::Signature::from_slice(&signature).unwrap(),
            &dlctix::bitcoin::secp256k1::Message::from_digest(spent.digests[0].1),
            &xonly(&keypair(entry_secret(0)[0])),
        )
        .expect("the player's own entry key signed the refund");
    }

    // Keymeld has the roster now, so the player who never entered cannot join it, and has
    // nothing for Keymeld to sign with.
    let (late, registration) = &harness.unregistered[0];
    assert!(matches!(
        harness
            .service
            .register_participant(&harness.session, late.clone(), registration)
            .await,
        Err(KeymeldError::RosterFixed(_))
    ));
    assert!(sign(1, RefundPurpose::ArkTransaction).await.is_err());
    harness.stop().await;
}

/// A player's key deposit for a queued competition: sealed to the enclave under the deposit
/// scope, before any session exists, as the player's browser seals it.
fn deposit(
    assignment: &coordinator_core::RegistrationAssignment,
    secret: [u8; 32],
) -> ParticipantRegistrationData {
    let credentials = UserCredentials::from_private_key(&secret).unwrap();
    let context = RegistrationContext {
        keygen_session_id: SessionId::new(&assignment.session_id),
        manifest_hash: assignment.manifest_hash.clone(),
        user_id: UserId::from(assignment.user_id),
        enclave_id: EnclaveId::new(assignment.enclave_id),
        enclave_key_epoch: assignment.enclave_key_epoch,
        public_key: credentials.public_key_bytes(),
        auth_pubkey: credentials
            .derive_session_auth_pubkey(&assignment.session_id)
            .unwrap(),
        require_signing_approval: false,
    };
    ParticipantRegistrationData {
        encrypted_private_key: credentials
            .prepare_deposit_registration(context.clone(), &assignment.enclave_public_key)
            .unwrap(),
        public_key: hex::encode(&context.public_key),
        auth_pubkey: hex::encode(&context.auth_pubkey),
        context,
        payout_policy: None,
        escrow_policy: None,
    }
}

#[tokio::test]
async fn key_deposits_are_checked_alone_and_registered_into_a_pool_session() {
    let relay_state = Relay {
        operator: Arc::new(Mutex::new(operator())),
        requests: Default::default(),
        responses: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/api/v1/confidential", post(relay))
        .route("/api/v1/enclaves/1/public-key", get(public_key))
        .route("/api/v1/enclaves", get(enclaves))
        .with_state(relay_state.clone())
        .layer(tower_http::decompression::RequestDecompressionLayer::new());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let directory = tempfile::tempdir().unwrap();
    let db = DBConnection::new(
        directory.path().to_str().unwrap(),
        "confidential-deposits",
        DatabasePoolConfig::default(),
        DatabaseType::Competitions,
    )
    .await
    .unwrap();
    let maker = Uuid::now_v7();
    let settings = KeymeldSettings {
        enabled: true,
        dangerous_trust_unattested_enclaves: true,
        gateway_url: url,
        initial_polling_delay_ms: 1,
        max_polling_delay_ms: 10,
        ..Default::default()
    };
    let service = create_keymeld_service(settings, maker, &[18; 32], db).unwrap();

    // The queued competition's deposit scope: its id and the digest of its terms.
    let queue = Uuid::now_v7();
    let scope_id = SessionId::from(queue);
    let digest = [9; 32];
    let scope = |evidence: &[u8]| DepositScopeRequest {
        deposit_session_id: scope_id.clone(),
        deposit_digest: digest,
        evidence: evidence.to_vec(),
    };
    let players: Vec<UserId> = (0..2).map(|_| UserId::new_v7()).collect();
    let mut deposits = Vec::new();
    for (index, player) in players.iter().enumerate() {
        let assignment = service
            .deposit_assignment(scope_id.clone(), digest, player.clone())
            .await
            .unwrap();
        assert_eq!(assignment.session_id, scope_id.to_string());
        assert_eq!(assignment.manifest_hash, digest.to_vec());
        let data = deposit(&assignment, entry_secret(index));
        // The enclave checks each deposit on its own before its ticket is paid.
        service
            .validate_deposit(scope(b"refund"), player.clone(), &data)
            .await
            .unwrap();
        deposits.push((player.clone(), data));
    }
    // A registration sealed for a session, not as a deposit, is refused.
    let mut sealed_for_session = deposits[0].1.clone();
    sealed_for_session.encrypted_private_key = UserCredentials::from_private_key(&entry_secret(0))
        .unwrap()
        .prepare_registration(
            sealed_for_session.context.clone(),
            &hex::encode(relay_state.operator.lock().unwrap().get_public_key()),
        )
        .unwrap();
    assert!(service
        .validate_deposit(scope(b"refund"), players[0].clone(), &sealed_for_session)
        .await
        .is_err());
    // A deposit under other terms is refused.
    let mut other_terms = scope(b"refund");
    other_terms.deposit_digest = [8; 32];
    assert!(service
        .validate_deposit(other_terms, players[0].clone(), &deposits[0].1)
        .await
        .is_err());

    // At kickoff the pool's session registers the same deposits and runs keygen.
    let pool = Uuid::now_v7();
    let members: Vec<(UserId, EnclaveId)> = deposits
        .iter()
        .map(|(player, data)| (player.clone(), data.context.enclave_id))
        .collect();
    let subsets = crate::domain::compute_dlc_subset_definitions(UserId::from(maker), &players, 1);
    let session = service
        .init_deposit_session(pool, scope(b"pool"), members.clone(), subsets.clone())
        .await
        .unwrap();
    assert_eq!(session.session_id, SessionId::from(pool));
    assert_eq!(
        session.registration_scope().unwrap(),
        (scope_id.clone(), digest.to_vec())
    );
    // A retry gets the same session; one that changes its members does not.
    let again = service
        .init_deposit_session(pool, scope(b"pool"), members.clone(), subsets.clone())
        .await
        .unwrap();
    assert_eq!(
        again.authorization_manifest.digest().unwrap(),
        session.authorization_manifest.digest().unwrap()
    );
    assert!(service
        .init_deposit_session(pool, scope(b"pool"), members[..1].to_vec(), subsets.clone())
        .await
        .is_err());
    for (player, data) in &deposits {
        service
            .register_participant(&session, player.clone(), data)
            .await
            .unwrap();
    }
    assert!(
        service
            .get_keygen_status(&session)
            .await
            .unwrap()
            .is_completed
    );
    let roster = service.wait_for_keygen_completion(&session).await.unwrap();
    roster
        .verify_registrations(&session.authorization_manifest)
        .unwrap();
    assert_eq!(roster.roster.participants.len(), 3);
    server.abort();
}

fn assert_recovered_swap(
    arkd: &coordinator_ark::testing::MockArkd,
    expired: OutPoint,
    swap: OutPoint,
    expected_script: &dlctix::bitcoin::ScriptBuf,
    expected_amount: Amount,
) {
    let state = arkd.state.lock().unwrap();
    assert_eq!(state.recovered, vec![(expired, swap)]);
    let paid = state
        .vtxos
        .iter()
        .find(|vtxo| vtxo.outpoint == swap)
        .unwrap();
    assert_eq!(&paid.script, expected_script);
    assert_eq!(paid.amount, expected_amount);
}

/// Real encrypted transport, three enclave operators, all contract and forfeit
/// signatures verified. The scripted Arkade server does not spend real funds.
///
/// Run with `cargo test -p coordinator --lib --release --features e2e-testing
/// twenty_player_two_place_arkade_kickoff_benchmark -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "20-player, two-place kickoff timing; run optimized"]
async fn twenty_player_two_place_arkade_kickoff_benchmark() {
    let _ = env_logger::builder()
        .is_test(true)
        .filter_level(log::LevelFilter::Off)
        .filter_module(
            "coordinator::infra::keymeld::confidential_service",
            log::LevelFilter::Info,
        )
        .try_init();
    let mut params = pool_parameters(20);
    params
        .outcome_payouts
        .retain(|outcome, _| *outcome == Outcome::Expiry);
    params.event.locking_points.clear();
    params.outcome_bound_splits = true;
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
                BTreeMap::from([(winner, 70), (runner_up, 30)]),
            );
        }
    }
    let pool = ArkadePool::start_with(params, 3).await;
    let signer = Watched::new(pool.keymeld.clone(), pool.harness.relay.clone(), None);
    for batch_nonce in 0..2 {
        let started = std::time::Instant::now();
        let (kickoff, forfeits) = pool.kick_off(&signer, batch_nonce).await;
        let kickoff = kickoff.unwrap();
        let duration = started.elapsed();
        assert_eq!(forfeits.len(), 20);
        let signed = pool.keymeld.signed_contract().unwrap();
        assert_eq!(signed.dlc().funding_outpoint(), kickoff.funding);
        assert!(signed.expiry_tx().is_some());
        println!(
            "20 players / 2 places / 3 enclaves, attempt {batch_nonce}: full mock kickoff {:.3}s",
            duration.as_secs_f64()
        );
    }
    pool.harness.stop().await;
}
