//! Rules for spending an entry's Arkade escrow VTXO into its pool's contract.
//!
//! Keymeld holds the entry key and signs escrow spends only through the Coordinator verifier.
//! The verifier derives every digest from the transactions here, never from the caller.
//!
//! - An intent proof may spend only this escrow, through its funding leaf.
//!   It may pay only the pool's funding output and a capped coordinator fee.
//!   It moves nothing itself, since the batch still needs every forfeit.
//! - A refund may spend only this escrow, through its refund leaf, once its locktime has passed.
//!   It may pay only the swap that sends the player's own money to their Lightning Address.
//!   Once the escrow's VTXO has expired, the server spends it only in a batch, so the refund is
//!   then an intent: a proof spending this escrow alone, whose only output is that swap.
//! - A delete proof takes a batch intent that spends this escrow out of the server's queue.
//!   It is an intent proof that pays nothing and proves a `delete` message, so it moves nothing.
//!   The server holds a queued intent's escrows until a batch confirms it, refunds included.
//! - A forfeit gives the escrow to the Arkade server once the batch's commitment transaction confirms.
//!   It must spend a connector that descends from that commitment transaction.
//!   The commitment transaction must pay the funding output.
//!   The pool's contract must already be completely signed for that funding outpoint, expiry transaction included.
//!
//! In an Arkade-funded pool, the contract is bound before the batch, with a null funding outpoint.
//! Each step that needs the real outpoint then presents the commitment transaction as [`ArkFunding`].

use coordinator_ark_escrow::{EntryEscrow, EscrowPath, RefundSwap, VtxoScript};
use dlctix::bitcoin::absolute::LockTime;
use dlctix::bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use dlctix::bitcoin::hashes::{sha256, Hash};
use dlctix::bitcoin::sighash::{Prevouts, SighashCache};
use dlctix::bitcoin::taproot::LeafVersion;
use dlctix::bitcoin::transaction::Version;
pub use dlctix::bitcoin::XOnlyPublicKey;
use dlctix::bitcoin::{
    Amount, OutPoint, Psbt, ScriptBuf, Sequence, TapLeafHash, TapSighashType, Transaction, TxIn,
    TxOut, Txid, Witness,
};
use dlctix::{ContractSignatures, Outcome};
use serde::{Deserialize, Serialize};

use crate::authorization::ArkEscrowPolicy;
use crate::payout::{self, ContractCommitment};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ArkError(String);

fn reject<T>(message: impl Into<String>) -> Result<T, ArkError> {
    Err(ArkError(message.into()))
}

/// The commitment transaction that funds an Arkade pool, and its funding output's index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArkFunding {
    /// Consensus hex of the batch's commitment transaction.
    pub commitment_tx: String,
    pub vout: u32,
}

impl ArkFunding {
    pub fn new(commitment_tx: &Transaction, vout: u32) -> Self {
        Self {
            commitment_tx: serialize_hex(commitment_tx),
            vout,
        }
    }
}

/// A refund's spend of the escrow, once its transaction is known to be well formed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefundSpend {
    /// Each input the player's entry key signs, with its BIP340 digest. An offchain refund
    /// signs one input of one transaction at a time; a refund in a batch signs both inputs of
    /// its intent proof.
    pub digests: Vec<(usize, [u8; 32])>,
    /// The escrow's value, all of which the swap receives.
    pub value_sats: u64,
}

/// An escrow spend to sign as the entry's player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArkEscrowSpend {
    /// The intent proof registering the pool's escrows for a batch. Hex-encoded PSBT.
    IntentProof { proof_psbt: String },
    /// A refund of this escrow, after its locktime, into the swap that pays the player's
    /// Lightning Address. An offchain spend takes two transactions, both hex-encoded PSBTs, and
    /// the owner signs each in turn; `purpose` says which one this signature covers. The swap's
    /// `TapTree` field is hex.
    Refund {
        purpose: RefundPurpose,
        ark_psbt: String,
        checkpoint_psbt: String,
        swap_tap_tree: String,
    },
    /// A refund of this escrow made in a batch, after its locktime, into the swap that pays
    /// the player's Lightning Address. The server spends a VTXO that expired only in a batch,
    /// so this is what refunds one. `proof_psbt` is the intent proof, a hex-encoded PSBT;
    /// `message` the `register` intent message it proves, as JSON; the swap's `TapTree` field
    /// is hex.
    RefundIntent {
        proof_psbt: String,
        message: String,
        swap_tap_tree: String,
    },
    /// A forfeit of this escrow into the batch that funds the pool.
    Forfeit {
        /// Hex-encoded PSBT.
        forfeit_psbt: String,
        funding: ArkFunding,
        /// Consensus hex of the connector transactions, from the forfeit's connector to the one spending the commitment transaction.
        connector_txs: Vec<String>,
        /// The pool contract's complete signature set, as JSON.
        contract_signatures: String,
    },
    /// A proof deleting a queued batch intent that spends this escrow. Hex-encoded PSBT, and the
    /// intent message it proves, as JSON.
    DeleteIntent { proof_psbt: String, message: String },
}

/// The entry's escrow, from its consented tap tree.
///
/// Its player key must be `participant`, the deposited entry key.
/// Its coordinator key must be `market_maker`, so only the pool's market maker can fund with it.
pub fn escrow(
    policy: &ArkEscrowPolicy,
    participant: XOnlyPublicKey,
    market_maker: XOnlyPublicKey,
) -> Result<EntryEscrow, ArkError> {
    let tap_tree = hex::decode(&policy.escrow_tap_tree).map_err(|e| ArkError(e.to_string()))?;
    let vtxo = VtxoScript::decode_tap_tree(&tap_tree).map_err(|e| ArkError(e.to_string()))?;
    let escrow = EntryEscrow::from_vtxo_script(&vtxo).map_err(|e| ArkError(e.to_string()))?;
    if escrow.terms().player != participant {
        return reject("the escrow's player key is not the deposited entry key");
    }
    if escrow.terms().coordinator != market_maker {
        return reject("the escrow's coordinator key is not the pool's market maker");
    }
    Ok(escrow)
}

/// The entry's escrow as the player's wallet accepts it: [`escrow`], refundable by `latest_refund`.
///
/// `latest_refund` is a UNIX time, normally the contract's expiry, since an unfunded pool
/// must not hold a buy-in longer than a funded one would.
pub fn consented_escrow(
    policy: &ArkEscrowPolicy,
    participant: XOnlyPublicKey,
    market_maker: XOnlyPublicKey,
    latest_refund: Option<u32>,
) -> Result<EntryEscrow, ArkError> {
    let escrow = escrow(policy, participant, market_maker)?;
    let LockTime::Seconds(refund_at) = escrow.terms().refund_locktime else {
        return reject("the escrow's refund time is not a timestamp");
    };
    if latest_refund.is_some_and(|latest| refund_at.to_consensus_u32() > latest) {
        return reject("the escrow refunds after the contract expires");
    }
    Ok(escrow)
}

/// The funded contract: the bound contract, at the outpoint `funding` pays.
///
/// The bound funding outpoint must be null, meaning the Arkade batch sets it.
pub fn funded_contract(
    bound: &ContractCommitment,
    funding: &ArkFunding,
) -> Result<ContractCommitment, ArkError> {
    if bound.funding_outpoint != OutPoint::null() {
        return reject("an Arkade-funded contract is bound without a funding outpoint");
    }
    let commitment: Transaction =
        deserialize_hex(&funding.commitment_tx).map_err(|e| ArkError(e.to_string()))?;
    let funding_output = bound
        .contract_parameters
        .funding_output()
        .map_err(|e| ArkError(e.to_string()))?;
    if commitment.output.get(funding.vout as usize) != Some(&funding_output) {
        return reject("the commitment transaction does not pay the funding output there");
    }
    Ok(ContractCommitment {
        contract_parameters: bound.contract_parameters.clone(),
        funding_outpoint: OutPoint::new(commitment.compute_txid(), funding.vout),
    })
}

/// The inputs this escrow's player must sign for `spend`, each with its sighash.
///
/// A forfeit's contract is verified through `verified`, which a verifier keeps for the process.
pub fn spend_digests(
    escrow: &EntryEscrow,
    policy: &ArkEscrowPolicy,
    bound: &ContractCommitment,
    spend: &ArkEscrowSpend,
    verified: &payout::VerifiedContracts,
) -> Result<Vec<(usize, [u8; 32])>, ArkError> {
    match spend {
        ArkEscrowSpend::IntentProof { proof_psbt } => {
            let proof = psbt(proof_psbt)?;
            let funding_output = bound
                .contract_parameters
                .funding_output()
                .map_err(|e| ArkError(e.to_string()))?;
            let max_escrows = bound.contract_parameters.players.len() as u64;
            intent_proof_digests_bounded(
                escrow,
                policy.max_fee_sats,
                max_escrows,
                &funding_output,
                &proof,
            )
        }
        // A refund's swap must commit to an invoice from the player's own Lightning Address,
        // which only the refund permission checks. Signed here, a refund could pay a swap the
        // caller made for itself.
        ArkEscrowSpend::Refund { .. } | ArkEscrowSpend::RefundIntent { .. } => {
            reject("a refund is signed under the refund permission")
        }
        ArkEscrowSpend::Forfeit {
            forfeit_psbt,
            funding,
            connector_txs,
            contract_signatures,
        } => {
            let contract = funded_contract(bound, funding)?;
            let signatures: ContractSignatures =
                serde_json::from_str(contract_signatures).map_err(|e| ArkError(e.to_string()))?;
            let expires = contract
                .contract_parameters
                .outcome_payouts
                .contains_key(&Outcome::Expiry);
            if expires && signatures.expiry_tx_signature.is_none() {
                return reject("the contract's expiry transaction is not signed");
            }
            verified
                .verify(&contract, &signatures)
                .map_err(|e| ArkError(e.to_string()))?;
            let connectors = connector_txs
                .iter()
                .map(|tx| deserialize_hex::<Transaction>(tx).map_err(|e| ArkError(e.to_string())))
                .collect::<Result<Vec<_>, _>>()?;
            let forfeit = psbt(forfeit_psbt)?;
            Ok(vec![(
                1,
                forfeit_digest(
                    escrow,
                    &forfeit,
                    &connectors,
                    contract.funding_outpoint.txid,
                )?,
            )])
        }
        ArkEscrowSpend::DeleteIntent { .. } => intent_delete_digests(escrow, spend),
    }
}

/// This escrow's inputs in an intent proof, each with its sighash.
///
/// Input 0 is the BIP322 message input, locked like the first escrow, so it may be this escrow's too.
pub fn intent_proof_digests(
    escrow: &EntryEscrow,
    max_fee_sats: u64,
    funding_output: &TxOut,
    proof: &Psbt,
) -> Result<Vec<(usize, [u8; 32])>, ArkError> {
    let escrows = proof.inputs.len().saturating_sub(1) as u64;
    intent_proof_digests_bounded(escrow, max_fee_sats, escrows, funding_output, proof)
}

/// Like [`intent_proof_digests`], capping the escrow input count (and therefore the fee budget
/// multiplier) by `max_escrows` from the bound contract.
pub fn intent_proof_digests_bounded(
    escrow: &EntryEscrow,
    max_fee_sats: u64,
    max_escrows: u64,
    funding_output: &TxOut,
    proof: &Psbt,
) -> Result<Vec<(usize, [u8; 32])>, ArkError> {
    if proof.inputs.len() < 2 || proof.inputs.len() != proof.unsigned_tx.input.len() {
        return reject("an intent proof spends a BIP322 message input and at least one escrow");
    }
    let message_input = proof.inputs[0]
        .witness_utxo
        .as_ref()
        .ok_or_else(|| ArkError("every input needs its witness UTXO".into()))?;
    if message_input.value != Amount::ZERO || proof.unsigned_tx.input[0].previous_output.vout != 0 {
        return reject("an intent proof's message input must be a zero-value BIP322 output");
    }
    let escrows = (proof.inputs.len() - 1) as u64;
    if escrows == 0 || escrows > max_escrows {
        return reject("the intent proof has more escrow inputs than the contract has players");
    }
    let outputs = &proof.unsigned_tx.output;
    match outputs.as_slice() {
        [funding] if funding == funding_output => {}
        [funding, fee]
            if funding == funding_output
                && fee.script_pubkey != funding_output.script_pubkey
                && fee.value.to_sat() <= max_fee_sats.saturating_mul(escrows) => {}
        _ => return reject("the intent pays something other than the pool and its fee"),
    }
    let digests = own_inputs(escrow, proof)?
        .into_iter()
        .map(|index| Ok((index, sighash(escrow, proof, index)?)))
        .collect::<Result<Vec<_>, _>>()?;
    if !digests.iter().any(|(index, _)| *index >= 1) {
        return reject("the intent proof does not spend this escrow");
    }
    Ok(digests)
}

/// The longest a delete proof may stay valid, from when it is signed. It is used at once.
pub const MAX_DELETE_INTENT_LIFETIME_SECS: u64 = 10 * 60;

/// This escrow's inputs in a delete proof, each with its sighash.
///
/// A delete proof is shaped like an intent proof, and the server checks it the same way, but it
/// pays nothing: its only output is an empty `OP_RETURN`. Its message must be a `delete`, which
/// the proof's message input commits to, so the signatures cannot register an intent instead.
/// Other escrows of the pool may be among its inputs, as in the intent it deletes.
pub fn intent_delete_digests(
    escrow: &EntryEscrow,
    spend: &ArkEscrowSpend,
) -> Result<Vec<(usize, [u8; 32])>, ArkError> {
    let ArkEscrowSpend::DeleteIntent {
        proof_psbt,
        message,
    } = spend
    else {
        return reject("this spend is not a delete proof");
    };
    let proof = psbt(proof_psbt)?;
    delete_message_expiry(message)?;
    let pays_nothing = TxOut {
        value: Amount::ZERO,
        script_pubkey: ScriptBuf::new_op_return([]),
    };
    if proof.unsigned_tx.output != [pays_nothing] {
        return reject("a delete proof pays nothing");
    }
    if proof.inputs.len() < 2 || proof.inputs.len() != proof.unsigned_tx.input.len() {
        return reject("a delete proof spends a message input and at least one escrow");
    }
    let message_input = proof.inputs[0]
        .witness_utxo
        .as_ref()
        .ok_or_else(|| ArkError("every input needs its witness UTXO".into()))?;
    if message_input.value != Amount::ZERO {
        return reject("a delete proof's message input holds nothing");
    }
    let proven = intent_message_outpoint(message, message_input.script_pubkey.clone());
    if proof.unsigned_tx.input[0].previous_output != proven {
        return reject("the delete proof does not prove its message");
    }
    let digests = own_inputs(escrow, &proof)?
        .into_iter()
        .map(|index| Ok((index, sighash(escrow, &proof, index)?)))
        .collect::<Result<Vec<_>, _>>()?;
    if digests.is_empty() {
        return reject("the delete proof does not spend this escrow");
    }
    Ok(digests)
}

/// Check a delete proof's message is valid now, and not for longer than it needs.
///
/// Other spends are not checked. This belongs where a signature is authorized, not where one is
/// later restored, since by then the proof may have expired.
pub fn check_intent_delete_fresh(spend: &ArkEscrowSpend, now: u64) -> Result<(), ArkError> {
    let ArkEscrowSpend::DeleteIntent { message, .. } = spend else {
        return Ok(());
    };
    let expire_at = delete_message_expiry(message)?;
    if expire_at <= now || expire_at > now.saturating_add(MAX_DELETE_INTENT_LIFETIME_SECS) {
        return reject("the delete proof expires outside the window it may be used in");
    }
    Ok(())
}

/// The expiry of a `delete` intent message, which must be exactly as the server encodes it.
fn delete_message_expiry(message: &str) -> Result<u64, ArkError> {
    #[derive(Deserialize)]
    struct Delete {
        #[serde(rename = "type")]
        kind: String,
        expire_at: u64,
    }
    let parsed: Delete = serde_json::from_str(message)
        .map_err(|_| ArkError("the delete proof's message is not a delete".into()))?;
    // Re-encoded, so no other field, spacing or order hides in what the proof commits to.
    let canonical = format!(r#"{{"type":"delete","expire_at":{}}}"#, parsed.expire_at);
    if parsed.kind != "delete" || message != canonical {
        return reject("the delete proof's message is not a delete");
    }
    Ok(parsed.expire_at)
}

/// The output an intent proof's first input spends: that of the BIP322 "to spend" transaction for
/// the intent `message`, locked by `script_pubkey`.
///
/// Every signature over the proof commits to it, and so to the message. The message hash is
/// tagged `ark-intent-proof-message`, as the server computes it.
pub fn intent_message_outpoint(message: &str, script_pubkey: ScriptBuf) -> OutPoint {
    let tag = sha256::Hash::hash(b"ark-intent-proof-message");
    let mut tagged = Vec::with_capacity(64 + message.len());
    tagged.extend_from_slice(tag.as_byte_array());
    tagged.extend_from_slice(tag.as_byte_array());
    tagged.extend_from_slice(message.as_bytes());
    let hash = sha256::Hash::hash(&tagged);
    let to_spend = Transaction {
        version: Version::non_standard(0),
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::all_zeros(),
                vout: u32::MAX,
            },
            script_sig: dlctix::bitcoin::script::Builder::new()
                .push_opcode(dlctix::bitcoin::opcodes::OP_0)
                .push_slice(hash.as_byte_array())
                .into_script(),
            sequence: Sequence::ZERO,
            witness: Witness::default(),
        }],
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey,
        }],
    };
    OutPoint::new(to_spend.compute_txid(), 0)
}

/// An Arkade offchain spend takes two transactions, and the owner signs both.
///
/// A checkpoint transaction spends the VTXO through one of its leaves into a checkpoint output;
/// an Ark transaction then spends that output and pays the receivers. The server co-signs
/// between the two, so the owner signs the Ark transaction first and the checkpoint second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefundPurpose {
    /// Spends the checkpoint output and pays the swap. Signed before the server co-signs.
    ArkTransaction,
    /// Spends the escrow. Signed after the server co-signs the Ark transaction.
    Checkpoint,
}

/// Check a refund's transactions, and give the digest that `purpose` signs.
///
/// A refund moves the whole escrow to the swap: the service takes its fee on the Lightning side,
/// by paying an invoice smaller than the VTXO it claims, so nothing may be withheld here. Both
/// transactions are checked whichever one is being signed, since the first signature is useless
/// unless the second pays where it should.
///
/// The checkpoint output is recomputed rather than read from the transaction. It is a taproot of
/// the leaf being spent and the server's exit script, which the player consented to; a proposed
/// refund that names any other output would be redirecting the money.
pub fn refund_spend(
    escrow: &EntryEscrow,
    swap: &RefundSwap,
    policy: &ArkEscrowPolicy,
    refund: &RefundTransactions,
    purpose: RefundPurpose,
) -> Result<RefundSpend, ArkError> {
    if swap.terms().player != escrow.terms().player {
        return reject("the swap belongs to another player");
    }
    if swap.terms().server != escrow.terms().server {
        return reject("the swap names another Arkade server");
    }
    let leaf = escrow.script(EscrowPath::Refund);
    let exit_script = hex::decode(&policy.checkpoint_exit_script)
        .map(ScriptBuf::from_bytes)
        .map_err(|e| ArkError(e.to_string()))?;
    let checkpoint_output = coordinator_ark_escrow::checkpoint_script_pubkey(leaf, &exit_script)
        .map_err(|e| ArkError(e.to_string()))?;

    // The checkpoint transaction spends the escrow, and only it.
    let checkpoint = &refund.checkpoint;
    if checkpoint.inputs.len() != 1 || checkpoint.unsigned_tx.input.len() != 1 {
        return reject("a refund's checkpoint transaction spends this escrow alone");
    }
    if own_inputs_through(escrow, checkpoint, EscrowPath::Refund)? != [0] {
        return reject("the checkpoint's only input must be this escrow, through its refund leaf");
    }
    let value = checkpoint.inputs[0]
        .witness_utxo
        .as_ref()
        .ok_or_else(|| ArkError("every input needs its witness UTXO".into()))?
        .value;
    open_at_refund_time(escrow, checkpoint)?;
    match checkpoint.unsigned_tx.output.as_slice() {
        [paid, anchor]
            if paid.script_pubkey == checkpoint_output
                && paid.value == value
                && is_anchor(anchor) => {}
        _ => return reject("the checkpoint pays something other than the whole escrow onward"),
    }

    // The Ark transaction spends that checkpoint output, and pays the swap.
    let ark = &refund.ark;
    if ark.inputs.len() != 1 || ark.unsigned_tx.input.len() != 1 {
        return reject("a refund's Ark transaction spends its checkpoint alone");
    }
    let spent = ark.unsigned_tx.input[0].previous_output;
    if spent.txid != checkpoint.unsigned_tx.compute_txid() || spent.vout != 0 {
        return reject("the Ark transaction does not spend this refund's checkpoint");
    }
    match ark.inputs[0].witness_utxo.as_ref() {
        Some(utxo) if *utxo == checkpoint.unsigned_tx.output[0] => {}
        _ => return reject("the Ark transaction's input is not the checkpoint output"),
    }
    // The checkpoint output is spent through the same leaf the escrow was.
    let mut leaves = ark.inputs[0].tap_scripts.values();
    match (leaves.next(), leaves.next()) {
        (Some((script, LeafVersion::TapScript)), None) if script == leaf => {}
        _ => return reject("the Ark transaction does not spend the checkpoint's refund leaf"),
    }
    open_at_refund_time(escrow, ark)?;
    match ark.unsigned_tx.output.as_slice() {
        [paid, anchor]
            if paid.script_pubkey == swap.script_pubkey()
                && paid.value == value
                && is_anchor(anchor) => {}
        _ => return reject("the refund pays something other than the whole escrow to the swap"),
    }

    let signed = match purpose {
        RefundPurpose::ArkTransaction => ark,
        RefundPurpose::Checkpoint => checkpoint,
    };
    Ok(RefundSpend {
        digests: vec![(0, sighash_through(escrow, signed, 0, EscrowPath::Refund)?)],
        value_sats: value.to_sat(),
    })
}

/// The longest a refund's batch intent may stay valid, from when it is signed. A batch takes
/// it within minutes, or it is deleted and signed again.
pub const MAX_REFUND_INTENT_LIFETIME_SECS: u64 = 10 * 60;

/// Check a refund made in a batch, and give the digests the player signs.
///
/// Once an escrow's VTXO has expired, the server spends it only in a batch, where it gives the
/// owner a new VTXO for it. The refund is then an intent rather than an offchain spend: a
/// proof whose only output is the swap, worth the whole escrow, exactly as [`refund_spend`]
/// pays it.
///
/// - The proof spends this escrow alone, through its refund leaf, with the refund's locktime.
///   As in BIP322, input 0 is the message input, locked like the escrow, and input 1 the escrow.
/// - Its message must be a `register` that names no on-chain output, so the swap is paid as a
///   VTXO and not as an on-chain output nothing could spend collaboratively. The message input
///   commits to it, so the signatures serve no other message.
///
/// The proof moves nothing itself: the server puts the output in a batch, or not at all.
pub fn refund_intent_spend(
    escrow: &EntryEscrow,
    swap: &RefundSwap,
    proof: &Psbt,
    message: &str,
) -> Result<RefundSpend, ArkError> {
    if swap.terms().player != escrow.terms().player {
        return reject("the swap belongs to another player");
    }
    if swap.terms().server != escrow.terms().server {
        return reject("the swap names another Arkade server");
    }
    if !register_message(message)?.onchain_output_indexes.is_empty() {
        return reject("a refund's intent pays the swap as a VTXO, not on chain");
    }
    if proof.inputs.len() != 2 || proof.unsigned_tx.input.len() != 2 {
        return reject("a refund's intent proof spends a message input and this escrow alone");
    }
    if own_inputs_through(escrow, proof, EscrowPath::Refund)? != [0, 1] {
        return reject("both inputs of the proof must be this escrow's, through its refund leaf");
    }
    let witness_utxo = |index: usize| {
        proof.inputs[index]
            .witness_utxo
            .as_ref()
            .ok_or_else(|| ArkError("every input needs its witness UTXO".into()))
    };
    if witness_utxo(0)?.value != Amount::ZERO {
        return reject("an intent proof's message input holds nothing");
    }
    let proven = intent_message_outpoint(message, escrow.script_pubkey());
    if proof.unsigned_tx.input[0].previous_output != proven {
        return reject("the intent proof does not prove its message");
    }
    let value = witness_utxo(1)?.value;
    open_at_refund_time(escrow, proof)?;
    let pays_the_swap = TxOut {
        value,
        script_pubkey: swap.script_pubkey(),
    };
    if proof.unsigned_tx.output != [pays_the_swap] {
        return reject("the intent pays something other than the whole escrow to the swap");
    }
    Ok(RefundSpend {
        digests: [0, 1]
            .into_iter()
            .map(|index| {
                Ok((
                    index,
                    sighash_through(escrow, proof, index, EscrowPath::Refund)?,
                ))
            })
            .collect::<Result<_, ArkError>>()?,
        value_sats: value.to_sat(),
    })
}

/// Check a refund made in a batch may be signed now: the escrow's refund locktime has passed,
/// and the intent's message is valid now, and not for longer than a batch needs.
///
/// The server holds an offchain refund to its locktime against the chain. It checks nothing of
/// the kind for an intent that spends a swept VTXO, so the locktime is held to this clock.
///
/// Other spends are not checked. Like [`check_intent_delete_fresh`], this belongs where a
/// signature is authorized, not where one is later restored.
pub fn check_refund_intent_fresh(
    escrow: &EntryEscrow,
    spend: &ArkEscrowSpend,
    now: u64,
) -> Result<(), ArkError> {
    let ArkEscrowSpend::RefundIntent { message, .. } = spend else {
        return Ok(());
    };
    let LockTime::Seconds(open_at) = escrow.terms().refund_locktime else {
        return reject("the escrow's refund time is not a timestamp");
    };
    if now < u64::from(open_at.to_consensus_u32()) {
        return reject("the escrow's refund locktime has not passed");
    }
    let message = register_message(message)?;
    if message.expire_at <= now
        || message.expire_at > now.saturating_add(MAX_REFUND_INTENT_LIFETIME_SECS)
    {
        return reject("the refund's intent expires outside the window it may be used in");
    }
    Ok(())
}

/// A `register` intent message, with exactly the fields the server encodes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterMessage {
    #[serde(rename = "type")]
    kind: String,
    onchain_output_indexes: Vec<u64>,
    #[allow(dead_code)]
    valid_at: u64,
    expire_at: u64,
    /// The keys that cosign the batch's VTXO tree for the intent's outputs.
    #[allow(dead_code)]
    cosigners_public_keys: Vec<String>,
}

fn register_message(message: &str) -> Result<RegisterMessage, ArkError> {
    let parsed: RegisterMessage = serde_json::from_str(message)
        .map_err(|_| ArkError("the refund's intent message is not a register".into()))?;
    if parsed.kind != "register" {
        return reject("the refund's intent message is not a register");
    }
    Ok(parsed)
}

/// A refund's transaction may only spend once the escrow's refund locktime has passed, and its
/// inputs must leave `CHECKLOCKTIMEVERIFY` enabled.
fn open_at_refund_time(escrow: &EntryEscrow, psbt: &Psbt) -> Result<(), ArkError> {
    let open = match (escrow.terms().refund_locktime, psbt.unsigned_tx.lock_time) {
        (LockTime::Seconds(until), LockTime::Seconds(at)) => {
            at.to_consensus_u32() >= until.to_consensus_u32()
        }
        (LockTime::Blocks(until), LockTime::Blocks(at)) => {
            at.to_consensus_u32() >= until.to_consensus_u32()
        }
        _ => return reject("the refund's locktime is not in the escrow's unit"),
    };
    if !open {
        return reject("the refund's locktime is before the escrow's");
    }
    // A final sequence disables CHECKLOCKTIMEVERIFY, which would spend the escrow at any time.
    if psbt
        .unsigned_tx
        .input
        .iter()
        .any(|input| input.sequence.is_final())
    {
        return reject("the refund's input must not be final");
    }
    Ok(())
}

fn is_anchor(output: &TxOut) -> bool {
    output.script_pubkey == coordinator_ark_escrow::anchor_script_pubkey()
}

/// What the swap must pay the player over Lightning: the escrow, less the service's fee.
///
/// The player consented to the cap when entering, so a service that wants more is refused here
/// rather than after it has the money.
pub fn refund_invoice_sats(
    spend: &RefundSpend,
    fee_sats: u64,
    policy: &ArkEscrowPolicy,
) -> Result<u64, ArkError> {
    if fee_sats > policy.max_refund_fee_sats {
        return reject("the swap keeps more than the refund fee the player allowed");
    }
    spend
        .value_sats
        .checked_sub(fee_sats)
        .filter(|paid| *paid > 0)
        .ok_or_else(|| ArkError("the swap's fee leaves the player nothing".into()))
}

/// A refund's two transactions, as the coordinator built them.
pub struct RefundTransactions {
    pub ark: Psbt,
    pub checkpoint: Psbt,
}

/// The refund an [`ArkEscrowSpend::Refund`] or [`ArkEscrowSpend::RefundIntent`] carries: the swap
/// it pays and its spend of the escrow.
pub fn refund_from(
    escrow: &EntryEscrow,
    policy: &ArkEscrowPolicy,
    spend: &ArkEscrowSpend,
) -> Result<(RefundSwap, RefundSpend), ArkError> {
    let refund_swap = |swap_tap_tree: &str| {
        let tap_tree = hex::decode(swap_tap_tree).map_err(|e| ArkError(e.to_string()))?;
        let vtxo = VtxoScript::decode_tap_tree(&tap_tree).map_err(|e| ArkError(e.to_string()))?;
        let swap = RefundSwap::from_vtxo_script(&vtxo).map_err(|e| ArkError(e.to_string()))?;
        check_refund_timelocks(escrow, &swap)?;
        Ok(swap)
    };
    match spend {
        ArkEscrowSpend::Refund {
            purpose,
            ark_psbt,
            checkpoint_psbt,
            swap_tap_tree,
        } => {
            let swap = refund_swap(swap_tap_tree)?;
            let transactions = RefundTransactions {
                ark: psbt(ark_psbt)?,
                checkpoint: psbt(checkpoint_psbt)?,
            };
            let spend = refund_spend(escrow, &swap, policy, &transactions, *purpose)?;
            Ok((swap, spend))
        }
        ArkEscrowSpend::RefundIntent {
            proof_psbt,
            message,
            swap_tap_tree,
        } => {
            let swap = refund_swap(swap_tap_tree)?;
            let spend = refund_intent_spend(escrow, &swap, &psbt(proof_psbt)?, message)?;
            Ok((swap, spend))
        }
        _ => reject("this spend is not a refund"),
    }
}

/// The soonest a refund swap's deadline may fall: the service needs time to pay the invoice.
pub const MIN_REFUND_DEADLINE_SECS: u32 = 15 * 60;
/// The latest: after this the player's own money is held too long for a payment that failed.
pub const MAX_REFUND_DEADLINE_SECS: u32 = 24 * 60 * 60;

/// Check the swap commits to the invoice the verifier itself resolved.
///
/// This is what makes the swap atomic: the service claims the VTXO only by revealing the
/// preimage of an invoice drawn from the player's own Lightning Address. Every later step
/// rechecks it against the prepared invoice, without resolving the address again.
pub fn check_refund_invoice(swap: &RefundSwap, payment_hash: [u8; 32]) -> Result<(), ArkError> {
    if swap.terms().payment_hash != payment_hash {
        return reject("the swap does not commit to the invoice the player is paid with");
    }
    Ok(())
}

/// BIP68 512-second rounding slack allowed above `exit_delay + MAX_REFUND_DEADLINE_SECS` on a
/// refund swap's solo unilateral reclaim leaf.
const MAX_REFUND_RECLAIM_SLACK_SECS: u32 = 2 * 512;

/// Check the swap's CSV timelocks match the escrow's `exit_delay` (in seconds) and bound the
/// unilateral solo reclaim delay so a malicious coordinator cannot freeze player funds for months.
pub fn check_refund_timelocks(escrow: &EntryEscrow, swap: &RefundSwap) -> Result<(), ArkError> {
    let coordinator_ark_escrow::RelativeTimelock::Seconds(escrow_exit_secs) =
        escrow.terms().exit_delay
    else {
        return reject("the escrow's exit delay must be in seconds");
    };
    if swap.terms().exit_delay != escrow.terms().exit_delay {
        return reject("the refund swap's exit delay must match the escrow's exit delay");
    }
    let coordinator_ark_escrow::RelativeTimelock::Seconds(reclaim_secs) =
        swap.terms().unilateral_reclaim_delay
    else {
        return reject("the refund swap's unilateral reclaim delay must be in seconds");
    };
    let max_reclaim = escrow_exit_secs
        .saturating_add(MAX_REFUND_DEADLINE_SECS)
        .saturating_add(MAX_REFUND_RECLAIM_SLACK_SECS);
    if reclaim_secs <= escrow_exit_secs || reclaim_secs > max_reclaim {
        return reject("the refund swap's unilateral reclaim delay exceeds the allowed window");
    }
    Ok(())
}

/// Check how long the swap may hold the player's money, when the refund is prepared.
///
/// A payment that never happens leaves the money until the deadline, so a refund prepared now
/// must not name one far out. Later steps do not recheck this: by then the deadline is fixed.
pub fn check_refund_deadline(swap: &RefundSwap, now: u32) -> Result<(), ArkError> {
    let LockTime::Seconds(deadline) = swap.terms().deadline else {
        return reject("the swap's deadline must be a timestamp");
    };
    let deadline = deadline.to_consensus_u32();
    let (soonest, latest) = (
        now.saturating_add(MIN_REFUND_DEADLINE_SECS),
        now.saturating_add(MAX_REFUND_DEADLINE_SECS),
    );
    if deadline < soonest || deadline > latest {
        return reject("the swap's deadline is outside the window a refund may hold funds");
    }
    Ok(())
}

/// The digest for this escrow's input in a forfeit.
///
/// Input 0 must spend a connector whose chain of connector transactions ends at the commitment transaction.
/// The forfeit is therefore void unless that commitment transaction confirms.
pub fn forfeit_digest(
    escrow: &EntryEscrow,
    forfeit: &Psbt,
    connectors: &[Transaction],
    commitment_txid: dlctix::bitcoin::Txid,
) -> Result<[u8; 32], ArkError> {
    let inputs = &forfeit.unsigned_tx.input;
    if inputs.len() != 2 || forfeit.inputs.len() != 2 {
        return reject("a forfeit spends a connector and one escrow");
    }
    let Some(leaf) = connectors.first() else {
        return reject("a forfeit needs its connector transactions");
    };
    if inputs[0].previous_output.txid != leaf.compute_txid() {
        return reject("the forfeit does not spend the given connector");
    }
    for pair in connectors.windows(2) {
        if pair[0].input.len() != 1
            || pair[0].input[0].previous_output.txid != pair[1].compute_txid()
        {
            return reject("the connector transactions do not form a chain");
        }
    }
    let root = connectors.last().expect("checked non-empty");
    if root.input.len() != 1 || root.input[0].previous_output.txid != commitment_txid {
        return reject("the connectors do not descend from the commitment transaction");
    }
    if own_inputs(escrow, forfeit)? != [1] {
        return reject("the forfeit's second input must be this escrow, and only it");
    }
    sighash(escrow, forfeit, 1)
}

/// The inputs of `psbt` that spend this escrow, each through its funding leaf.
fn own_inputs(escrow: &EntryEscrow, psbt: &Psbt) -> Result<Vec<usize>, ArkError> {
    own_inputs_through(escrow, psbt, EscrowPath::Funding)
}

/// The inputs of `psbt` that spend this escrow, each through `path`.
fn own_inputs_through(
    escrow: &EntryEscrow,
    psbt: &Psbt,
    path: EscrowPath,
) -> Result<Vec<usize>, ArkError> {
    let script_pubkey = escrow.script_pubkey();
    let leaf = escrow.script(path);
    let mut own = Vec::new();
    for (index, input) in psbt.inputs.iter().enumerate() {
        let spends_escrow = input
            .witness_utxo
            .as_ref()
            .is_some_and(|utxo| utxo.script_pubkey == script_pubkey);
        if !spends_escrow {
            continue;
        }
        let mut leaves = input.tap_scripts.values();
        match (leaves.next(), leaves.next()) {
            (Some((script, LeafVersion::TapScript)), None) if script == leaf => own.push(index),
            _ => return reject("an escrow input is not spent through the expected leaf"),
        }
    }
    Ok(own)
}

/// The BIP341 script-path sighash, `SIGHASH_DEFAULT`, for spending `index` through the funding leaf.
fn sighash(escrow: &EntryEscrow, psbt: &Psbt, index: usize) -> Result<[u8; 32], ArkError> {
    sighash_through(escrow, psbt, index, EscrowPath::Funding)
}

/// The BIP341 script-path sighash, `SIGHASH_DEFAULT`, for spending `index` through `path`.
fn sighash_through(
    escrow: &EntryEscrow,
    psbt: &Psbt,
    index: usize,
    path: EscrowPath,
) -> Result<[u8; 32], ArkError> {
    let prevouts = psbt
        .inputs
        .iter()
        .map(|input| {
            input
                .witness_utxo
                .clone()
                .ok_or_else(|| ArkError("every input needs its witness UTXO".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let leaf_hash = TapLeafHash::from_script(escrow.script(path), LeafVersion::TapScript);
    let sighash = SighashCache::new(&psbt.unsigned_tx)
        .taproot_script_spend_signature_hash(
            index,
            &Prevouts::All(&prevouts),
            leaf_hash,
            TapSighashType::Default,
        )
        .map_err(|e| ArkError(e.to_string()))?;
    Ok(sighash.to_byte_array())
}

fn psbt(hex_psbt: &str) -> Result<Psbt, ArkError> {
    let bytes = hex::decode(hex_psbt).map_err(|e| ArkError(e.to_string()))?;
    Psbt::deserialize(&bytes).map_err(|e| ArkError(e.to_string()))
}

/// Hex-encode a PSBT for [`ArkEscrowSpend`].
pub fn psbt_hex(psbt: &Psbt) -> String {
    hex::encode(psbt.serialize())
}

#[cfg(test)]
mod refund_tests {
    use super::*;
    use crate::authorization::ArkEscrowPolicy;
    use coordinator_ark_escrow::{EscrowTerms, RelativeTimelock, SwapTerms};
    use dlctix::bitcoin::transaction::Version;
    use dlctix::bitcoin::{Amount, Sequence, TxIn, Txid};

    const REFUND_AT: u32 = 1_790_000_000;
    const VALUE: Amount = Amount::from_sat(50_000);
    /// Stands in for the Arkade server's checkpoint exit script.
    const EXIT_SCRIPT: &str =
        "20aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaac";

    fn xonly(byte: u8) -> XOnlyPublicKey {
        let secp = dlctix::bitcoin::key::Secp256k1::new();
        dlctix::bitcoin::secp256k1::SecretKey::from_slice(&[byte; 32])
            .unwrap()
            .x_only_public_key(&secp)
            .0
    }

    fn escrow() -> EntryEscrow {
        EntryEscrow::new(EscrowTerms {
            player: xonly(14),
            coordinator: xonly(18),
            server: xonly(21),
            refund_locktime: LockTime::from_consensus(REFUND_AT),
            exit_delay: RelativeTimelock::Seconds(2048),
            unilateral_refund_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
        })
        .unwrap()
    }

    fn swap_for(player: u8) -> RefundSwap {
        RefundSwap::new(SwapTerms {
            player: xonly(player),
            swapper: xonly(30),
            server: xonly(21),
            payment_hash: [5u8; 32],
            deadline: LockTime::from_consensus(REFUND_AT + 3_600),
            exit_delay: RelativeTimelock::Seconds(2048),
            unilateral_reclaim_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
        })
        .unwrap()
    }

    fn policy(max_refund_fee_sats: u64) -> ArkEscrowPolicy {
        ArkEscrowPolicy {
            escrow_tap_tree: hex::encode(escrow().vtxo_script().encode_tap_tree()),
            max_fee_sats: 500,
            max_refund_fee_sats,
            checkpoint_exit_script: EXIT_SCRIPT.into(),
        }
    }

    fn exit_script() -> ScriptBuf {
        ScriptBuf::from_bytes(hex::decode(EXIT_SCRIPT).unwrap())
    }

    fn anchor() -> TxOut {
        TxOut {
            value: Amount::ZERO,
            script_pubkey: coordinator_ark_escrow::anchor_script_pubkey(),
        }
    }

    /// One transaction of an offchain spend: `prevout` in, `outputs` out, spending `leaf`.
    fn offchain_tx(
        escrow: &EntryEscrow,
        prevout: (OutPoint, TxOut),
        leaf: EscrowPath,
        outputs: Vec<TxOut>,
        lock_time: LockTime,
    ) -> Psbt {
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: Version::non_standard(3),
            lock_time,
            input: vec![TxIn {
                previous_output: prevout.0,
                sequence: Sequence::ENABLE_LOCKTIME_NO_RBF,
                ..Default::default()
            }],
            output: outputs,
        })
        .unwrap();
        psbt.inputs[0].witness_utxo = Some(prevout.1);
        psbt.inputs[0].tap_scripts.insert(
            escrow.control_block(leaf),
            (escrow.script(leaf).clone(), LeafVersion::TapScript),
        );
        psbt
    }

    /// A refund of the whole escrow into `swap`, as ark-core would build it.
    fn refund(escrow: &EntryEscrow, swap: &RefundSwap) -> RefundTransactions {
        refund_paying(
            escrow,
            vec![
                TxOut {
                    value: VALUE,
                    script_pubkey: swap.script_pubkey(),
                },
                anchor(),
            ],
        )
    }

    /// A refund whose Ark transaction pays `outputs`.
    fn refund_paying(escrow: &EntryEscrow, outputs: Vec<TxOut>) -> RefundTransactions {
        let checkpoint_output = TxOut {
            value: VALUE,
            script_pubkey: coordinator_ark_escrow::checkpoint_script_pubkey(
                escrow.script(EscrowPath::Refund),
                &exit_script(),
            )
            .unwrap(),
        };
        let checkpoint = offchain_tx(
            escrow,
            (
                OutPoint::new(Txid::from_byte_array([7u8; 32]), 0),
                TxOut {
                    value: VALUE,
                    script_pubkey: escrow.script_pubkey(),
                },
            ),
            EscrowPath::Refund,
            vec![checkpoint_output.clone(), anchor()],
            LockTime::from_consensus(REFUND_AT),
        );
        let ark = offchain_tx(
            escrow,
            (
                OutPoint::new(checkpoint.unsigned_tx.compute_txid(), 0),
                checkpoint_output,
            ),
            EscrowPath::Refund,
            outputs,
            LockTime::from_consensus(REFUND_AT),
        );
        RefundTransactions { ark, checkpoint }
    }

    fn spend(
        escrow: &EntryEscrow,
        swap: &RefundSwap,
        refund: &RefundTransactions,
        purpose: RefundPurpose,
    ) -> Result<RefundSpend, ArkError> {
        refund_spend(escrow, swap, &policy(100), refund, purpose)
    }

    #[test]
    fn each_transaction_of_the_refund_signs_its_own_digest() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let refund = refund(&escrow, &swap);
        let checkpoint = spend(&escrow, &swap, &refund, RefundPurpose::Checkpoint).unwrap();
        let ark = spend(&escrow, &swap, &refund, RefundPurpose::ArkTransaction).unwrap();
        assert_eq!(checkpoint.value_sats, VALUE.to_sat());
        assert_eq!(ark.value_sats, VALUE.to_sat());
        assert_ne!(checkpoint.digests, ark.digests);
        assert_eq!(
            ark.digests.len(),
            1,
            "one input of one transaction at a time"
        );
    }

    fn register(onchain: &str, expire_at: u64) -> String {
        format!(
            r#"{{"type":"register","onchain_output_indexes":[{onchain}],"valid_at":{},"expire_at":{expire_at},"cosigners_public_keys":["02{}"]}}"#,
            expire_at - 120,
            "7b".repeat(32),
        )
    }

    /// A refund's intent proof: the message input and the escrow, both through `leaf`, paying
    /// `outputs`.
    fn intent(
        escrow: &EntryEscrow,
        message: &str,
        leaf: EscrowPath,
        outputs: Vec<TxOut>,
        lock_time: LockTime,
    ) -> Psbt {
        let spent = [
            intent_message_outpoint(message, escrow.script_pubkey()),
            OutPoint::new(Txid::from_byte_array([7u8; 32]), 0),
        ];
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: Version::TWO,
            lock_time,
            input: spent
                .into_iter()
                .map(|previous_output| TxIn {
                    previous_output,
                    sequence: Sequence::ENABLE_LOCKTIME_NO_RBF,
                    ..Default::default()
                })
                .collect(),
            output: outputs,
        })
        .unwrap();
        for (input, value) in psbt.inputs.iter_mut().zip([Amount::ZERO, VALUE]) {
            input.witness_utxo = Some(TxOut {
                value,
                script_pubkey: escrow.script_pubkey(),
            });
            input.tap_scripts.insert(
                escrow.control_block(leaf),
                (escrow.script(leaf).clone(), LeafVersion::TapScript),
            );
        }
        psbt
    }

    fn pays(script_pubkey: ScriptBuf, value: Amount) -> Vec<TxOut> {
        vec![TxOut {
            value,
            script_pubkey,
        }]
    }

    /// A refund intent paying the whole escrow to `swap`, after the refund locktime.
    fn refund_intent(escrow: &EntryEscrow, swap: &RefundSwap, message: &str) -> Psbt {
        intent(
            escrow,
            message,
            EscrowPath::Refund,
            pays(swap.script_pubkey(), VALUE),
            LockTime::from_consensus(REFUND_AT),
        )
    }

    #[test]
    fn a_refund_in_a_batch_signs_both_inputs_of_a_proof_that_pays_the_swap_alone() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let message = register("", 1_790_000_600);
        let proof = refund_intent(&escrow, &swap, &message);
        let spend = refund_intent_spend(&escrow, &swap, &proof, &message).unwrap();
        assert_eq!(spend.value_sats, VALUE.to_sat());
        let [(0, message_input), (1, escrow_input)] = spend.digests.as_slice() else {
            panic!("the message input and the escrow are signed: {spend:?}");
        };
        assert_ne!(message_input, escrow_input);

        // The same refund, carried as a spend with the swap's tap tree.
        let carried = ArkEscrowSpend::RefundIntent {
            proof_psbt: psbt_hex(&proof),
            message: message.clone(),
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        };
        let (_, from) = refund_from(&escrow, &policy(100), &carried).unwrap();
        assert_eq!(from, spend);
        check_refund_intent_fresh(&escrow, &carried, 1_790_000_500).unwrap();
        // Expired, or valid for longer than a batch needs.
        assert!(check_refund_intent_fresh(&escrow, &carried, 1_790_000_600).is_err());
        // Before the escrow's refund locktime, which the server does not check for a swept
        // VTXO, whatever the proof's own locktime says.
        let early = register("", u64::from(REFUND_AT) + 10);
        let early = ArkEscrowSpend::RefundIntent {
            proof_psbt: psbt_hex(&refund_intent(&escrow, &swap, &early)),
            message: early,
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        };
        assert!(refund_from(&escrow, &policy(100), &early).is_ok());
        assert!(check_refund_intent_fresh(&escrow, &early, u64::from(REFUND_AT) - 60).is_err());
        check_refund_intent_fresh(&escrow, &early, u64::from(REFUND_AT)).unwrap();
        let too_long = register("", 1_790_000_600 + 3_600);
        let too_long = ArkEscrowSpend::RefundIntent {
            proof_psbt: psbt_hex(&refund_intent(&escrow, &swap, &too_long)),
            message: too_long,
            swap_tap_tree: hex::encode(swap.vtxo_script().encode_tap_tree()),
        };
        assert!(check_refund_intent_fresh(&escrow, &too_long, 1_790_000_500).is_err());
    }

    #[test]
    fn a_refund_in_a_batch_is_refused_unless_it_pays_the_whole_escrow_to_the_swap_as_a_vtxo() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let message = register("", 1_790_000_600);
        let at = LockTime::from_consensus(REFUND_AT);
        let refused = |proof: &Psbt, message: &str| {
            refund_intent_spend(&escrow, &swap, proof, message).is_err()
        };
        let paying = |outputs| intent(&escrow, &message, EscrowPath::Refund, outputs, at);

        // Less than the escrow, another script, or a second output beside the swap.
        assert!(refused(
            &paying(pays(swap.script_pubkey(), VALUE - Amount::from_sat(1))),
            &message
        ));
        assert!(refused(
            &paying(pays(escrow.script_pubkey(), VALUE)),
            &message
        ));
        let mut split = pays(swap.script_pubkey(), VALUE - Amount::from_sat(1_000));
        split.extend(pays(exit_script(), Amount::from_sat(1_000)));
        assert!(refused(&paying(split), &message));

        // An on-chain output to the swap's script: nothing could spend it collaboratively.
        let onchain = register("0", 1_790_000_600);
        assert!(refused(&refund_intent(&escrow, &swap, &onchain), &onchain));

        // Another message than the proof commits to, and one that is not a register.
        let proof = refund_intent(&escrow, &swap, &message);
        assert!(refused(&proof, &register("", 1_790_000_601)));
        let delete = r#"{"type":"delete","expire_at":1790000600}"#;
        assert!(refused(&refund_intent(&escrow, &swap, delete), delete));
        let extra = message.replace("}", r#","note":1}"#);
        assert!(refused(&refund_intent(&escrow, &swap, &extra), &extra));

        // Before the refund locktime, through the funding leaf, or with a final input.
        let early = LockTime::from_consensus(REFUND_AT - 1);
        assert!(refused(
            &intent(
                &escrow,
                &message,
                EscrowPath::Refund,
                pays(swap.script_pubkey(), VALUE),
                early
            ),
            &message
        ));
        assert!(refused(
            &intent(
                &escrow,
                &message,
                EscrowPath::Funding,
                pays(swap.script_pubkey(), VALUE),
                at
            ),
            &message
        ));
        let mut final_input = refund_intent(&escrow, &swap, &message);
        final_input.unsigned_tx.input[1].sequence = Sequence::MAX;
        assert!(refused(&final_input, &message));

        // Another escrow beside this one, or another player's swap.
        let mut crowded = refund_intent(&escrow, &swap, &message);
        crowded.unsigned_tx.input.push(TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([8u8; 32]), 0),
            sequence: Sequence::ENABLE_LOCKTIME_NO_RBF,
            ..Default::default()
        });
        crowded.inputs.push(crowded.inputs[1].clone());
        assert!(refused(&crowded, &message));
        let other = swap_for(15);
        assert!(refund_intent_spend(
            &escrow,
            &other,
            &refund_intent(&escrow, &other, &message),
            &message
        )
        .is_err());
    }

    #[test]
    fn the_checkpoint_must_pay_the_server_script_the_player_consented_to() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let mut elsewhere = refund(&escrow, &swap);
        elsewhere.checkpoint.unsigned_tx.output[0].script_pubkey = escrow.script_pubkey();
        assert!(spend(&escrow, &swap, &elsewhere, RefundPurpose::Checkpoint).is_err());
        // A checkpoint built for another server's exit script is a different output.
        let other_server = ArkEscrowPolicy {
            checkpoint_exit_script: "51".into(),
            ..policy(100)
        };
        assert!(refund_spend(
            &escrow,
            &swap,
            &other_server,
            &refund(&escrow, &swap),
            RefundPurpose::Checkpoint,
        )
        .is_err());
    }

    #[test]
    fn the_ark_transaction_must_spend_this_refunds_checkpoint() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let mut detached = refund(&escrow, &swap);
        detached.ark.unsigned_tx.input[0].previous_output =
            OutPoint::new(Txid::from_byte_array([8u8; 32]), 0);
        assert!(spend(&escrow, &swap, &detached, RefundPurpose::ArkTransaction).is_err());
        assert!(spend(&escrow, &swap, &detached, RefundPurpose::Checkpoint).is_err());
    }

    #[test]
    fn both_transactions_wait_for_the_escrow_locktime() {
        let (escrow, swap) = (escrow(), swap_for(14));
        for early in [RefundPurpose::ArkTransaction, RefundPurpose::Checkpoint] {
            let mut refund = refund(&escrow, &swap);
            let at = LockTime::from_consensus(REFUND_AT - 1);
            match early {
                RefundPurpose::ArkTransaction => refund.ark.unsigned_tx.lock_time = at,
                RefundPurpose::Checkpoint => refund.checkpoint.unsigned_tx.lock_time = at,
            }
            assert!(spend(&escrow, &swap, &refund, RefundPurpose::Checkpoint).is_err());
        }
    }

    #[test]
    fn a_final_input_would_disable_the_locktime() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let mut spendable_now = refund(&escrow, &swap);
        spendable_now.checkpoint.unsigned_tx.input[0].sequence = Sequence::MAX;
        assert!(spend(&escrow, &swap, &spendable_now, RefundPurpose::Checkpoint).is_err());
    }

    #[test]
    fn nothing_may_be_withheld_or_paid_elsewhere() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let short = refund_paying(
            &escrow,
            vec![
                TxOut {
                    value: VALUE - Amount::from_sat(1_000),
                    script_pubkey: swap.script_pubkey(),
                },
                anchor(),
            ],
        );
        assert!(spend(&escrow, &swap, &short, RefundPurpose::ArkTransaction).is_err());

        let elsewhere = refund_paying(
            &escrow,
            vec![
                TxOut {
                    value: VALUE,
                    script_pubkey: escrow.script_pubkey(),
                },
                anchor(),
            ],
        );
        assert!(spend(&escrow, &swap, &elsewhere, RefundPurpose::ArkTransaction).is_err());

        // Change back to the coordinator, alongside the swap, is still withholding.
        let split = refund_paying(
            &escrow,
            vec![
                TxOut {
                    value: VALUE - Amount::from_sat(1_000),
                    script_pubkey: swap.script_pubkey(),
                },
                TxOut {
                    value: Amount::from_sat(1_000),
                    script_pubkey: escrow.script_pubkey(),
                },
                anchor(),
            ],
        );
        assert!(spend(&escrow, &swap, &split, RefundPurpose::ArkTransaction).is_err());
    }

    #[test]
    fn the_swap_must_be_this_players() {
        let escrow = escrow();
        let other = swap_for(15);
        assert!(spend(
            &escrow,
            &other,
            &refund(&escrow, &other),
            RefundPurpose::Checkpoint
        )
        .is_err());
    }

    #[test]
    fn a_refund_spends_this_escrow_alone_through_its_refund_leaf() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let mut funding_leaf = refund(&escrow, &swap);
        funding_leaf.checkpoint.inputs[0].tap_scripts.clear();
        funding_leaf.checkpoint.inputs[0].tap_scripts.insert(
            escrow.control_block(EscrowPath::Funding),
            (
                escrow.script(EscrowPath::Funding).clone(),
                LeafVersion::TapScript,
            ),
        );
        assert!(spend(&escrow, &swap, &funding_leaf, RefundPurpose::Checkpoint).is_err());

        let mut two_inputs = refund(&escrow, &swap);
        two_inputs.checkpoint.unsigned_tx.input.push(TxIn {
            previous_output: OutPoint::new(Txid::from_byte_array([9u8; 32]), 0),
            sequence: Sequence::ENABLE_LOCKTIME_NO_RBF,
            ..Default::default()
        });
        two_inputs.checkpoint.inputs.push(Default::default());
        assert!(spend(&escrow, &swap, &two_inputs, RefundPurpose::Checkpoint).is_err());
    }

    #[test]
    fn the_swap_keeps_no_more_than_the_player_allowed() {
        let (escrow, swap) = (escrow(), swap_for(14));
        let refund = refund(&escrow, &swap);
        let spend = spend(&escrow, &swap, &refund, RefundPurpose::Checkpoint).unwrap();
        assert_eq!(
            refund_invoice_sats(&spend, 100, &policy(100)).unwrap(),
            VALUE.to_sat() - 100
        );
        assert!(refund_invoice_sats(&spend, 101, &policy(100)).is_err());
        // A fee that leaves the player nothing is refused even under a generous cap.
        assert!(refund_invoice_sats(&spend, VALUE.to_sat(), &policy(u64::MAX)).is_err());
    }

    #[test]
    fn the_swap_commits_to_the_invoice_the_player_is_paid_with() {
        let swap = swap_for(14);
        assert!(check_refund_invoice(&swap, [5u8; 32]).is_ok());
        assert!(check_refund_invoice(&swap, [6u8; 32]).is_err());
    }

    #[test]
    fn a_refund_holds_the_money_only_inside_its_window() {
        let swap = swap_for(14);
        // The swap's deadline is an hour after REFUND_AT, so move `now` to put that hour
        // outside each end of the window.
        let deadline_too_soon = REFUND_AT + 3_600 - MIN_REFUND_DEADLINE_SECS + 1;
        assert!(check_refund_deadline(&swap, deadline_too_soon).is_err());
        let deadline_too_far_out = REFUND_AT + 3_600 - MAX_REFUND_DEADLINE_SECS - 1;
        assert!(check_refund_deadline(&swap, deadline_too_far_out).is_err());
        assert!(check_refund_deadline(&swap, REFUND_AT).is_ok());
    }
}

#[cfg(test)]
mod intent_delete_tests {
    use super::*;
    use coordinator_ark_escrow::{EscrowTerms, RelativeTimelock};

    const EXPIRE_AT: u64 = 1_790_000_600;

    fn xonly(byte: u8) -> XOnlyPublicKey {
        let secp = dlctix::bitcoin::key::Secp256k1::new();
        dlctix::bitcoin::secp256k1::SecretKey::from_slice(&[byte; 32])
            .unwrap()
            .x_only_public_key(&secp)
            .0
    }

    fn escrow(player: u8) -> EntryEscrow {
        EntryEscrow::new(EscrowTerms {
            player: xonly(player),
            coordinator: xonly(18),
            server: xonly(21),
            refund_locktime: LockTime::from_consensus(1_790_000_000),
            exit_delay: RelativeTimelock::Seconds(2048),
            unilateral_refund_delay: RelativeTimelock::Seconds(2048 + 512 * 100),
        })
        .unwrap()
    }

    fn message(expire_at: u64) -> String {
        format!(r#"{{"type":"delete","expire_at":{expire_at}}}"#)
    }

    fn pays_nothing() -> Vec<TxOut> {
        vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::new_op_return([]),
        }]
    }

    fn funding_leaf(psbt: &mut Psbt, index: usize, escrow: &EntryEscrow) {
        psbt.inputs[index].tap_scripts.insert(
            escrow.control_block(EscrowPath::Funding),
            (
                escrow.script(EscrowPath::Funding).clone(),
                LeafVersion::TapScript,
            ),
        );
    }

    /// A proof over `escrows` proving `message` and paying `outputs`, shaped as ark-core builds
    /// one: input 0 spends the message's output, locked like the first escrow.
    fn proof(escrows: &[&EntryEscrow], message: &str, outputs: Vec<TxOut>) -> Psbt {
        let first = escrows[0];
        let input = |previous_output| TxIn {
            previous_output,
            sequence: Sequence::from_512_second_intervals(4),
            ..Default::default()
        };
        let message_outpoint = intent_message_outpoint(message, first.script_pubkey());
        let mut psbt =
            Psbt::from_unsigned_tx(Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: std::iter::once(input(message_outpoint))
                    .chain((1..=escrows.len()).map(|index| {
                        input(OutPoint::new(Txid::from_byte_array([index as u8; 32]), 0))
                    }))
                    .collect(),
                output: outputs,
            })
            .unwrap();
        psbt.inputs[0].witness_utxo = Some(TxOut {
            value: Amount::ZERO,
            script_pubkey: first.script_pubkey(),
        });
        funding_leaf(&mut psbt, 0, first);
        for (index, escrow) in escrows.iter().enumerate() {
            psbt.inputs[index + 1].witness_utxo = Some(TxOut {
                value: Amount::from_sat(5_500),
                script_pubkey: escrow.script_pubkey(),
            });
            funding_leaf(&mut psbt, index + 1, escrow);
        }
        psbt
    }

    fn spend(proof: &Psbt, message: &str) -> ArkEscrowSpend {
        ArkEscrowSpend::DeleteIntent {
            proof_psbt: psbt_hex(proof),
            message: message.into(),
        }
    }

    fn indexes(escrow: &EntryEscrow, spend: &ArkEscrowSpend) -> Result<Vec<usize>, ArkError> {
        intent_delete_digests(escrow, spend)
            .map(|digests| digests.into_iter().map(|(index, _)| index).collect())
    }

    #[test]
    fn each_escrow_signs_its_own_inputs_of_a_delete_proof() {
        let (first, second) = (escrow(14), escrow(15));
        let message = message(EXPIRE_AT);
        let delete = spend(
            &proof(&[&first, &second], &message, pays_nothing()),
            &message,
        );
        assert_eq!(indexes(&first, &delete).unwrap(), vec![0, 1]);
        assert_eq!(indexes(&second, &delete).unwrap(), vec![2]);
        assert!(indexes(&escrow(16), &delete).is_err(), "not this escrow's");
    }

    #[test]
    fn a_delete_proof_pays_nothing() {
        let escrow = escrow(14);
        let message = message(EXPIRE_AT);
        let paying = |outputs: Vec<TxOut>| spend(&proof(&[&escrow], &message, outputs), &message);
        let to_pool = TxOut {
            value: Amount::from_sat(5_000),
            script_pubkey: escrow.script_pubkey(),
        };
        assert!(indexes(&escrow, &paying(vec![to_pool.clone()])).is_err());
        let valued_op_return = TxOut {
            value: Amount::from_sat(1),
            ..pays_nothing()[0].clone()
        };
        assert!(indexes(&escrow, &paying(vec![valued_op_return])).is_err());
        let mut and_more = pays_nothing();
        and_more.push(to_pool);
        assert!(indexes(&escrow, &paying(and_more)).is_err());
        assert!(indexes(&escrow, &paying(Vec::new())).is_err());
        assert!(indexes(&escrow, &paying(pays_nothing())).is_ok());
    }

    #[test]
    fn a_delete_proof_proves_a_delete_message_and_nothing_else() {
        let escrow = escrow(14);
        // A proof committed to a registration, even one that pays nothing, is not a delete.
        let register = r#"{"type":"register","onchain_output_indexes":[],"valid_at":1790000000,"expire_at":1790000600,"cosigners_public_keys":[]}"#;
        let registering = proof(&[&escrow], register, pays_nothing());
        assert!(indexes(&escrow, &spend(&registering, register)).is_err());
        assert!(indexes(&escrow, &spend(&registering, &message(EXPIRE_AT))).is_err());

        // The message must be the one the proof commits to.
        let delete = proof(&[&escrow], &message(EXPIRE_AT), pays_nothing());
        assert!(indexes(&escrow, &spend(&delete, &message(EXPIRE_AT + 1))).is_err());

        // And encoded exactly as the server encodes it.
        let spaced = r#"{"type": "delete", "expire_at": 1790000600}"#;
        let spaced_proof = proof(&[&escrow], spaced, pays_nothing());
        assert!(indexes(&escrow, &spend(&spaced_proof, spaced)).is_err());
        let extra = r#"{"type":"delete","expire_at":1790000600,"valid_at":0}"#;
        let extra_proof = proof(&[&escrow], extra, pays_nothing());
        assert!(indexes(&escrow, &spend(&extra_proof, extra)).is_err());
    }

    #[test]
    fn a_delete_proof_is_signed_only_while_it_is_fresh() {
        let escrow = escrow(14);
        let message = message(EXPIRE_AT);
        let delete = spend(&proof(&[&escrow], &message, pays_nothing()), &message);
        assert!(check_intent_delete_fresh(&delete, EXPIRE_AT - 120).is_ok());
        assert!(check_intent_delete_fresh(&delete, EXPIRE_AT).is_err());
        let too_long = EXPIRE_AT - MAX_DELETE_INTENT_LIFETIME_SECS - 1;
        assert!(check_intent_delete_fresh(&delete, too_long).is_err());
        // Other spends carry no such message.
        let intent = ArkEscrowSpend::IntentProof {
            proof_psbt: psbt_hex(&proof(&[&escrow], &message, pays_nothing())),
        };
        assert!(check_intent_delete_fresh(&intent, EXPIRE_AT).is_ok());
    }

    #[test]
    fn existing_spends_keep_their_encoding() {
        let intent = ArkEscrowSpend::IntentProof {
            proof_psbt: "00".into(),
        };
        assert_eq!(
            serde_json::to_string(&intent).unwrap(),
            r#"{"kind":"intent_proof","proof_psbt":"00"}"#
        );
        let delete = ArkEscrowSpend::DeleteIntent {
            proof_psbt: "00".into(),
            message: "{}".into(),
        };
        assert_eq!(
            serde_json::to_string(&delete).unwrap(),
            r#"{"kind":"delete_intent","proof_psbt":"00","message":"{}"}"#
        );
    }

    #[test]
    fn check_refund_timelocks_rejects_mismatched_exit_and_excessive_reclaim_delays() {
        let e = escrow(20);
        let mk_swap = |exit_delay, unilateral_reclaim_delay| {
            RefundSwap::new(coordinator_ark_escrow::SwapTerms {
                player: e.terms().player,
                swapper: xonly(22),
                server: e.terms().server,
                payment_hash: [0x11; 32],
                deadline: LockTime::Seconds(
                    dlctix::bitcoin::absolute::Time::from_consensus(1_790_003_600).unwrap(),
                ),
                unilateral_reclaim_delay,
                exit_delay,
            })
            .unwrap()
        };
        let valid = mk_swap(
            e.terms().exit_delay,
            coordinator_ark_escrow::RelativeTimelock::Seconds(10 * 512),
        );
        assert!(check_refund_timelocks(&e, &valid).is_ok());

        let wrong_exit = mk_swap(
            coordinator_ark_escrow::RelativeTimelock::Blocks(1),
            coordinator_ark_escrow::RelativeTimelock::Blocks(2),
        );
        assert!(check_refund_timelocks(&e, &wrong_exit).is_err());

        let year_long_reclaim = mk_swap(
            e.terms().exit_delay,
            coordinator_ark_escrow::RelativeTimelock::Seconds(33_553_920),
        );
        assert!(check_refund_timelocks(&e, &year_long_reclaim).is_err());
    }
}
