//! Fault-injection tests for `fund_pool`, `recover_escrow`, and `RemoteIndexerBudget`.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ark_core::intent::Intent;
use ark_core::server::{
    BatchFailed, BatchTreeEventType, NoncePks, PartialSigTree, StreamEvent, TreeTxEvent,
    VirtualTxOutPoint,
};
use ark_core::TxGraphChunk;
use ark_grpc::{VtxoRequestBudget, VtxoRequestPriority};
use async_trait::async_trait;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::PublicKey;
use bitcoin::{Psbt, Txid};
use coordinator_ark::indexer_budget::RemoteIndexerBudget;
use coordinator_ark::{
    address_hrp, fund_pool, recover_escrow, ArkTransport, Error, EscrowInput, EventStream,
    KeypairSigner, KickoffConfig, OffchainSubmission, SubscriptionStream,
};
use coordinator_ark_escrow::{RefundSwap, RelativeTimelock, SwapTerms};
use futures::stream::{self, StreamExt};

use common::*;

#[derive(Clone, Copy)]
enum FaultMode {
    StreamEofAfterBatchStarted,
    TimeoutAfterBatchStarted,
    BatchFailedBeforeForfeits,
    BatchFailedAfterForfeits,
    MismatchedFinalizedTxid,
    ExcessConnectorChunks,
    ExcessVtxoTreeChunks,
    TamperedTreeOutputScript,
}

struct FaultArkd {
    inner: Arc<MockArkd>,
    mode: FaultMode,
    nonces_submitted: AtomicUsize,
}

impl FaultArkd {
    fn new(inner: Arc<MockArkd>, mode: FaultMode) -> Self {
        Self {
            inner,
            mode,
            nonces_submitted: AtomicUsize::new(0),
        }
    }

    fn nonces_submitted(&self) -> usize {
        self.nonces_submitted.load(Ordering::SeqCst)
    }
}

struct StreamState<'a> {
    inner: EventStream<'a>,
    mode: FaultMode,
    pending: VecDeque<Result<StreamEvent, Error>>,
    terminate_next: bool,
    stall_next: bool,
}

#[async_trait]
impl ArkTransport for FaultArkd {
    async fn register_intent(&self, intent: Intent) -> Result<String, Error> {
        self.inner.register_intent(intent).await
    }

    async fn delete_intent(&self, proof: Intent) -> Result<(), Error> {
        self.inner.delete_intent(proof).await
    }

    async fn confirm_registration(&self, intent_id: String) -> Result<(), Error> {
        self.inner.confirm_registration(intent_id).await
    }

    async fn event_stream(&self, topics: Vec<String>) -> Result<EventStream<'_>, Error> {
        let inner = self.inner.event_stream(topics).await?;
        let state = StreamState {
            inner,
            mode: self.mode,
            pending: VecDeque::new(),
            terminate_next: false,
            stall_next: false,
        };
        let s = stream::unfold(state, |mut st| async move {
            loop {
                if let Some(item) = st.pending.pop_front() {
                    return Some((item, st));
                }
                if st.terminate_next {
                    return None;
                }
                if st.stall_next {
                    futures::future::pending::<()>().await;
                }
                let next = st.inner.next().await?;
                match next {
                    Err(e) => return Some((Err(e), st)),
                    Ok(ev) => match (st.mode, ev) {
                        (FaultMode::StreamEofAfterBatchStarted, StreamEvent::BatchStarted(b))
                            if b.id == BATCH =>
                        {
                            st.terminate_next = true;
                            return Some((Ok(StreamEvent::BatchStarted(b)), st));
                        }
                        (FaultMode::TimeoutAfterBatchStarted, StreamEvent::BatchStarted(b))
                            if b.id == BATCH =>
                        {
                            st.stall_next = true;
                            return Some((Ok(StreamEvent::BatchStarted(b)), st));
                        }
                        (
                            FaultMode::BatchFailedBeforeForfeits,
                            StreamEvent::BatchFinalization(b),
                        ) if b.id == BATCH => {
                            return Some((
                                Ok(StreamEvent::BatchFailed(BatchFailed {
                                    id: b.id,
                                    reason: "injected failure before forfeits".into(),
                                })),
                                st,
                            ));
                        }
                        (FaultMode::BatchFailedAfterForfeits, StreamEvent::BatchFinalized(b))
                            if b.id == BATCH =>
                        {
                            return Some((
                                Ok(StreamEvent::BatchFailed(BatchFailed {
                                    id: b.id,
                                    reason: "injected failure after forfeits".into(),
                                })),
                                st,
                            ));
                        }
                        (
                            FaultMode::MismatchedFinalizedTxid,
                            StreamEvent::BatchFinalized(mut b),
                        ) if b.id == BATCH => {
                            b.commitment_txid = Txid::from_byte_array([0xee; 32]);
                            return Some((Ok(StreamEvent::BatchFinalized(b)), st));
                        }
                        (FaultMode::ExcessConnectorChunks, StreamEvent::TreeTx(t))
                            if t.id == BATCH
                                && matches!(
                                    t.batch_tree_event_type,
                                    BatchTreeEventType::Connector
                                ) =>
                        {
                            let id = t.id;
                            let chunk_txid = t.tx_graph_chunk.txid;
                            let chunk_tx = t.tx_graph_chunk.tx;
                            for _ in 0..4_097 {
                                st.pending.push_back(Ok(StreamEvent::TreeTx(TreeTxEvent {
                                    id: id.clone(),
                                    topic: Vec::new(),
                                    batch_tree_event_type: BatchTreeEventType::Connector,
                                    tx_graph_chunk: TxGraphChunk {
                                        txid: chunk_txid,
                                        tx: chunk_tx.clone(),
                                        children: HashMap::new(),
                                    },
                                })));
                            }
                            continue;
                        }
                        (FaultMode::ExcessVtxoTreeChunks, StreamEvent::TreeTx(t))
                            if t.id == BATCH
                                && matches!(t.batch_tree_event_type, BatchTreeEventType::Vtxo) =>
                        {
                            let id = t.id;
                            let chunk_txid = t.tx_graph_chunk.txid;
                            let chunk_tx = t.tx_graph_chunk.tx;
                            for _ in 0..4_097 {
                                st.pending.push_back(Ok(StreamEvent::TreeTx(TreeTxEvent {
                                    id: id.clone(),
                                    topic: Vec::new(),
                                    batch_tree_event_type: BatchTreeEventType::Vtxo,
                                    tx_graph_chunk: TxGraphChunk {
                                        txid: chunk_txid,
                                        tx: chunk_tx.clone(),
                                        children: HashMap::new(),
                                    },
                                })));
                            }
                            continue;
                        }
                        (
                            FaultMode::TamperedTreeOutputScript,
                            StreamEvent::TreeSigningStarted(mut s),
                        ) if s.id == BATCH => {
                            s.unsigned_commitment_tx.unsigned_tx.output[0].script_pubkey = p2tr(99);
                            return Some((Ok(StreamEvent::TreeSigningStarted(s)), st));
                        }
                        (_, other) => return Some((Ok(other), st)),
                    },
                }
            }
        });
        Ok(s.boxed())
    }

    async fn submit_forfeits(&self, forfeits: Vec<Psbt>) -> Result<(), Error> {
        self.inner.submit_forfeits(forfeits).await
    }

    async fn submit_tree_nonces(
        &self,
        batch_id: &str,
        cosigner: PublicKey,
        nonces: NoncePks,
    ) -> Result<(), Error> {
        self.nonces_submitted.fetch_add(1, Ordering::SeqCst);
        self.inner
            .submit_tree_nonces(batch_id, cosigner, nonces)
            .await
    }

    async fn submit_tree_signatures(
        &self,
        batch_id: &str,
        cosigner: PublicKey,
        signatures: PartialSigTree,
    ) -> Result<(), Error> {
        self.inner
            .submit_tree_signatures(batch_id, cosigner, signatures)
            .await
    }

    async fn submit_offchain(
        &self,
        ark_tx: Psbt,
        checkpoints: Vec<Psbt>,
    ) -> Result<OffchainSubmission, Error> {
        self.inner.submit_offchain(ark_tx, checkpoints).await
    }

    async fn finalize_offchain(&self, ark_txid: Txid, checkpoints: Vec<Psbt>) -> Result<(), Error> {
        self.inner.finalize_offchain(ark_txid, checkpoints).await
    }

    async fn vtxos(&self, addresses: Vec<String>) -> Result<Vec<VirtualTxOutPoint>, Error> {
        self.inner.vtxos(addresses).await
    }

    async fn subscribe_scripts(
        &self,
        scripts: Vec<String>,
        subscription: Option<String>,
    ) -> Result<String, Error> {
        self.inner.subscribe_scripts(scripts, subscription).await
    }

    async fn unsubscribe_scripts(
        &self,
        subscription: &str,
        scripts: Vec<String>,
    ) -> Result<(), Error> {
        self.inner.unsubscribe_scripts(subscription, scripts).await
    }

    async fn subscription_events(&self, subscription: &str) -> Result<SubscriptionStream, Error> {
        self.inner.subscription_events(subscription).await
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn recovery_swap(fixture: &Fixture) -> RefundSwap {
    let deadline = bitcoin::absolute::LockTime::from_consensus(now_secs() as u32 + 3_600);
    let exit_delay = RelativeTimelock::Seconds(2048);
    RefundSwap::new(SwapTerms {
        player: xonly(&fixture.players[0]),
        swapper: xonly(&keypair(30)),
        server: fixture.rules.signer,
        payment_hash: [5u8; 32],
        deadline,
        exit_delay,
        unilateral_reclaim_delay: SwapTerms::unilateral_reclaim_delay_for(
            deadline,
            exit_delay,
            now_secs() as u32,
        )
        .unwrap(),
    })
    .unwrap()
}

fn swept_recovery_setup(fixture: &Fixture) -> (Arc<MockArkd>, EscrowInput, KeypairSigner) {
    let input = fixture.pool.inputs()[0].clone();
    let arkd = Arc::new(MockArkd::offchain(&fixture.info));
    let address = input
        .escrow
        .address(address_hrp(fixture.info.network))
        .unwrap()
        .encode();
    let created_at = now_secs() as i64 - 7 * 24 * 60 * 60;
    arkd.add_vtxo(&address, input.outpoint, input.amount, created_at, false);
    arkd.expire_vtxo(input.outpoint, now_secs() as i64 - 60, true);
    let player = KeypairSigner::new([fixture.players[0]]);
    (arkd, input, player)
}

#[tokio::test]
async fn fund_pool_stream_eof_fails_with_protocol_and_cleans_up() {
    let fixture = Fixture::new();
    let inner = Arc::new(MockArkd::new(
        &fixture.pool,
        &fixture.info,
        Commitment::PaysThePool,
    ));
    let transport = FaultArkd::new(inner.clone(), FaultMode::StreamEofAfterBatchStarted);
    let hooks = Hooks::new(&inner, false);

    let err = fund_pool(
        &transport,
        &fixture.info,
        &fixture.pool,
        &fixture.player_signer(),
        &fixture.coordinator_signer(),
        &hooks,
        &Fixture::config(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains("event stream ended")),
        "{err:?}"
    );
    assert!(hooks.calls.lock().unwrap().is_empty());
    assert!(inner.forfeits().is_empty());
    assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
}

#[tokio::test]
async fn fund_pool_timeout_after_batch_started_fails_and_cleans_up() {
    let fixture = Fixture::new();
    let inner = Arc::new(MockArkd::new(
        &fixture.pool,
        &fixture.info,
        Commitment::PaysThePool,
    ));
    let transport = FaultArkd::new(inner.clone(), FaultMode::TimeoutAfterBatchStarted);
    let hooks = Hooks::new(&inner, false);

    let err = fund_pool(
        &transport,
        &fixture.info,
        &fixture.pool,
        &fixture.player_signer(),
        &fixture.coordinator_signer(),
        &hooks,
        &KickoffConfig {
            intent_lifetime: Duration::from_secs(120),
            timeout: Duration::from_millis(120),
        },
    )
    .await
    .unwrap_err();

    assert!(
        matches!(err, Error::Timeout(stage) if stage.contains("commitment transaction")),
        "{err:?}"
    );
    assert!(inner.forfeits().is_empty());
    assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
}

#[tokio::test]
async fn fund_pool_batch_failed_before_vs_after_forfeits() {
    // Before before_forfeits: nothing forfeited, hook never ran, cleanup delete_intent runs.
    {
        let fixture = Fixture::new();
        let inner = Arc::new(MockArkd::new(
            &fixture.pool,
            &fixture.info,
            Commitment::PaysThePool,
        ));
        let transport = FaultArkd::new(inner.clone(), FaultMode::BatchFailedBeforeForfeits);
        let hooks = Hooks::new(&inner, false);

        let err = fund_pool(
            &transport,
            &fixture.info,
            &fixture.pool,
            &fixture.player_signer(),
            &fixture.coordinator_signer(),
            &hooks,
            &Fixture::config(),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(&err, Error::BatchFailed { id, .. } if id == BATCH),
            "{err:?}"
        );
        assert!(hooks.calls.lock().unwrap().is_empty());
        assert!(inner.forfeits().is_empty());
        assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
    }

    // After before_forfeits & forfeits submitted: cleanup delete_intent is NOT called.
    {
        let fixture = Fixture::new();
        let inner = Arc::new(MockArkd::new(
            &fixture.pool,
            &fixture.info,
            Commitment::PaysThePool,
        ));
        let transport = FaultArkd::new(inner.clone(), FaultMode::BatchFailedAfterForfeits);
        let hooks = Hooks::new(&inner, false);

        let err = fund_pool(
            &transport,
            &fixture.info,
            &fixture.pool,
            &fixture.player_signer(),
            &fixture.coordinator_signer(),
            &hooks,
            &Fixture::config(),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(&err, Error::BatchFailed { id, .. } if id == BATCH),
            "{err:?}"
        );
        assert_eq!(hooks.calls.lock().unwrap().len(), 1);
        assert_eq!(inner.forfeits().len(), 3);
        assert_eq!(
            inner.state.lock().unwrap().delete_proofs,
            1,
            "only the initial pre-registration cleanup runs once forfeits are submitted"
        );
    }
}

#[tokio::test]
async fn fund_pool_mismatched_finalized_commitment_txid_is_rejected() {
    let fixture = Fixture::new();
    let inner = Arc::new(MockArkd::new(
        &fixture.pool,
        &fixture.info,
        Commitment::PaysThePool,
    ));
    let transport = FaultArkd::new(inner.clone(), FaultMode::MismatchedFinalizedTxid);
    let hooks = Hooks::new(&inner, false);

    let err = fund_pool(
        &transport,
        &fixture.info,
        &fixture.pool,
        &fixture.player_signer(),
        &fixture.coordinator_signer(),
        &hooks,
        &Fixture::config(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains("finalized")),
        "{err:?}"
    );
}

#[tokio::test]
async fn fund_pool_before_forfeits_hook_error_triggers_delete_intent_cleanup() {
    let fixture = Fixture::new();
    let inner = Arc::new(MockArkd::new(
        &fixture.pool,
        &fixture.info,
        Commitment::PaysThePool,
    ));
    let hooks = Hooks::new(&inner, true);

    let err = fund_pool(
        inner.as_ref(),
        &fixture.info,
        &fixture.pool,
        &fixture.player_signer(),
        &fixture.coordinator_signer(),
        &hooks,
        &Fixture::config(),
    )
    .await
    .unwrap_err();

    assert!(matches!(err, Error::Hook(_)), "{err:?}");
    assert_eq!(hooks.calls.lock().unwrap().len(), 1);
    assert!(inner.forfeits().is_empty());
    assert_eq!(
        inner.state.lock().unwrap().delete_proofs,
        2,
        "pre-registration delete plus post-hook-error cleanup delete"
    );
}

#[tokio::test]
async fn fund_pool_rejects_connector_tree_exceeding_max_chunks() {
    let fixture = Fixture::new();
    let inner = Arc::new(MockArkd::new(
        &fixture.pool,
        &fixture.info,
        Commitment::PaysThePool,
    ));
    let transport = FaultArkd::new(inner.clone(), FaultMode::ExcessConnectorChunks);
    let hooks = Hooks::new(&inner, false);

    let err = fund_pool(
        &transport,
        &fixture.info,
        &fixture.pool,
        &fixture.player_signer(),
        &fixture.coordinator_signer(),
        &hooks,
        &Fixture::config(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains("exceeded limit")),
        "{err:?}"
    );
    assert!(hooks.calls.lock().unwrap().is_empty());
    assert!(inner.forfeits().is_empty());
    assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
}

#[tokio::test]
async fn recover_escrow_stream_eof_timeout_mismatched_txid_and_tree_faults() {
    let fixture = Fixture::new();
    let swap = recovery_swap(&fixture);

    // 1. Stream EOF
    {
        let (inner, input, player) = swept_recovery_setup(&fixture);
        let transport = FaultArkd::new(inner.clone(), FaultMode::StreamEofAfterBatchStarted);
        let err = recover_escrow(
            &transport,
            &fixture.info,
            &input,
            &swap,
            &player,
            &fixture.coordinator_signer(),
            &Fixture::config(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains("event stream ended")),
            "{err:?}"
        );
        assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
    }

    // 2. Timeout waiting for VTXO tree
    {
        let (inner, input, player) = swept_recovery_setup(&fixture);
        let transport = FaultArkd::new(inner.clone(), FaultMode::TimeoutAfterBatchStarted);
        let err = recover_escrow(
            &transport,
            &fixture.info,
            &input,
            &swap,
            &player,
            &fixture.coordinator_signer(),
            &KickoffConfig {
                intent_lifetime: Duration::from_secs(120),
                timeout: Duration::from_millis(120),
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, Error::Timeout(stage) if stage.contains("VTXO tree")),
            "{err:?}"
        );
        assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
    }

    // 3. Mismatched finalized commitment txid
    {
        let (inner, input, player) = swept_recovery_setup(&fixture);
        let transport = FaultArkd::new(inner, FaultMode::MismatchedFinalizedTxid);
        let err = recover_escrow(
            &transport,
            &fixture.info,
            &input,
            &swap,
            &player,
            &fixture.coordinator_signer(),
            &Fixture::config(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains("finalized")),
            "{err:?}"
        );
    }

    // 4. Excess VTXO tree chunks (> MAX_VTXO_TREE_CHUNKS)
    {
        let (inner, input, player) = swept_recovery_setup(&fixture);
        let transport = FaultArkd::new(inner.clone(), FaultMode::ExcessVtxoTreeChunks);
        let err = recover_escrow(
            &transport,
            &fixture.info,
            &input,
            &swap,
            &player,
            &fixture.coordinator_signer(),
            &Fixture::config(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains("exceeded limit")),
            "{err:?}"
        );
        assert_eq!(transport.nonces_submitted(), 0);
        assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
    }

    // 5. Tampered tree output script in commitment tx
    {
        let (inner, input, player) = swept_recovery_setup(&fixture);
        let transport = FaultArkd::new(inner.clone(), FaultMode::TamperedTreeOutputScript);
        let err = recover_escrow(
            &transport,
            &fixture.info,
            &input,
            &swap,
            &player,
            &fixture.coordinator_signer(),
            &Fixture::config(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &err,
                Error::Protocol(msg)
                    if msg.contains("does not spend from the commitment transaction")
                        || msg.contains("taproot commitment")
            ),
            "{err:?}"
        );
        assert_eq!(
            transport.nonces_submitted(),
            0,
            "must refuse to submit nonces when tree parent script is tampered"
        );
        assert_eq!(inner.state.lock().unwrap().delete_proofs, 2);
    }
}

#[tokio::test]
async fn remote_indexer_budget_stalled_response_times_out_and_fails_closed() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((_socket, _)) = listener.accept().await {
            // Keep socket open and never respond so client hits its request timeout.
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    let budget = RemoteIndexerBudget::with_timeout(
        &format!("http://{addr}"),
        "test-token",
        Duration::from_millis(150),
    )
    .unwrap();
    let err = budget
        .reserve(VtxoRequestPriority::Payment)
        .await
        .unwrap_err();
    assert_eq!(err.retry_after, Duration::from_secs(60));
    assert!(
        err.message.contains("unavailable"),
        "unexpected error message: {}",
        err.message
    );

    server.abort();
    let _ = server.await;
}
