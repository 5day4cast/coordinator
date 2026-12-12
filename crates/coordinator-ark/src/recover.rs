//! Recovery: one Arkade batch gives an expired escrow's value back, as the refund's swap.
//!
//! A VTXO lives until the batch it descends from expires. The server then sweeps its coins, and
//! refuses to spend it offchain (`VTXO_RECOVERABLE`), so [`crate::build_refund`] no longer
//! applies. The server still owes the value, and pays it out in a batch to an intent that proves
//! it owns the VTXO:
//!
//! 1. Register an intent. Its proof signs the escrow's refund leaf as the player, and its only
//!    output is the refund's swap, off chain, for the escrow's whole value.
//! 2. When a batch selects the intent, confirm it and collect the batch's VTXO tree.
//! 3. Check that the tree pays the swap, and that it spends from the batch's commitment
//!    transaction. Then cosign it: an intent that receives a VTXO lists a cosigner key, which
//!    signs every tree transaction on the way to that VTXO with the server.
//! 4. Return once the server finalizes the batch.
//!
//! Nothing is forfeited: the server already holds a swept VTXO's coins, so the recovery needs no
//! connector and no signature after the tree's. The cosigner key is made for the one batch and
//! dropped with it, like ark-client's: the tree's transactions are signed once and never again.
//!
//! Like a kickoff's, the intent holds the escrow in arkd's queue until a batch confirms it. So a
//! recovery first deletes any intent an earlier attempt left, and deletes its own if it fails
//! before the tree is signed. A batch that selected the intent has taken it out of the queue,
//! and arkd puts it back only if it was never confirmed: the next attempt's first step deletes
//! that one.
//!
//! Refusing to sign a tree, as one that does not pay the swap, fails the batch, and arkd then
//! bans the escrow's script for its ban duration, as it does for a missing forfeit.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ark_core::batch::{aggregate_nonces, generate_nonce_tree, sign_batch_tree_tx, NonceKps};
use ark_core::intent::{self, make_intent, Intent, IntentMessage};
use ark_core::server::{BatchTreeEventType, Info, NoncePks, PartialSigTree, StreamEvent};
use ark_core::TxGraph;
use bitcoin::hashes::{sha256, Hash};
use bitcoin::hex::DisplayHex;
use bitcoin::key::{Keypair, Secp256k1};
use bitcoin::relative::LockTime as RelativeLockTime;
use bitcoin::secp256k1::rand::rngs::OsRng;
use bitcoin::secp256k1::PublicKey;
use bitcoin::taproot::{LeafVersion, TaprootBuilder};
use bitcoin::{
    Amount, OutPoint, Psbt, ScriptBuf, Sequence, TapLeafHash, TxOut, Txid, XOnlyPublicKey,
};
use coordinator_ark_escrow::{EscrowPath, RefundSwap};
use futures::StreamExt;
use tokio::time::{timeout_at, Instant};

use crate::kickoff::unix_now;
use crate::signer::{collect_signatures, insert_signature};
use crate::{
    delete_escrow_intent, script_spend_sighash, ArkTransport, Error, EscrowInput, EscrowSigner,
    EventStream, KickoffConfig, SigningPurpose, SigningRequest,
};

/// An expired escrow, recovered into its refund's swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub intent_id: String,
    pub batch_id: String,
    pub commitment_txid: Txid,
    /// The swap's new VTXO, a leaf of the batch's VTXO tree.
    pub swap_vtxo: OutPoint,
}

/// Recover `input`, an escrow whose VTXO the server swept, into `swap` in the next batch that
/// selects it. See the module documentation for the steps.
///
/// `player` signs the intent proof over the escrow's refund leaf, which opens at its refund
/// locktime. `player` and `coordinator` sign the proofs that delete a leftover intent, over its
/// funding leaf, as for a kickoff. The server takes no fee from the swap: it receives the
/// escrow's whole value, which is what a refund's verifier signs for.
pub async fn recover_escrow<T: ArkTransport + ?Sized>(
    transport: &T,
    info: &Info,
    input: &EscrowInput,
    swap: &RefundSwap,
    player: &dyn EscrowSigner,
    coordinator: &dyn EscrowSigner,
    config: &KickoffConfig,
) -> Result<Recovery, Error> {
    recover_escrow_into(
        transport,
        info,
        input,
        swap.script_pubkey(),
        player,
        coordinator,
        config,
    )
    .await
}

/// [`recover_escrow`] into any VTXO script: the player's own Ark address, when the player
/// recovers an escrow without the coordinator. Leftover intents can then only be deleted if
/// `coordinator` still signs; the player's recovery goes ahead without that.
pub async fn recover_escrow_into<T: ArkTransport + ?Sized>(
    transport: &T,
    info: &Info,
    input: &EscrowInput,
    script_pubkey: ScriptBuf,
    player: &dyn EscrowSigner,
    coordinator: &dyn EscrowSigner,
    config: &KickoffConfig,
) -> Result<Recovery, Error> {
    let outpoint = input.outpoint;
    // An earlier attempt, interrupted before its batch, may have left its intent queued. arkd
    // would refuse this one for spending the same escrow. If it cannot be deleted, registering
    // says why.
    match delete_escrow_intent(transport, input, player, coordinator).await {
        Ok(true) => {
            log::warn!("deleted a batch intent an earlier attempt left on escrow {outpoint}")
        }
        Ok(false) => {}
        Err(error) => {
            log::warn!("cannot delete any batch intent left on escrow {outpoint}: {error}")
        }
    }
    let deadline = Instant::now() + config.timeout;
    let escrow = &input.escrow;
    let paid = TxOut {
        value: input.amount,
        script_pubkey,
    };
    let cosigner = Keypair::new(&Secp256k1::new(), &mut OsRng);

    let now = unix_now()?;
    let message = IntentMessage::Register {
        // None: the swap is paid as a VTXO.
        onchain_output_indexes: Vec::new(),
        valid_at: now,
        expire_at: now + config.intent_lifetime.as_secs(),
        own_cosigner_pks: vec![cosigner.public_key()],
    };
    let encoded = message.encode()?;
    let refund_leaf = (
        escrow.script(EscrowPath::Refund).clone(),
        escrow.control_block(EscrowPath::Refund),
    );
    let vtxo_input = intent::Input::new(
        outpoint,
        // The refund leaf checks its locktime, which a final sequence would disable.
        Sequence::ENABLE_LOCKTIME_NO_RBF,
        Some(escrow.terms().refund_locktime),
        TxOut {
            value: input.amount,
            script_pubkey: escrow.script_pubkey(),
        },
        escrow.vtxo_script().scripts().to_vec(),
        refund_leaf,
        false,
        true,
        Vec::new(),
    );
    let mut intent = make_intent(
        |_, _| Ok(Vec::new()),
        |_, _| Err(ark_core::Error::ad_hoc("an escrow has no on-chain inputs")),
        vec![vtxo_input],
        vec![intent::Output::Offchain(paid.clone())],
        message,
    )?;
    sign_refund_intent(&mut intent, input, encoded, player, coordinator).await?;

    // The batch's events for this intent come by the VTXO it spends and by its cosigner key.
    let topics = vec![
        outpoint.to_string(),
        cosigner.public_key().serialize().to_lower_hex_string(),
    ];
    // Subscribe before registering, so the batch that selects the intent cannot be missed.
    let mut events = transport.event_stream(topics).await?;
    let intent_id = transport.register_intent(intent).await?;
    log::info!("registered intent {intent_id} to recover escrow {outpoint}");

    let mut signed = false;
    let result = run_batch(
        transport,
        info,
        &paid,
        &cosigner,
        &mut events,
        deadline,
        intent_id.clone(),
        &mut signed,
    )
    .await;
    // Until the tree is signed the batch cannot finish, and the intent would hold the escrow in
    // arkd's queue. If a batch has selected it, it is out of the queue and this deletes nothing.
    if let Err(error) = &result {
        if !signed {
            if let Err(delete) = delete_escrow_intent(transport, input, player, coordinator).await {
                log::warn!(
                    "intent {intent_id} may still hold escrow {outpoint}, since deleting it \
                     failed ({delete}) after its recovery failed: {error}"
                );
            }
        }
    }
    result
}

/// Sign both inputs of a refund's intent proof, as the player, through the escrow's refund leaf.
///
/// As in BIP322, input 0 spends a message-only output locked like the escrow, and input 1 the
/// escrow. The server adds its own signature.
async fn sign_refund_intent(
    intent: &mut Intent,
    input: &EscrowInput,
    message: String,
    player: &dyn EscrowSigner,
    coordinator: &dyn EscrowSigner,
) -> Result<(), Error> {
    let psbt = Arc::new(intent.proof.clone());
    if psbt.inputs.len() != 2 {
        return Err(Error::Protocol(
            "the intent proof has the wrong inputs".into(),
        ));
    }
    let escrow = &input.escrow;
    let leaf_hash =
        TapLeafHash::from_script(escrow.script(EscrowPath::Refund), LeafVersion::TapScript);
    let requests = (0..psbt.inputs.len())
        .map(|input_index| {
            Ok(SigningRequest {
                purpose: SigningPurpose::RefundIntent {
                    message: message.clone(),
                },
                escrow: input.outpoint,
                key: escrow.terms().player,
                psbt: psbt.clone(),
                input_index,
                leaf_hash,
                sighash: script_spend_sighash(&psbt, input_index, leaf_hash)?,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    // Every request is the player's, so the coordinator's signer is asked for nothing.
    for (request, signature) in
        collect_signatures(requests, escrow.terms().coordinator, player, coordinator).await?
    {
        insert_signature(&mut intent.proof, &request, signature);
    }
    Ok(())
}

/// Hard upper bound on streamed VTXO tree chunks accepted per recovery batch.
const MAX_VTXO_TREE_CHUNKS: usize = 4_096;

/// Minimum acceptable batch VTXO tree relative expiry in seconds (1 hour) or blocks (6 blocks)
/// so a malicious server cannot issue an immediately-sweepable recovery VTXO.
const MIN_RECOVERY_BATCH_EXPIRY_SECS: u32 = 3_600;
const MIN_RECOVERY_BATCH_EXPIRY_BLOCKS: u16 = 6;

/// The batch's VTXO tree as this intent sees it, once it is being signed.
struct Tree {
    graph: TxGraph,
    commitment: Psbt,
    /// This cosigner's nonces, one per tree transaction. Each is used once.
    nonces: NonceKps,
    /// Our submitted public nonces, keyed by tree txid, used to verify membership and integrity.
    own_nonce_pks: NoncePks,
    swap_vtxo: OutPoint,
}

fn validate_batch_expiry(expiry: Sequence) -> Result<(), Error> {
    match expiry.to_relative_lock_time() {
        Some(RelativeLockTime::Time(t)) => {
            let secs = u32::from(t.value()) * 512;
            if secs < MIN_RECOVERY_BATCH_EXPIRY_SECS {
                return Err(Error::Protocol(format!(
                    "batch_expiry {secs}s is below minimum recovery floor of {MIN_RECOVERY_BATCH_EXPIRY_SECS}s"
                )));
            }
            Ok(())
        }
        Some(RelativeLockTime::Blocks(b)) => {
            if b.value() < MIN_RECOVERY_BATCH_EXPIRY_BLOCKS {
                return Err(Error::Protocol(format!(
                    "batch_expiry {} blocks is below minimum recovery floor of {MIN_RECOVERY_BATCH_EXPIRY_BLOCKS} blocks",
                    b.value()
                )));
            }
            Ok(())
        }
        None => Err(Error::Protocol(
            "batch_expiry is not a valid BIP68 relative timelock".into(),
        )),
    }
}

fn extract_cosigner_pks(psbt: &Psbt) -> Result<Vec<PublicKey>, Error> {
    let input = psbt
        .inputs
        .first()
        .ok_or_else(|| Error::Protocol("VTXO tree PSBT has no input metadata".into()))?;
    let mut pks = Vec::new();
    for (key, value) in &input.unknown {
        if key.type_value == 222 && key.key.starts_with(&ark_core::VTXO_COSIGNER_PSBT_KEY) {
            let pk = PublicKey::from_slice(value).map_err(|e| {
                Error::Protocol(format!("invalid cosigner pubkey in VTXO tree PSBT: {e}"))
            })?;
            pks.push(pk);
        }
    }
    if pks.is_empty() {
        return Err(Error::Protocol(
            "VTXO tree PSBT carries no cosigner pubkeys".into(),
        ));
    }
    pks.sort_by_key(|k| k.serialize());
    Ok(pks)
}

/// Compute the expected internal/root VTXO tree output P2TR script: MuSig2 aggregate key of
/// sorted `cosigners` with the single server sweep tapleaf (`csv_sig_script(batch_expiry, server)`).
pub(crate) fn tree_output_script(
    cosigners: &[PublicKey],
    batch_expiry: Sequence,
    server: XOnlyPublicKey,
) -> Result<ScriptBuf, Error> {
    let mut sorted = cosigners.to_vec();
    sorted.sort_by_key(|k| k.serialize());
    let points: Vec<dlctix::secp::Point> = sorted
        .iter()
        .map(|pk| {
            dlctix::secp::Point::from_slice(&pk.serialize())
                .map_err(|e| Error::Protocol(format!("invalid cosigner point: {e}")))
        })
        .collect::<Result<_, _>>()?;
    let agg_ctx = dlctix::musig2::KeyAggContext::new(points)
        .map_err(|e| Error::Protocol(format!("cosigner key aggregation failed: {e}")))?;
    let agg_point: dlctix::secp::Point = agg_ctx.aggregated_pubkey_untweaked();
    let agg_xonly = XOnlyPublicKey::from_slice(&agg_point.serialize_xonly())
        .map_err(|e| Error::Protocol(format!("invalid aggregated cosigner key: {e}")))?;
    let sweep_script = ark_core::script::csv_sig_script(batch_expiry, server);
    let spend_info = TaprootBuilder::new()
        .add_leaf_with_ver(0, sweep_script, LeafVersion::TapScript)
        .map_err(|e| Error::Protocol(format!("failed to build VTXO tree taproot: {e}")))?
        .finalize(&Secp256k1::new(), agg_xonly)
        .map_err(|_| Error::Protocol("failed to finalize VTXO tree taproot".into()))?;
    Ok(ScriptBuf::new_p2tr_tweaked(spend_info.output_key()))
}

/// Follow the batch from the intent's registration to its finalization. `signed` is set once
/// the tree's signatures are with the server.
#[allow(clippy::too_many_arguments)]
async fn run_batch<T: ArkTransport + ?Sized>(
    transport: &T,
    info: &Info,
    paid: &TxOut,
    cosigner: &Keypair,
    events: &mut EventStream<'_>,
    deadline: Instant,
    intent_id: String,
    signed: &mut bool,
) -> Result<Recovery, Error> {
    let intent_hash = sha256::Hash::hash(intent_id.as_bytes())
        .to_byte_array()
        .to_lower_hex_string();
    let own = cosigner.public_key();
    let own_xonly = own.x_only_public_key().0;
    // The server's key in the sweep leaf of every tree output, as ark-client takes it.
    let server = info.forfeit_pk.x_only_public_key().0;

    // The batch that selected the intent, and when its tree expires.
    let mut batch: Option<(String, Sequence)> = None;
    let mut chunks = Vec::new();
    let mut tree: Option<Tree> = None;
    // The cosigners' aggregated nonce for each tree transaction.
    let mut aggregated = HashMap::new();
    loop {
        let waiting_for = match (&batch, &tree, *signed) {
            (None, ..) => "waiting for a batch to select the recovery intent",
            (Some(_), None, _) => "waiting for the batch's VTXO tree",
            (Some(_), Some(_), false) => "waiting for the cosigners' nonces",
            (Some(_), Some(_), true) => "waiting for the batch to finalize",
        };
        let event = match timeout_at(deadline, events.next()).await {
            Err(_) => return Err(Error::Timeout(waiting_for)),
            Ok(None) => return Err(Error::Protocol("the event stream ended".into())),
            Ok(Some(event)) => event?,
        };
        let in_batch = |id: &str| batch.as_ref().is_some_and(|(batch_id, _)| batch_id == id);
        match event {
            StreamEvent::BatchStarted(event)
                if batch.is_none() && event.intent_id_hashes.contains(&intent_hash) =>
            {
                validate_batch_expiry(event.batch_expiry)?;
                transport.confirm_registration(intent_id.clone()).await?;
                log::info!("batch {} selected recovery intent {intent_id}", event.id);
                batch = Some((event.id, event.batch_expiry));
            }
            StreamEvent::TreeTx(event)
                if in_batch(&event.id)
                    && tree.is_none()
                    && matches!(event.batch_tree_event_type, BatchTreeEventType::Vtxo) =>
            {
                if chunks.len() >= MAX_VTXO_TREE_CHUNKS {
                    return Err(Error::Protocol(format!(
                        "batch {} VTXO tree exceeded limit of {MAX_VTXO_TREE_CHUNKS} chunks",
                        event.id
                    )));
                }
                chunks.push(event.tx_graph_chunk);
            }
            StreamEvent::TreeSigningStarted(event) if in_batch(&event.id) && tree.is_none() => {
                if !event.cosigners_pubkeys.contains(&own) {
                    return Err(Error::Protocol(
                        "the batch does not ask this intent's cosigner to sign its VTXO tree"
                            .into(),
                    ));
                }
                let (_, expiry) = batch.as_ref().expect("batch present when in_batch");
                let graph = TxGraph::new(std::mem::take(&mut chunks))?;
                let commitment = event.unsigned_commitment_tx;
                // Validate full VTXO tree structure, parent script commitments, value
                // conservation, and cosigner lineage before generating/submitting nonces.
                let swap_vtxo =
                    validate_vtxo_tree(&graph, &commitment, paid, *expiry, server, own)?;
                let nonces = generate_nonce_tree(&mut OsRng, &graph, own, &commitment)?;
                let own_nonce_pks = nonces.to_nonce_pks();
                transport
                    .submit_tree_nonces(&event.id, own, own_nonce_pks.clone())
                    .await?;
                tree = Some(Tree {
                    graph,
                    commitment,
                    nonces,
                    own_nonce_pks,
                    swap_vtxo,
                });
            }
            StreamEvent::TreeNonces(event) if in_batch(&event.id) && !*signed => {
                let (Some((_, expiry)), Some(tree)) = (&batch, &mut tree) else {
                    continue;
                };
                // Ignore unknown txids not in our tree graph or that we did not generate nonces for.
                let Some(expected_own_nonce) = tree.own_nonce_pks.get(&event.txid) else {
                    continue;
                };
                // Only accept nonces carrying our exact unmodified public nonce.
                let Some(returned_own_nonce) = event.nonces.0.get(&own_xonly) else {
                    continue;
                };
                if returned_own_nonce != &expected_own_nonce {
                    return Err(Error::Protocol(format!(
                        "batch {} altered our cosigner nonce for tree transaction {}",
                        event.id, event.txid
                    )));
                }
                aggregated
                    .entry(event.txid)
                    .or_insert_with(|| aggregate_nonces(event.nonces));
                let expected_txids: Vec<Txid> = tree
                    .graph
                    .as_map()
                    .into_keys()
                    .filter(|txid| tree.own_nonce_pks.get(txid).is_some())
                    .collect();
                if aggregated.len() < expected_txids.len() {
                    continue;
                }
                let mut signatures = PartialSigTree::default();
                for txid in expected_txids {
                    let nonce = aggregated.get(&txid).ok_or_else(|| {
                        Error::Protocol(format!(
                            "the cosigners sent no nonce for tree transaction {txid}"
                        ))
                    })?;
                    let partial = sign_batch_tree_tx(
                        txid,
                        *expiry,
                        server,
                        cosigner,
                        *nonce,
                        &tree.graph,
                        &tree.commitment,
                        &mut tree.nonces,
                    )?;
                    signatures.0.extend(partial.0);
                }
                transport
                    .submit_tree_signatures(&event.id, own, signatures)
                    .await?;
                *signed = true;
            }
            StreamEvent::BatchFinalized(event) if in_batch(&event.id) => {
                let Some(tree) = tree.as_ref().filter(|_| *signed) else {
                    return Err(Error::Protocol(format!(
                        "batch {} finalized before this intent's VTXO tree was signed",
                        event.id
                    )));
                };
                let commitment_txid = tree.commitment.unsigned_tx.compute_txid();
                if event.commitment_txid != commitment_txid {
                    return Err(Error::Protocol(format!(
                        "batch {} finalized {}, not {commitment_txid}",
                        event.id, event.commitment_txid
                    )));
                }
                return Ok(Recovery {
                    intent_id,
                    batch_id: event.id,
                    commitment_txid,
                    swap_vtxo: tree.swap_vtxo,
                });
            }
            StreamEvent::BatchFailed(event) if in_batch(&event.id) => {
                return Err(Error::BatchFailed {
                    id: event.id,
                    reason: event.reason,
                });
            }
            // A swept VTXO needs no forfeit, so finalization asks nothing of this intent.
            _ => {}
        }
    }
}

/// Validate the batch's VTXO tree before signing:
/// - Root spends a valid output of `commitment` matching its expected cosigner+sweep P2TR script.
/// - Every internal/leaf node spends an output of its parent matching its expected cosigner+sweep
///   P2TR script and conserves value (`sum(outputs) <= parent_output.value`).
/// - Exactly one leaf output equals `paid`, and every ancestor along the path from root to that
///   leaf includes `own` in its cosigner set.
fn validate_vtxo_tree(
    graph: &TxGraph,
    commitment: &Psbt,
    paid: &TxOut,
    batch_expiry: Sequence,
    server: XOnlyPublicKey,
    own: PublicKey,
) -> Result<OutPoint, Error> {
    let commitment_txid = commitment.unsigned_tx.compute_txid();
    let root = graph.root();
    let root_txid = root.unsigned_tx.compute_txid();
    let root_inputs = &root.unsigned_tx.input;
    if root_inputs.len() != 1 || root_inputs[0].previous_output.txid != commitment_txid {
        return Err(Error::Protocol(
            "the VTXO tree does not spend from the commitment transaction".into(),
        ));
    }

    let map = graph.as_map();
    if map.len() > MAX_VTXO_TREE_CHUNKS {
        return Err(Error::Protocol(format!(
            "VTXO tree has {} nodes, exceeding limit {MAX_VTXO_TREE_CHUNKS}",
            map.len()
        )));
    }

    let mut parent_of: HashMap<Txid, Txid> = HashMap::with_capacity(map.len());
    for (&txid, psbt) in &map {
        if psbt.unsigned_tx.input.len() != 1 {
            return Err(Error::Protocol(format!(
                "VTXO tree transaction {txid} must have exactly 1 input"
            )));
        }
        let prevout = psbt.unsigned_tx.input[0].previous_output;
        let parent_out = if txid == root_txid {
            if prevout.txid != commitment_txid {
                return Err(Error::Protocol(
                    "VTXO tree root does not spend commitment transaction".into(),
                ));
            }
            commitment
                .unsigned_tx
                .output
                .get(prevout.vout as usize)
                .ok_or_else(|| {
                    Error::Protocol(format!(
                        "VTXO tree root references missing commitment output {prevout}"
                    ))
                })?
        } else {
            let parent_psbt = map.get(&prevout.txid).ok_or_else(|| {
                Error::Protocol(format!(
                    "VTXO tree transaction {txid} references unknown parent {}",
                    prevout.txid
                ))
            })?;
            parent_of.insert(txid, prevout.txid);
            parent_psbt
                .unsigned_tx
                .output
                .get(prevout.vout as usize)
                .ok_or_else(|| {
                    Error::Protocol(format!(
                        "VTXO tree transaction {txid} references missing parent output {prevout}"
                    ))
                })?
        };

        // Check value conservation: total output value cannot exceed the spent parent output.
        let mut total_out = Amount::ZERO;
        for out in &psbt.unsigned_tx.output {
            total_out = total_out.checked_add(out.value).ok_or_else(|| {
                Error::Protocol(format!(
                    "VTXO tree transaction {txid} output value overflow"
                ))
            })?;
        }
        if total_out > parent_out.value {
            return Err(Error::Protocol(format!(
                "VTXO tree transaction {txid} outputs {total_out} exceed parent output {}",
                parent_out.value
            )));
        }

        // Check parent output script matches the expected MuSig2 + sweep-leaf P2TR commitment.
        let cosigners = extract_cosigner_pks(psbt)?;
        let expected_script = tree_output_script(&cosigners, batch_expiry, server)?;
        if parent_out.script_pubkey != expected_script {
            return Err(Error::Protocol(format!(
                "VTXO tree transaction {txid} parent output script does not match expected \
                 cosigner/sweep taproot commitment"
            )));
        }
    }

    let mut paying = Vec::new();
    for leaf in graph.leaves() {
        let txid = leaf.unsigned_tx.compute_txid();
        for (vout, output) in leaf.unsigned_tx.output.iter().enumerate() {
            if output == paid {
                paying.push(OutPoint::new(txid, vout as u32));
            }
        }
    }
    let swap_vtxo = match paying.as_slice() {
        [vtxo] => *vtxo,
        [] => {
            return Err(Error::Protocol(
                "the batch's VTXO tree does not pay the swap, so nothing was signed".into(),
            ));
        }
        _ => {
            return Err(Error::Protocol(
                "the batch's VTXO tree pays the swap twice, so nothing was signed".into(),
            ));
        }
    };

    // Walk from the paying leaf back to root, verifying cycle freedom and that `own` cosigns
    // every transaction along our VTXO's path to the commitment transaction.
    let mut cur = swap_vtxo.txid;
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(cur) {
            return Err(Error::Protocol("cycle detected in VTXO tree".into()));
        }
        let psbt = map
            .get(&cur)
            .ok_or_else(|| Error::Protocol(format!("missing VTXO tree node {cur} on swap path")))?;
        let cosigners = extract_cosigner_pks(psbt)?;
        if !cosigners.contains(&own) {
            return Err(Error::Protocol(format!(
                "own cosigner key missing from VTXO tree ancestor {cur}"
            )));
        }
        if cur == root_txid {
            break;
        }
        cur = *parent_of.get(&cur).ok_or_else(|| {
            Error::Protocol(format!("VTXO tree node {cur} does not connect to root"))
        })?;
    }

    Ok(swap_vtxo)
}
