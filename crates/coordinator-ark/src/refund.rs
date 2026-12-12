//! Refunding an entry escrow whose competition never kicked off.
//!
//! The escrow moves offchain to a swap VTXO, which pays the player's Lightning Address. That
//! takes two transactions, as every Arkade offchain spend does: a checkpoint transaction spends
//! the escrow through its refund leaf, and an Ark transaction spends the checkpoint output and
//! pays the swap. Keymeld signs the Ark transaction, the server co-signs it, and Keymeld then
//! signs the checkpoint.
//!
//! Nothing is withheld here. The swap receives the whole VTXO, and the swap service takes its
//! fee on the Lightning side by paying an invoice smaller than the VTXO it claims.

use ark_core::send::{
    build_offchain_transactions, sign_ark_transaction, sign_checkpoint_transaction, SendReceiver,
    VtxoInput,
};
use ark_core::ArkAddress;
use bitcoin::hashes::Hash;
use bitcoin::key::Secp256k1;
use bitcoin::secp256k1::Message;
use bitcoin::sighash::{Prevouts, SighashCache};
use bitcoin::{Amount, OutPoint, Psbt, TapLeafHash, TapSighashType, XOnlyPublicKey};
use coordinator_ark_escrow::{EntryEscrow, EscrowPath, RefundSwap};

use crate::{Error, OffchainSubmission};

/// A refund's unsigned transactions, in the order they are signed.
#[derive(Debug, Clone)]
pub struct RefundTransactions {
    /// Spends the checkpoint output and pays the swap. Signed first, then co-signed by the server.
    pub ark: Psbt,
    /// Spends the escrow. Signed once the server has co-signed the Ark transaction.
    pub checkpoint: Psbt,
}

/// Put the player's signature on a refund's Ark transaction, verifying it against the PSBT's
/// actual tapscript sighash before attaching.
pub fn sign_refund_ark_tx(
    ark_tx: &mut Psbt,
    player: XOnlyPublicKey,
    signature: [u8; 64],
) -> Result<(), Error> {
    let sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&signature)
        .map_err(|error| Error::InvalidPool(format!("invalid refund signature: {error}")))?;
    sign_ark_transaction(
        |_, msg| {
            Secp256k1::verification_only()
                .verify_schnorr(&sig, &msg, &player)
                .map_err(|error| {
                    ark_core::Error::ad_hoc(format!(
                        "refund ark signature does not match sighash: {error}"
                    ))
                })?;
            Ok(vec![(sig, player)])
        },
        ark_tx,
        0,
    )
    .map_err(|error| Error::InvalidPool(format!("cannot place the refund signature: {error}")))
}

/// The same, for the checkpoint transaction: verifies `signature` against the checkpoint's
/// computed tapscript sighash before inserting it.
pub fn sign_refund_checkpoint(
    checkpoint: &mut Psbt,
    player: XOnlyPublicKey,
    signature: [u8; 64],
) -> Result<(), Error> {
    let sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&signature)
        .map_err(|error| Error::InvalidPool(format!("invalid refund signature: {error}")))?;
    sign_checkpoint_transaction(
        |_, msg| {
            Secp256k1::verification_only()
                .verify_schnorr(&sig, &msg, &player)
                .map_err(|error| {
                    ark_core::Error::ad_hoc(format!(
                        "refund checkpoint signature does not match sighash: {error}"
                    ))
                })?;
            Ok(vec![(sig, player)])
        },
        checkpoint,
    )
    .map_err(|error| Error::InvalidPool(format!("cannot place the refund signature: {error}")))
}

fn verify_server_signed_psbt(
    server_pk: XOnlyPublicKey,
    expected: &Psbt,
    returned: &Psbt,
    label: &str,
) -> Result<(TapLeafHash, bitcoin::taproot::Signature), Error> {
    if returned.unsigned_tx != expected.unsigned_tx {
        return Err(Error::Protocol(format!(
            "arkd returned a modified {label} transaction; refusing to sign"
        )));
    }
    if expected.inputs.len() != 1 || returned.inputs.len() != 1 {
        return Err(Error::Protocol(format!(
            "unexpected input count in {label} PSBT"
        )));
    }
    let exp_in = &expected.inputs[0];
    let ret_in = &returned.inputs[0];
    if ret_in.witness_utxo != exp_in.witness_utxo {
        return Err(Error::Protocol(format!(
            "arkd modified witness_utxo in {label} PSBT; refusing to sign"
        )));
    }
    if ret_in.tap_scripts != exp_in.tap_scripts {
        return Err(Error::Protocol(format!(
            "arkd modified tap_scripts in {label} PSBT; refusing to sign"
        )));
    }
    let prevout = exp_in
        .witness_utxo
        .as_ref()
        .ok_or_else(|| Error::Protocol(format!("expected {label} PSBT missing witness_utxo")))?;
    let mut leaves = exp_in.tap_scripts.values();
    let (Some((leaf_script, leaf_version)), None) = (leaves.next(), leaves.next()) else {
        return Err(Error::Protocol(format!(
            "expected {label} PSBT must contain exactly one tapscript leaf"
        )));
    };
    let leaf_hash = TapLeafHash::from_script(leaf_script, *leaf_version);
    let sig = ret_in
        .tap_script_sigs
        .get(&(server_pk, leaf_hash))
        .copied()
        .ok_or_else(|| {
            Error::Protocol(format!("arkd did not countersign the {label} transaction"))
        })?;
    if sig.sighash_type != TapSighashType::Default {
        return Err(Error::Protocol(format!(
            "arkd signed {label} with unexpected sighash type {:?}",
            sig.sighash_type
        )));
    }
    let mut cache = SighashCache::new(&expected.unsigned_tx);
    let sighash = cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(std::slice::from_ref(prevout)),
            leaf_hash,
            TapSighashType::Default,
        )
        .map_err(|e| Error::Protocol(format!("compute {label} sighash: {e}")))?;
    Secp256k1::verification_only()
        .verify_schnorr(
            &sig.signature,
            &Message::from_digest(*sighash.as_byte_array()),
            &server_pk,
        )
        .map_err(|e| Error::Protocol(format!("invalid arkd signature on {label}: {e}")))?;
    Ok((leaf_hash, sig))
}

/// Verify that the server's `submit_offchain` response matches `built` and carries valid BIP-340
/// Schnorr signatures from `server_pk` on BOTH the Ark transaction and the checkpoint transaction.
///
/// Returns a clone of `built.checkpoint` carrying ONLY the verified server signature so no
/// untrusted PSBT modifications from `arkd` can be countersigned.
pub fn verify_server_offchain_submission(
    server_pk: XOnlyPublicKey,
    built: &RefundTransactions,
    submitted: &OffchainSubmission,
) -> Result<Psbt, Error> {
    if submitted.checkpoints.len() != 1 {
        return Err(Error::Protocol(format!(
            "arkd returned {} refund checkpoints, expected 1",
            submitted.checkpoints.len()
        )));
    }
    let _ = verify_server_signed_psbt(server_pk, &built.ark, &submitted.ark_tx, "refund ark")?;
    let (cp_leaf_hash, cp_server_sig) = verify_server_signed_psbt(
        server_pk,
        &built.checkpoint,
        &submitted.checkpoints[0],
        "refund checkpoint",
    )?;
    let mut checkpoint = built.checkpoint.clone();
    checkpoint.inputs[0]
        .tap_script_sigs
        .insert((server_pk, cp_leaf_hash), cp_server_sig);
    Ok(checkpoint)
}

/// Build the transactions that refund `escrow`'s VTXO into `swap`.
///
/// `outpoint` and `amount` come from the escrow's VTXO on the server. The refund can only be
/// spent from the escrow's refund locktime, which fixes both transactions' locktimes. The whole
/// VTXO goes to the swap, which is the only payment a verifier will authorize.
pub fn build_refund(
    server: &ark_core::server::Info,
    escrow: &EntryEscrow,
    outpoint: OutPoint,
    amount: Amount,
    swap: &RefundSwap,
) -> Result<RefundTransactions, Error> {
    let swap = &ArkAddress::new(
        server.network,
        escrow.terms().server,
        swap.vtxo_script().output_key(),
    );
    let input = VtxoInput::new(
        escrow.script(EscrowPath::Refund).clone(),
        Some(escrow.terms().refund_locktime),
        escrow.control_block(EscrowPath::Refund),
        escrow.vtxo_script().scripts().to_vec(),
        escrow.script_pubkey(),
        amount,
        outpoint,
        Vec::new(),
    );
    // The swap takes the whole VTXO, so there is no change; the address is required regardless.
    let transactions = build_offchain_transactions(
        &[SendReceiver::bitcoin(*swap, amount)],
        swap,
        &[input],
        server,
    )
    .map_err(|error| Error::InvalidPool(format!("cannot build the refund: {error}")))?;
    let [checkpoint] = transactions.checkpoint_txs.as_slice() else {
        return Err(Error::InvalidPool(
            "a refund spends one escrow, so it has one checkpoint".into(),
        ));
    };
    Ok(RefundTransactions {
        ark: transactions.ark_tx,
        checkpoint: checkpoint.clone(),
    })
}
