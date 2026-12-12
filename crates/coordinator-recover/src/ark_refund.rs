//! I/O-free Arkade escrow refund and expired-escrow batch recovery.
//!
//! Works on both native and `wasm32-unknown-unknown` without pulling in `ark-core` (which depends
//! on `wasm-bindgen`/`js-sys`/`web-sys` on wasm32). All cryptographic primitives come from
//! `bitcoin`, `bech32`, `coordinator-ark-escrow`, and `dlctix::musig2`.
//!
//! Native tests cross-verify every built transaction, BIP-322 intent proof, and MuSig2 batch
//! partial signature against `ark-core`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bech32::{Bech32m, Hrp};
use bitcoin::absolute::LockTime;
use bitcoin::hashes::{sha256, Hash};
use bitcoin::key::{Keypair, PublicKey, Secp256k1, TweakedPublicKey};
use bitcoin::opcodes::all::{OP_CHECKSIG, OP_CSV, OP_DROP, OP_PUSHBYTES_0, OP_PUSHNUM_1};
use bitcoin::psbt::{self, PsbtSighashType};
use bitcoin::secp256k1::{self, Message, SecretKey};
use bitcoin::sighash::{Prevouts, SighashCache};
use bitcoin::taproot::{ControlBlock, LeafVersion, TaprootBuilder, TaprootSpendInfo};
use bitcoin::transaction::Version;
use bitcoin::{
    Amount, Network, OutPoint, Psbt, ScriptBuf, Sequence, TapLeafHash, TapSighashType, Transaction,
    TxIn, TxOut, Txid, Witness, XOnlyPublicKey,
};
use coordinator_ark_escrow::EscrowPath;
use dlctix::musig2::secp::{MaybeScalar, Point, Scalar};
use dlctix::musig2::{
    self, AggNonce, KeyAggContext, NonceSeed, PubNonce, SecNonce, SecNonceBuilder,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::escrow::Escrow;
use crate::inspect::{utc, EscrowState};
use crate::EntryKey;

/// BIP-341 NUMS unspendable internal key used by Arkade for script-only taproot trees.
const UNSPENDABLE_KEY: &str = "0250929b74c1a04954b78b4b6035e97a5e078a5a0f28ec96d547bfee9ace803ac0";
/// PSBT proprietary key `"taptree"` under type 222.
const VTXO_TAPROOT_KEY: [u8; 7] = *b"taptree";
/// PSBT proprietary key `"cosigner"` prefix under type 222.
const VTXO_COSIGNER_PSBT_KEY: [u8; 8] = *b"cosigner";
/// P2A anchor script pubkey (`OP_1 OP_PUSHBYTES_2 0x4e73`).
const ANCHOR_SCRIPT_PUBKEY: [u8; 4] = [0x51, 0x02, 0x4e, 0x73];
/// Default recovery intent lifetime in seconds (matching `KickoffConfig`).
const INTENT_LIFETIME_SECS: u64 = 300;
/// Threshold between block-height and seconds sequence encoding in arkd.
const SEQUENCE_SECONDS_THRESHOLD: i64 = 512;

fn anchor_output() -> TxOut {
    TxOut {
        value: Amount::ZERO,
        script_pubkey: ScriptBuf::from_bytes(ANCHOR_SCRIPT_PUBKEY.to_vec()),
    }
}

/// An Arkade address (`ark1...` on mainnet, `tark1...` on signet/testnet/regtest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArkAddress {
    version: u8,
    hrp: Hrp,
    server: XOnlyPublicKey,
    vtxo_tap_key: TweakedPublicKey,
}

impl ArkAddress {
    pub fn decode(value: &str) -> Result<Self, String> {
        let (hrp, bytes) =
            bech32::decode(value.trim()).map_err(|e| format!("invalid Ark address: {e}"))?;
        if bytes.len() != 65 {
            return Err(format!(
                "invalid Ark address length: expected 65 bytes, got {}",
                bytes.len()
            ));
        }
        let version = bytes[0];
        let server = XOnlyPublicKey::from_slice(&bytes[1..33])
            .map_err(|e| format!("invalid server pubkey in Ark address: {e}"))?;
        let vtxo_tap_key = XOnlyPublicKey::from_slice(&bytes[33..])
            .map_err(|e| format!("invalid vtxo pubkey in Ark address: {e}"))?;
        Ok(Self {
            version,
            hrp,
            server,
            vtxo_tap_key: TweakedPublicKey::dangerous_assume_tweaked(vtxo_tap_key),
        })
    }

    pub fn encode(&self) -> String {
        let mut bytes = [0u8; 65];
        bytes[0] = self.version;
        bytes[1..33].copy_from_slice(&self.server.serialize());
        bytes[33..].copy_from_slice(&self.vtxo_tap_key.serialize());
        bech32::encode::<Bech32m>(self.hrp, &bytes).expect("valid ark address encoding")
    }

    pub fn hrp(&self) -> &str {
        self.hrp.as_str()
    }

    pub fn server(&self) -> XOnlyPublicKey {
        self.server
    }

    pub fn to_p2tr_script_pubkey(&self) -> ScriptBuf {
        ScriptBuf::new_p2tr_tweaked(self.vtxo_tap_key)
    }

    pub fn to_sub_dust_script_pubkey(&self) -> ScriptBuf {
        ScriptBuf::new_op_return(self.vtxo_tap_key.serialize())
    }

    pub fn require_network(&self, network: Network) -> Result<(), String> {
        let expected = match network {
            Network::Bitcoin => "ark",
            _ => "tark",
        };
        if self.hrp.as_str() != expected {
            return Err(format!(
                "Ark address prefix `{}` does not match network {network} (expected `{expected}1...`)",
                self.hrp
            ));
        }
        Ok(())
    }
}

impl fmt::Display for ArkAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode())
    }
}

fn de_u64_or_str<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("expected unsigned integer")),
        Value::String(s) if s.is_empty() => Ok(0),
        Value::String(s) => s.parse::<u64>().map_err(serde::de::Error::custom),
        Value::Null => Ok(0),
        _ => Err(serde::de::Error::custom("expected integer or string")),
    }
}

fn de_opt_u64_or_str<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let val = Option::<Value>::deserialize(deserializer)?;
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected unsigned integer")),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => s.parse::<u64>().map(Some).map_err(serde::de::Error::custom),
        _ => Err(serde::de::Error::custom("expected integer or string")),
    }
}

fn de_i64_or_str<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| serde::de::Error::custom("expected signed integer")),
        Value::String(s) if s.is_empty() => Ok(0),
        Value::String(s) => s.parse::<i64>().map_err(serde::de::Error::custom),
        Value::Null => Ok(0),
        _ => Err(serde::de::Error::custom("expected integer or string")),
    }
}

/// Subset of `GET /v1/info` needed to build refunds and batch recoveries.
#[derive(Debug, Clone, Deserialize)]
pub struct ArkServerInfo {
    #[serde(alias = "signerPubkey", alias = "signer_pubkey")]
    pub signer_pubkey: String,
    #[serde(default, alias = "forfeitPubkey", alias = "forfeit_pubkey")]
    pub forfeit_pubkey: String,
    #[serde(alias = "checkpointTapscript", alias = "checkpoint_tapscript")]
    pub checkpoint_tapscript: String,
    #[serde(default, deserialize_with = "de_u64_or_str")]
    pub dust: u64,
    #[serde(
        default,
        alias = "vtxoMinAmount",
        alias = "vtxo_min_amount",
        deserialize_with = "de_opt_u64_or_str"
    )]
    pub vtxo_min_amount: Option<u64>,
    #[serde(default)]
    pub digest: String,
}

impl ArkServerInfo {
    pub fn signer_xonly(&self) -> Result<XOnlyPublicKey, String> {
        parse_xonly_pubkey(&self.signer_pubkey, "signerPubkey")
    }

    pub fn forfeit_xonly(&self) -> Result<XOnlyPublicKey, String> {
        let raw = if self.forfeit_pubkey.is_empty() {
            &self.signer_pubkey
        } else {
            &self.forfeit_pubkey
        };
        parse_xonly_pubkey(raw, "forfeitPubkey")
    }

    pub fn checkpoint_script(&self) -> Result<ScriptBuf, String> {
        let bytes = hex::decode(self.checkpoint_tapscript.trim())
            .map_err(|e| format!("invalid checkpointTapscript hex: {e}"))?;
        Ok(ScriptBuf::from_bytes(bytes))
    }

    pub fn dust_amount(&self) -> Amount {
        Amount::from_sat(self.dust)
    }

    pub fn min_vtxo_amount(&self) -> Amount {
        Amount::from_sat(self.vtxo_min_amount.unwrap_or(1).max(1))
    }
}

fn parse_xonly_pubkey(raw: &str, label: &str) -> Result<XOnlyPublicKey, String> {
    let clean = raw.trim();
    if clean.len() == 66 {
        let pk: secp256k1::PublicKey = clean
            .parse()
            .map_err(|e| format!("invalid compressed {label}: {e}"))?;
        Ok(pk.x_only_public_key().0)
    } else {
        clean
            .parse::<XOnlyPublicKey>()
            .map_err(|e| format!("invalid x-only {label}: {e}"))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArkOutpointJson {
    pub txid: String,
    #[serde(default)]
    pub vout: u32,
}

/// One VTXO entry from `GET /v1/indexer/vtxos`.
#[derive(Debug, Clone, Deserialize)]
pub struct ArkVtxo {
    pub outpoint: ArkOutpointJson,
    #[serde(default, deserialize_with = "de_u64_or_str")]
    pub amount: u64,
    #[serde(default, alias = "isSpent", alias = "is_spent")]
    pub is_spent: bool,
    #[serde(default, alias = "isUnrolled", alias = "is_unrolled")]
    pub is_unrolled: bool,
    #[serde(default, alias = "isSwept", alias = "is_swept")]
    pub is_swept: bool,
    #[serde(
        default,
        alias = "expiresAt",
        alias = "expires_at",
        deserialize_with = "de_i64_or_str"
    )]
    pub expires_at: i64,
    #[serde(default, alias = "spentBy", alias = "spent_by")]
    pub spent_by: String,
    #[serde(default, alias = "arkTxid", alias = "ark_txid")]
    pub ark_txid: String,
}

impl ArkVtxo {
    pub fn outpoint(&self) -> Result<OutPoint, String> {
        let txid: Txid = self
            .outpoint
            .txid
            .parse()
            .map_err(|e| format!("invalid VTXO txid: {e}"))?;
        Ok(OutPoint::new(txid, self.outpoint.vout))
    }

    pub fn state(&self, now: u64) -> EscrowState {
        if self.is_spent {
            let by = if !self.ark_txid.is_empty() {
                self.ark_txid.parse().ok()
            } else if !self.spent_by.is_empty() {
                self.spent_by.parse().ok()
            } else {
                None
            };
            EscrowState::Spent { by }
        } else if self.is_unrolled {
            EscrowState::Unrolled
        } else if self.is_swept || self.expires_at <= now as i64 {
            EscrowState::Swept
        } else {
            EscrowState::Live {
                expires_at: self.expires_at,
            }
        }
    }
}

/// Response wrapper for `GET /v1/indexer/vtxos`.
#[derive(Debug, Clone, Deserialize)]
pub struct ArkVtxosResponse {
    #[serde(default)]
    pub vtxos: Vec<ArkVtxo>,
}

/// Find `escrow`'s VTXO in an indexer response and classify its state.
pub fn escrow_state_from_vtxos(escrow: &Escrow, vtxos: &[ArkVtxo], now: u64) -> EscrowState {
    let found = vtxos
        .iter()
        .find(|v| v.outpoint().ok() == Some(escrow.outpoint));
    match found {
        Some(vtxo) => vtxo.state(now),
        None => EscrowState::Unreachable {
            reason: "arkd does not list the escrow VTXO".into(),
        },
    }
}

/// Result of preparing a refund from arkd's `/v1/info` and VTXO state.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RefundPreparation {
    /// Live VTXO: submit the signed Ark tx + unsigned checkpoint PSBT to `POST /v1/tx/submit`.
    Live {
        ark_txid: String,
        signed_ark_tx: String,
        checkpoint_txs: Vec<String>,
        amount_sat: u64,
        destination: String,
    },
    /// Swept/expired VTXO: run the recovery batch flow (`start_batch_recovery`).
    Swept {
        amount_sat: u64,
        destination: String,
    },
}

/// Validate destination, server key, refund locktime, and VTXO state, and build the signed Ark
/// transaction + unsigned checkpoint PSBT for a live VTXO (or report that it needs batch recovery).
pub fn prepare_refund(
    escrow: &Escrow,
    key: &EntryKey,
    network: Network,
    destination: &str,
    info: &ArkServerInfo,
    vtxo: &ArkVtxo,
    now: u64,
) -> Result<RefundPreparation, String> {
    let dest = ArkAddress::decode(destination).map_err(|e| {
        format!(
            "{destination} is not an Ark address ({e}). A live escrow refunds offchain: give an \
             Ark address (`ark1...` or `tark1...`), and offboard from that wallet"
        )
    })?;
    dest.require_network(network)?;

    let server_key = info.signer_xonly()?;
    if server_key != escrow.script.terms().server {
        return Err("arkd signs with another key than the escrow's server".into());
    }
    if vtxo.outpoint()? != escrow.outpoint {
        return Err("the VTXO does not match this entry's escrow outpoint".into());
    }
    if now < escrow.refund_at() {
        return Err(format!(
            "the refund leaf opens at {}",
            utc(escrow.refund_at())
        ));
    }

    match vtxo.state(now) {
        EscrowState::Spent { by } => Err(format!(
            "the escrow is already spent{}",
            by.map(|txid| format!(" by {txid}")).unwrap_or_default()
        )),
        EscrowState::Unrolled => {
            Err("the escrow is unrolled on chain: use unroll to spend it".into())
        }
        EscrowState::Swept => Ok(RefundPreparation::Swept {
            amount_sat: if vtxo.amount > 0 {
                vtxo.amount
            } else {
                escrow.amount.to_sat()
            },
            destination: dest.encode(),
        }),
        EscrowState::Live { .. } | EscrowState::Unreachable { .. } => {
            let amount = Amount::from_sat(vtxo.amount);
            let (ark_psbt, checkpoint_psbt) = build_live_refund_psbts(escrow, amount, dest, info)?;
            let mut signed_ark = ark_psbt;
            sign_psbt_script_input(&mut signed_ark, 0, key.keypair())?;
            let ark_txid = signed_ark.unsigned_tx.compute_txid().to_string();
            Ok(RefundPreparation::Live {
                ark_txid,
                signed_ark_tx: encode_psbt_base64(&signed_ark),
                checkpoint_txs: vec![encode_psbt_base64(&checkpoint_psbt)],
                amount_sat: amount.to_sat(),
                destination: dest.encode(),
            })
        }
    }
}

/// Verify that a server-returned PSBT matches `expected` on transaction structure, witness UTXO,
/// and tapscript leaf, and carries a valid BIP-340 Schnorr signature from `server_pk`. Returns
/// the verified `(leaf_hash, signature)` pair so only the verified server signature is copied onto
/// the locally constructed PSBT before countersigning with the player's `EntryKey`.
fn verify_server_signed_psbt(
    server_pk: XOnlyPublicKey,
    expected: &Psbt,
    returned: &Psbt,
    label: &str,
) -> Result<(bitcoin::taproot::TapLeafHash, bitcoin::taproot::Signature), String> {
    if returned.unsigned_tx != expected.unsigned_tx {
        return Err(format!(
            "arkd returned a modified {label} transaction; refusing to sign"
        ));
    }
    if expected.inputs.len() != 1 || returned.inputs.len() != 1 {
        return Err(format!("unexpected input count in {label} PSBT"));
    }
    let exp_in = &expected.inputs[0];
    let ret_in = &returned.inputs[0];
    if ret_in.witness_utxo != exp_in.witness_utxo {
        return Err(format!(
            "arkd modified witness_utxo in {label} PSBT; refusing to sign"
        ));
    }
    if ret_in.tap_scripts != exp_in.tap_scripts {
        return Err(format!(
            "arkd modified tap_scripts in {label} PSBT; refusing to sign"
        ));
    }
    let prevout = exp_in
        .witness_utxo
        .as_ref()
        .ok_or_else(|| format!("expected {label} PSBT missing witness_utxo"))?;
    let mut leaves = exp_in.tap_scripts.values();
    let (Some((leaf_script, leaf_version)), None) = (leaves.next(), leaves.next()) else {
        return Err(format!(
            "expected {label} PSBT must contain exactly one tapscript leaf"
        ));
    };
    let leaf_hash = bitcoin::taproot::TapLeafHash::from_script(leaf_script, *leaf_version);
    let sig = ret_in
        .tap_script_sigs
        .get(&(server_pk, leaf_hash))
        .copied()
        .ok_or_else(|| format!("arkd did not countersign the {label} transaction"))?;
    if sig.sighash_type != TapSighashType::Default {
        return Err(format!(
            "arkd signed {label} with unexpected sighash type {:?}",
            sig.sighash_type
        ));
    }
    let mut cache = SighashCache::new(&expected.unsigned_tx);
    let sighash = cache
        .taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(std::slice::from_ref(prevout)),
            leaf_hash,
            TapSighashType::Default,
        )
        .map_err(|e| format!("compute {label} sighash: {e}"))?;
    Secp256k1::verification_only()
        .verify_schnorr(
            &sig.signature,
            &Message::from_digest(*sighash.as_byte_array()),
            &server_pk,
        )
        .map_err(|e| format!("invalid arkd signature on {label}: {e}"))?;
    Ok((leaf_hash, sig))
}

/// Verify and countersign the server-signed checkpoint PSBTs returned by `POST /v1/tx/submit` for
/// `POST /v1/tx/finalize`.
///
/// Refuses to sign unless:
/// 1. `returned_ark_tx_b64` matches `expected_ark_tx_b64` and carries a valid signature from the
///    escrow's Arkade server key.
/// 2. Each returned checkpoint PSBT matches the locally constructed `expected_checkpoints_b64`
///    PSBT, spends `escrow.outpoint` via `EscrowPath::Refund`, and carries a valid server
///    signature.
///
/// Only the verified server signature is copied onto the local checkpoint PSBT before signing
/// with `key`.
pub fn sign_refund_checkpoints(
    escrow: &Escrow,
    key: &EntryKey,
    expected_ark_tx_b64: &str,
    returned_ark_tx_b64: &str,
    expected_checkpoints_b64: &[String],
    signed_checkpoints_b64: &[String],
) -> Result<Vec<String>, String> {
    if expected_checkpoints_b64.len() != 1 || signed_checkpoints_b64.len() != 1 {
        return Err(format!(
            "expected 1 refund checkpoint transaction, got {} expected / {} returned",
            expected_checkpoints_b64.len(),
            signed_checkpoints_b64.len()
        ));
    }
    let server_pk = escrow.script.terms().server;
    let expected_ark = decode_psbt_base64(expected_ark_tx_b64)?;
    let returned_ark = decode_psbt_base64(returned_ark_tx_b64)?;
    let _ = verify_server_signed_psbt(server_pk, &expected_ark, &returned_ark, "refund ark")?;

    let expected_cp = decode_psbt_base64(&expected_checkpoints_b64[0])?;
    let returned_cp = decode_psbt_base64(&signed_checkpoints_b64[0])?;
    if expected_cp.unsigned_tx.input.len() != 1
        || expected_cp.unsigned_tx.input[0].previous_output != escrow.outpoint
    {
        return Err("expected refund checkpoint does not spend the escrow outpoint".into());
    }
    let refund_script = escrow.script.script(EscrowPath::Refund);
    let expected_spk = escrow.script.script_pubkey();
    let cp_prevout = expected_cp.inputs[0]
        .witness_utxo
        .as_ref()
        .ok_or("expected refund checkpoint missing witness_utxo")?;
    if cp_prevout.script_pubkey != expected_spk {
        return Err("expected refund checkpoint witness_utxo does not match escrow script".into());
    }
    let mut leaves = expected_cp.inputs[0].tap_scripts.values();
    let (Some((leaf_script, _)), None) = (leaves.next(), leaves.next()) else {
        return Err("expected refund checkpoint must specify a single tapscript leaf".into());
    };
    if leaf_script != refund_script {
        return Err(
            "expected refund checkpoint must spend via the collaborative Refund leaf".into(),
        );
    }

    let (leaf_hash, server_sig) =
        verify_server_signed_psbt(server_pk, &expected_cp, &returned_cp, "refund checkpoint")?;

    let mut verified_cp = expected_cp;
    verified_cp.inputs[0]
        .tap_script_sigs
        .insert((server_pk, leaf_hash), server_sig);
    sign_psbt_script_input(&mut verified_cp, 0, key.keypair())?;
    Ok(vec![encode_psbt_base64(&verified_cp)])
}

/// Build the unsigned Ark and checkpoint PSBTs matching `ark_core::send::build_offchain_transactions`.
pub fn build_live_refund_psbts(
    escrow: &Escrow,
    amount: Amount,
    destination: ArkAddress,
    info: &ArkServerInfo,
) -> Result<(Psbt, Psbt), String> {
    if amount < info.min_vtxo_amount() {
        return Err(format!(
            "output amount {amount} is smaller than minimum {}",
            info.min_vtxo_amount()
        ));
    }
    let checkpoint_exit_script = info.checkpoint_script()?;
    let script = &escrow.script;
    let spend_script = script.script(EscrowPath::Refund).clone();
    let spend_control_block = script.control_block(EscrowPath::Refund);
    let tapscripts = script.vtxo_script().scripts().to_vec();
    let lock_time = script.terms().refund_locktime;
    let sequence = Sequence::ENABLE_LOCKTIME_NO_RBF;

    let (checkpoint_psbt, checkpoint_spend_info) = build_checkpoint_psbt(
        escrow.outpoint,
        amount,
        script.script_pubkey(),
        &spend_script,
        &spend_control_block,
        &tapscripts,
        lock_time,
        sequence,
        &checkpoint_exit_script,
    )?;

    let receiver_spk = if amount >= info.dust_amount() {
        destination.to_p2tr_script_pubkey()
    } else {
        destination.to_sub_dust_script_pubkey()
    };

    let unsigned_ark_tx = Transaction {
        version: Version::non_standard(3),
        lock_time,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: checkpoint_psbt.unsigned_tx.compute_txid(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence,
            witness: Witness::new(),
        }],
        output: vec![
            TxOut {
                value: amount,
                script_pubkey: receiver_spk,
            },
            anchor_output(),
        ],
    };

    let mut ark_psbt = Psbt::from_unsigned_tx(unsigned_ark_tx)
        .map_err(|e| format!("cannot build Ark PSBT: {e}"))?;
    ark_psbt.inputs[0].witness_utxo = Some(checkpoint_psbt.unsigned_tx.output[0].clone());

    let cp_control_block = checkpoint_spend_info
        .control_block(&(spend_script.clone(), LeafVersion::TapScript))
        .ok_or_else(|| "missing control block for checkpoint spend script".to_owned())?;
    ark_psbt.inputs[0].tap_scripts = BTreeMap::from_iter([(
        cp_control_block,
        (spend_script.clone(), LeafVersion::TapScript),
    )]);

    let cp_taptree = encode_taptree(&[spend_script.clone(), checkpoint_exit_script]);
    ark_psbt.inputs[0].unknown.insert(
        psbt::raw::Key {
            type_value: 222,
            key: VTXO_TAPROOT_KEY.to_vec(),
        },
        cp_taptree,
    );
    ark_psbt.inputs[0].witness_script = Some(spend_script);

    Ok((ark_psbt, checkpoint_psbt))
}

#[allow(clippy::too_many_arguments)]
fn build_checkpoint_psbt(
    outpoint: OutPoint,
    amount: Amount,
    vtxo_script_pubkey: ScriptBuf,
    spend_script: &ScriptBuf,
    spend_control_block: &ControlBlock,
    tapscripts: &[ScriptBuf],
    lock_time: LockTime,
    sequence: Sequence,
    checkpoint_exit_script: &ScriptBuf,
) -> Result<(Psbt, TaprootSpendInfo), String> {
    let secp = Secp256k1::new();
    let unspendable: PublicKey = UNSPENDABLE_KEY.parse().expect("valid NUMS key");
    let (unspendable_xonly, _) = unspendable.inner.x_only_public_key();
    let spend_info = TaprootBuilder::new()
        .add_leaf(1, spend_script.clone())
        .map_err(|e| format!("invalid checkpoint spend leaf: {e}"))?
        .add_leaf(1, checkpoint_exit_script.clone())
        .map_err(|e| format!("invalid checkpoint exit leaf: {e}"))?
        .finalize(&secp, unspendable_xonly)
        .map_err(|_| "failed to finalize checkpoint taproot tree".to_owned())?;

    let checkpoint_spk = tr_script_pubkey(&spend_info);
    let unsigned_tx = Transaction {
        version: Version::non_standard(3),
        lock_time,
        input: vec![TxIn {
            previous_output: outpoint,
            script_sig: ScriptBuf::new(),
            sequence,
            witness: Witness::new(),
        }],
        output: vec![
            TxOut {
                value: amount,
                script_pubkey: checkpoint_spk,
            },
            anchor_output(),
        ],
    };

    let mut psbt = Psbt::from_unsigned_tx(unsigned_tx)
        .map_err(|e| format!("cannot build checkpoint PSBT: {e}"))?;
    psbt.inputs[0].witness_utxo = Some(TxOut {
        value: amount,
        script_pubkey: vtxo_script_pubkey,
    });
    psbt.inputs[0].tap_scripts = BTreeMap::from_iter([(
        spend_control_block.clone(),
        (spend_script.clone(), spend_control_block.leaf_version),
    )]);
    psbt.inputs[0].unknown.insert(
        psbt::raw::Key {
            type_value: 222,
            key: VTXO_TAPROOT_KEY.to_vec(),
        },
        encode_taptree(tapscripts),
    );
    psbt.inputs[0].witness_script = Some(spend_script.clone());

    Ok((psbt, spend_info))
}

fn tr_script_pubkey(spend_info: &TaprootSpendInfo) -> ScriptBuf {
    let output_key = spend_info.output_key();
    ScriptBuf::builder()
        .push_opcode(OP_PUSHNUM_1)
        .push_slice(output_key.serialize())
        .into_script()
}

fn encode_taptree(scripts: &[ScriptBuf]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for script in scripts {
        bytes.push(1);
        bytes.push(LeafVersion::TapScript.to_consensus());
        let raw = script.as_bytes();
        write_compact_size(&mut bytes, raw.len() as u64);
        bytes.extend_from_slice(raw);
    }
    bytes
}

fn write_compact_size(out: &mut Vec<u8>, val: u64) {
    if val < 253 {
        out.push(val as u8);
    } else if val < 0x10000 {
        out.push(253);
        out.extend_from_slice(&(val as u16).to_le_bytes());
    } else if val < 0x100000000 {
        out.push(254);
        out.extend_from_slice(&(val as u32).to_le_bytes());
    } else {
        out.push(255);
        out.extend_from_slice(&val.to_le_bytes());
    }
}

fn sign_psbt_script_input(
    psbt: &mut Psbt,
    input_index: usize,
    keypair: Keypair,
) -> Result<(), String> {
    let witness_utxos: Vec<TxOut> = psbt
        .inputs
        .iter()
        .map(|i| {
            i.witness_utxo
                .clone()
                .ok_or_else(|| "PSBT input missing witness_utxo".to_owned())
        })
        .collect::<Result<_, _>>()?;
    let psbt_input = psbt
        .inputs
        .get_mut(input_index)
        .ok_or_else(|| format!("PSBT input {input_index} out of bounds"))?;
    let (_, (spend_script, leaf_version)) = psbt_input
        .tap_scripts
        .first_key_value()
        .ok_or_else(|| "PSBT input missing tap_scripts".to_owned())?;
    let leaf_hash = TapLeafHash::from_script(spend_script, *leaf_version);
    let prevouts = Prevouts::All(&witness_utxos);
    let sighash = SighashCache::new(&psbt.unsigned_tx)
        .taproot_script_spend_signature_hash(
            input_index,
            &prevouts,
            leaf_hash,
            TapSighashType::Default,
        )
        .map_err(|e| format!("failed to compute tapscript sighash: {e}"))?;
    let msg = Message::from_digest(sighash.to_raw_hash().to_byte_array());
    let sig = Secp256k1::new().sign_schnorr_no_aux_rand(&msg, &keypair);
    psbt_input.tap_script_sigs.insert(
        (keypair.x_only_public_key().0, leaf_hash),
        bitcoin::taproot::Signature {
            signature: sig,
            sighash_type: TapSighashType::Default,
        },
    );
    Ok(())
}

pub fn encode_psbt_base64(psbt: &Psbt) -> String {
    BASE64.encode(psbt.serialize())
}

pub fn decode_psbt_base64(b64: &str) -> Result<Psbt, String> {
    let bytes = BASE64
        .decode(b64.trim())
        .map_err(|e| format!("invalid base64 PSBT: {e}"))?;
    Psbt::deserialize(&bytes).map_err(|e| format!("invalid PSBT: {e}"))
}

// ---------------------------------------------------------------------------
// Swept / expired VTXO recovery batch state machine
// ---------------------------------------------------------------------------

/// Payload for subscribing to `/v1/batch/events` and calling `POST /v1/batch/registerIntent`.
#[derive(Debug, Clone, Serialize)]
pub struct BatchRegistration {
    pub topics: Vec<String>,
    pub proof: String,
    pub message: String,
    pub amount_sat: u64,
    pub destination: String,
}

/// Next HTTP action requested by [`BatchRecovery::step`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BatchAction {
    Wait,
    ConfirmRegistration {
        intent_id: String,
    },
    SubmitNonces {
        batch_id: String,
        pubkey: String,
        tree_nonces: HashMap<String, String>,
    },
    SubmitSignatures {
        batch_id: String,
        pubkey: String,
        tree_signatures: HashMap<String, String>,
    },
    Finalized {
        intent_id: String,
        batch_id: String,
        commitment_txid: String,
        swap_vtxo: String,
        amount_sat: u64,
        destination: String,
    },
}

#[derive(Debug, Clone)]
struct TreeChunk {
    tx: Psbt,
    children: HashMap<u32, Txid>,
}

struct BatchTree {
    tx_map: HashMap<Txid, Psbt>,
    commitment: Psbt,
    nonces: HashMap<Txid, Option<SecNonce>>,
    swap_vtxo: OutPoint,
}

/// Stateful, I/O-free driver for one expired-escrow Arkade recovery batch.
pub struct BatchRecovery {
    forfeit_xonly: XOnlyPublicKey,
    cosigner: Keypair,
    paid: TxOut,
    destination: String,
    intent_id: Option<String>,
    intent_hash: Option<String>,
    batch: Option<(String, Sequence)>,
    chunks: Vec<TreeChunk>,
    tree: Option<BatchTree>,
    aggregated: HashMap<Txid, AggNonce>,
    signed: bool,
}

impl BatchRecovery {
    /// Validate inputs, create an ephemeral cosigner key from `cosigner_secret`, and build the
    /// signed BIP-322 intent registration request.
    pub fn start(
        escrow: &Escrow,
        key: &EntryKey,
        network: Network,
        destination: &str,
        info: &ArkServerInfo,
        now: u64,
        cosigner_secret: [u8; 32],
    ) -> Result<(Self, BatchRegistration), String> {
        let dest = ArkAddress::decode(destination)
            .map_err(|e| format!("{destination} is not an Ark address ({e})"))?;
        dest.require_network(network)?;

        let server_key = info.signer_xonly()?;
        if server_key != escrow.script.terms().server {
            return Err("arkd signs with another key than the escrow's server".into());
        }
        if now < escrow.refund_at() {
            return Err(format!(
                "the refund leaf opens at {}",
                utc(escrow.refund_at())
            ));
        }
        let forfeit_xonly = info.forfeit_xonly()?;
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&cosigner_secret)
            .map_err(|e| format!("invalid cosigner entropy: {e}"))?;
        let cosigner = Keypair::from_secret_key(&secp, &sk);
        let paid = TxOut {
            value: escrow.amount,
            script_pubkey: dest.to_p2tr_script_pubkey(),
        };

        let (proof, message) = build_signed_refund_intent(
            escrow,
            key,
            &paid,
            cosigner.public_key(),
            now,
            now + INTENT_LIFETIME_SECS,
        )?;
        let cosigner_hex = hex::encode(cosigner.public_key().serialize());
        let reg = BatchRegistration {
            topics: vec![escrow.outpoint.to_string(), cosigner_hex],
            proof: encode_psbt_base64(&proof),
            message,
            amount_sat: escrow.amount.to_sat(),
            destination: dest.encode(),
        };
        let state = Self {
            forfeit_xonly,
            cosigner,
            paid,
            destination: dest.encode(),
            intent_id: None,
            intent_hash: None,
            batch: None,
            chunks: Vec::new(),
            tree: None,
            aggregated: HashMap::new(),
            signed: false,
        };
        Ok((state, reg))
    }

    pub fn set_intent_id(&mut self, intent_id: String) {
        let hash = sha256::Hash::hash(intent_id.as_bytes());
        self.intent_hash = Some(hex::encode(hash.to_byte_array()));
        self.intent_id = Some(intent_id);
    }

    /// Process one JSON event frame from `GET /v1/batch/events`.
    pub fn step(
        &mut self,
        event: &Value,
        rng_bytes: &mut dyn FnMut(&mut [u8]),
    ) -> Result<BatchAction, String> {
        let in_batch = |id: &str| self.batch.as_ref().is_some_and(|(bid, _)| bid == id);

        if let Some(ev) = event
            .get("batchStarted")
            .or_else(|| event.get("batch_started"))
        {
            let id = str_field(ev, "id")?;
            let hashes = ev
                .get("intentIdHashes")
                .or_else(|| ev.get("intent_id_hashes"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if self.batch.is_none()
                && self
                    .intent_hash
                    .as_ref()
                    .is_some_and(|h| hashes.iter().any(|candidate| candidate == h))
            {
                let expiry_raw = i64_field(ev, "batchExpiry", "batch_expiry")?;
                let expiry = parse_sequence_number(expiry_raw)?;
                let intent_id = self
                    .intent_id
                    .clone()
                    .ok_or_else(|| "intent_id was not set before batchStarted".to_owned())?;
                self.batch = Some((id, expiry));
                return Ok(BatchAction::ConfirmRegistration { intent_id });
            }
            return Ok(BatchAction::Wait);
        }

        if let Some(ev) = event.get("treeTx").or_else(|| event.get("tree_tx")) {
            let id = str_field(ev, "id")?;
            let batch_index = ev
                .get("batchIndex")
                .or_else(|| ev.get("batch_index"))
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                .unwrap_or(0);
            if in_batch(&id) && self.tree.is_none() && batch_index == 0 {
                let tx_b64 = str_field(ev, "tx")?;
                let tx = decode_psbt_base64(&tx_b64)?;
                let mut children = HashMap::new();
                if let Some(map) = ev.get("children").and_then(Value::as_object) {
                    for (k, v) in map {
                        let out_idx: u32 = k
                            .parse()
                            .map_err(|e| format!("invalid treeTx child index `{k}`: {e}"))?;
                        let child_txid: Txid = v
                            .as_str()
                            .ok_or_else(|| "treeTx child txid is not a string".to_owned())?
                            .parse()
                            .map_err(|e| format!("invalid treeTx child txid: {e}"))?;
                        children.insert(out_idx, child_txid);
                    }
                }
                self.chunks.push(TreeChunk { tx, children });
            }
            return Ok(BatchAction::Wait);
        }

        if let Some(ev) = event
            .get("treeSigningStarted")
            .or_else(|| event.get("tree_signing_started"))
        {
            let id = str_field(ev, "id")?;
            if !in_batch(&id) || self.tree.is_some() {
                return Ok(BatchAction::Wait);
            }
            let own_pk = self.cosigner.public_key();
            let cosigners: Vec<secp256k1::PublicKey> = ev
                .get("cosignersPubkeys")
                .or_else(|| ev.get("cosigners_pubkeys"))
                .and_then(Value::as_array)
                .ok_or_else(|| "treeSigningStarted missing cosignersPubkeys".to_owned())?
                .iter()
                .map(|v| {
                    v.as_str()
                        .ok_or_else(|| "cosigner pubkey is not a string".to_owned())?
                        .parse::<secp256k1::PublicKey>()
                        .map_err(|e| format!("invalid cosigner pubkey: {e}"))
                })
                .collect::<Result<_, _>>()?;
            if !cosigners.contains(&own_pk) {
                return Err(
                    "the batch does not ask this intent's cosigner to sign its VTXO tree".into(),
                );
            }
            let commitment_b64 = ev
                .get("unsignedCommitmentTx")
                .or_else(|| ev.get("unsigned_commitment_tx"))
                .and_then(Value::as_str)
                .ok_or_else(|| "treeSigningStarted missing unsignedCommitmentTx".to_owned())?;
            let commitment = decode_psbt_base64(commitment_b64)?;
            let chunks = std::mem::take(&mut self.chunks);
            let (tx_map, swap_vtxo) = verify_tree_and_find_paid(&chunks, &commitment, &self.paid)?;

            let mut sec_nonces = HashMap::new();
            let mut wire_nonces = HashMap::new();
            for (&txid, psbt) in &tx_map {
                let (sec_nonce, pub_nonce) =
                    generate_tree_tx_nonce(psbt, &tx_map, &commitment, own_pk, rng_bytes)?;
                wire_nonces.insert(txid.to_string(), hex::encode(pub_nonce.serialize()));
                sec_nonces.insert(txid, Some(sec_nonce));
            }
            self.tree = Some(BatchTree {
                tx_map,
                commitment,
                nonces: sec_nonces,
                swap_vtxo,
            });
            return Ok(BatchAction::SubmitNonces {
                batch_id: id,
                pubkey: hex::encode(own_pk.serialize()),
                tree_nonces: wire_nonces,
            });
        }

        if let Some(ev) = event.get("treeNonces").or_else(|| event.get("tree_nonces")) {
            let id = str_field(ev, "id")?;
            if !in_batch(&id) || self.signed {
                return Ok(BatchAction::Wait);
            }
            let own_xonly_hex = hex::encode(self.cosigner.x_only_public_key().0.serialize());
            let own_pk_hex = hex::encode(self.cosigner.public_key().serialize());
            let nonces_map = ev
                .get("nonces")
                .and_then(Value::as_object)
                .ok_or_else(|| "treeNonces missing nonces map".to_owned())?;
            if !nonces_map.contains_key(&own_xonly_hex) && !nonces_map.contains_key(&own_pk_hex) {
                return Ok(BatchAction::Wait);
            }
            let txid: Txid = str_field(ev, "txid")?
                .parse()
                .map_err(|e| format!("invalid treeNonces txid: {e}"))?;
            let mut pub_nonces = Vec::with_capacity(nonces_map.len());
            for val in nonces_map.values() {
                let hex_str = val
                    .as_str()
                    .ok_or_else(|| "treeNonces value is not a string".to_owned())?;
                let bytes =
                    hex::decode(hex_str).map_err(|e| format!("invalid public nonce hex: {e}"))?;
                let pn = PubNonce::from_bytes(&bytes)
                    .map_err(|e| format!("invalid public nonce: {e}"))?;
                pub_nonces.push(pn);
            }
            let agg: AggNonce = pub_nonces.iter().sum();
            self.aggregated.insert(txid, agg);
            return self.maybe_sign_tree(&id);
        }

        if let Some(ev) = event
            .get("treeNoncesAggregated")
            .or_else(|| event.get("tree_nonces_aggregated"))
        {
            let id = str_field(ev, "id")?;
            if !in_batch(&id) || self.signed {
                return Ok(BatchAction::Wait);
            }
            let map = ev
                .get("treeNonces")
                .or_else(|| ev.get("tree_nonces"))
                .and_then(Value::as_object)
                .ok_or_else(|| "treeNoncesAggregated missing treeNonces".to_owned())?;
            for (txid_str, val) in map {
                let txid: Txid = txid_str
                    .parse()
                    .map_err(|e| format!("invalid aggregated nonce txid: {e}"))?;
                let hex_str = val
                    .as_str()
                    .ok_or_else(|| "aggregated nonce is not a string".to_owned())?;
                let bytes = hex::decode(hex_str)
                    .map_err(|e| format!("invalid aggregated nonce hex: {e}"))?;
                let agg = AggNonce::from_bytes(&bytes)
                    .map_err(|e| format!("invalid aggregated nonce: {e}"))?;
                self.aggregated.insert(txid, agg);
            }
            return self.maybe_sign_tree(&id);
        }

        if let Some(ev) = event
            .get("batchFinalized")
            .or_else(|| event.get("batch_finalized"))
        {
            let id = str_field(ev, "id")?;
            if !in_batch(&id) {
                return Ok(BatchAction::Wait);
            }
            let Some(tree) = self.tree.as_ref().filter(|_| self.signed) else {
                return Err(format!(
                    "batch {id} finalized before this intent's VTXO tree was signed"
                ));
            };
            let expected = tree.commitment.unsigned_tx.compute_txid();
            let got: Txid = ev
                .get("commitmentTxid")
                .or_else(|| ev.get("commitment_txid"))
                .and_then(Value::as_str)
                .ok_or_else(|| "batchFinalized missing commitmentTxid".to_owned())?
                .parse()
                .map_err(|e| format!("invalid commitmentTxid: {e}"))?;
            if got != expected {
                return Err(format!("batch {id} finalized {got}, not {expected}"));
            }
            return Ok(BatchAction::Finalized {
                intent_id: self.intent_id.clone().unwrap_or_default(),
                batch_id: id,
                commitment_txid: expected.to_string(),
                swap_vtxo: tree.swap_vtxo.to_string(),
                amount_sat: self.paid.value.to_sat(),
                destination: self.destination.clone(),
            });
        }

        if let Some(ev) = event
            .get("batchFailed")
            .or_else(|| event.get("batch_failed"))
        {
            let id = str_field(ev, "id")?;
            if in_batch(&id) {
                let reason = ev
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown reason");
                return Err(format!("recovery batch {id} failed: {reason}"));
            }
        }

        Ok(BatchAction::Wait)
    }

    fn maybe_sign_tree(&mut self, batch_id: &str) -> Result<BatchAction, String> {
        let (Some((_, expiry)), Some(tree)) = (&self.batch, &mut self.tree) else {
            return Ok(BatchAction::Wait);
        };
        if self.aggregated.len() < tree.tx_map.len() {
            return Ok(BatchAction::Wait);
        }
        let txids: Vec<Txid> = tree.tx_map.keys().copied().collect();
        let mut signatures = HashMap::with_capacity(txids.len());
        for txid in txids {
            let agg_nonce = self.aggregated.get(&txid).ok_or_else(|| {
                format!("the cosigners sent no nonce for tree transaction {txid}")
            })?;
            let sec_nonce = tree
                .nonces
                .get_mut(&txid)
                .and_then(Option::take)
                .ok_or_else(|| format!("missing secret nonce for tree transaction {txid}"))?;
            let partial = sign_tree_tx_partial(
                tree.tx_map.get(&txid).unwrap(),
                &tree.tx_map,
                &tree.commitment,
                *expiry,
                self.forfeit_xonly,
                &self.cosigner,
                sec_nonce,
                agg_nonce,
            )?;
            signatures.insert(txid.to_string(), hex::encode(partial.serialize()));
        }
        self.signed = true;
        Ok(BatchAction::SubmitSignatures {
            batch_id: batch_id.to_owned(),
            pubkey: hex::encode(self.cosigner.public_key().serialize()),
            tree_signatures: signatures,
        })
    }
}

fn str_field(obj: &Value, key: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string field `{key}`"))
}

fn i64_field(obj: &Value, camel: &str, snake: &str) -> Result<i64, String> {
    let val = obj
        .get(camel)
        .or_else(|| obj.get(snake))
        .ok_or_else(|| format!("missing integer field `{camel}`"))?;
    val.as_i64()
        .or_else(|| val.as_str()?.parse().ok())
        .ok_or_else(|| format!("invalid integer field `{camel}`"))
}

fn parse_sequence_number(value: i64) -> Result<Sequence, String> {
    if value < 0 {
        return Err(format!("invalid sequence number: {value}"));
    }
    if value < SEQUENCE_SECONDS_THRESHOLD {
        Ok(Sequence::from_height(value as u16))
    } else {
        let secs =
            u32::try_from(value).map_err(|_| format!("sequence seconds overflow: {value}"))?;
        Sequence::from_seconds_ceil(secs).map_err(|e| format!("invalid sequence seconds: {e}"))
    }
}

#[derive(Serialize)]
struct RegisterIntentMessage {
    r#type: &'static str,
    onchain_output_indexes: Vec<usize>,
    valid_at: u64,
    expire_at: u64,
    cosigners_public_keys: Vec<String>,
}

/// Build and sign the BIP-322 intent proof PSBT and JSON register message matching
/// `ark_core::intent::make_intent` + `coordinator_ark::recover::sign_refund_intent`.
pub fn build_signed_refund_intent(
    escrow: &Escrow,
    key: &EntryKey,
    paid: &TxOut,
    cosigner_pk: secp256k1::PublicKey,
    valid_at: u64,
    expire_at: u64,
) -> Result<(Psbt, String), String> {
    let message_json = serde_json::to_string(&RegisterIntentMessage {
        r#type: "register",
        onchain_output_indexes: Vec::new(),
        valid_at,
        expire_at,
        cosigners_public_keys: vec![cosigner_pk.to_string()],
    })
    .map_err(|e| format!("cannot serialize intent message: {e}"))?;

    let hash = intent_message_hash(message_json.as_bytes());
    let script_sig = ScriptBuf::builder()
        .push_opcode(OP_PUSHBYTES_0)
        .push_slice(hash.as_byte_array())
        .into_script();
    let to_spend_tx = Transaction {
        version: Version::non_standard(0),
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: Txid::all_zeros(),
                vout: 0xFFFF_FFFF,
            },
            script_sig,
            sequence: Sequence::ZERO,
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: escrow.script.script_pubkey(),
        }],
    };
    let fake_outpoint = OutPoint {
        txid: to_spend_tx.compute_txid(),
        vout: 0,
    };

    let sequence = Sequence::ENABLE_LOCKTIME_NO_RBF;
    let to_sign_tx = Transaction {
        version: Version::TWO,
        lock_time: escrow.script.terms().refund_locktime,
        input: vec![
            TxIn {
                previous_output: fake_outpoint,
                script_sig: ScriptBuf::new(),
                sequence,
                witness: Witness::new(),
            },
            TxIn {
                previous_output: escrow.outpoint,
                script_sig: ScriptBuf::new(),
                sequence,
                witness: Witness::new(),
            },
        ],
        output: vec![paid.clone()],
    };
    let mut proof = Psbt::from_unsigned_tx(to_sign_tx)
        .map_err(|e| format!("cannot build intent proof PSBT: {e}"))?;

    let refund_script = escrow.script.script(EscrowPath::Refund).clone();
    let refund_cb = escrow.script.control_block(EscrowPath::Refund);
    let tapscripts = escrow.script.vtxo_script().scripts();

    proof.inputs[0].witness_utxo = Some(to_spend_tx.output[0].clone());
    proof.inputs[0].sighash_type = Some(PsbtSighashType::from_u32(1));
    proof.inputs[0].witness_script = Some(refund_script.clone());
    proof.inputs[0].tap_scripts.insert(
        refund_cb.clone(),
        (refund_script.clone(), LeafVersion::TapScript),
    );

    proof.inputs[1].witness_utxo = Some(TxOut {
        value: escrow.amount,
        script_pubkey: escrow.script.script_pubkey(),
    });
    proof.inputs[1].sighash_type = Some(PsbtSighashType::from_u32(1));
    proof.inputs[1].witness_script = Some(refund_script.clone());
    proof.inputs[1].unknown.insert(
        psbt::raw::Key {
            type_value: 222,
            key: VTXO_TAPROOT_KEY.to_vec(),
        },
        encode_taptree(tapscripts),
    );
    proof.inputs[1]
        .tap_scripts
        .insert(refund_cb, (refund_script, LeafVersion::TapScript));

    let keypair = key.keypair();
    sign_psbt_script_input(&mut proof, 0, keypair)?;
    sign_psbt_script_input(&mut proof, 1, keypair)?;

    Ok((proof, message_json))
}

fn intent_message_hash(message: &[u8]) -> sha256::Hash {
    const TAG: &[u8] = b"ark-intent-proof-message";
    let hashed_tag = sha256::Hash::hash(TAG);
    let mut v = Vec::with_capacity(64 + message.len());
    v.extend_from_slice(hashed_tag.as_byte_array());
    v.extend_from_slice(hashed_tag.as_byte_array());
    v.extend_from_slice(message);
    sha256::Hash::hash(&v)
}

fn verify_tree_and_find_paid(
    chunks: &[TreeChunk],
    commitment: &Psbt,
    paid: &TxOut,
) -> Result<(HashMap<Txid, Psbt>, OutPoint), String> {
    if chunks.is_empty() {
        return Err("batch VTXO tree is empty".into());
    }
    let mut by_txid: HashMap<Txid, &TreeChunk> = HashMap::with_capacity(chunks.len());
    for chunk in chunks {
        by_txid.insert(chunk.tx.unsigned_tx.compute_txid(), chunk);
    }
    let mut roots = Vec::new();
    for &txid in by_txid.keys() {
        let is_child = by_txid.iter().any(|(&other_id, chunk)| {
            other_id != txid && chunk.children.values().any(|&c| c == txid)
        });
        if !is_child {
            roots.push(txid);
        }
    }
    if roots.len() != 1 {
        return Err(format!("expected 1 VTXO tree root, found {}", roots.len()));
    }
    let root = by_txid[&roots[0]];
    let commitment_txid = commitment.unsigned_tx.compute_txid();
    let root_inputs = &root.tx.unsigned_tx.input;
    if root_inputs.len() != 1 || root_inputs[0].previous_output.txid != commitment_txid {
        return Err("the VTXO tree does not spend from the commitment transaction".into());
    }

    // Collect reachable nodes from root and verify leaves.
    let mut reachable: HashMap<Txid, Psbt> = HashMap::new();
    let mut leaves: Vec<&Psbt> = Vec::new();
    let mut stack = vec![roots[0]];
    while let Some(txid) = stack.pop() {
        let chunk = by_txid
            .get(&txid)
            .ok_or_else(|| format!("missing tree chunk {txid}"))?;
        if reachable.insert(txid, chunk.tx.clone()).is_some() {
            continue;
        }
        if chunk.children.is_empty() {
            leaves.push(&chunk.tx);
        } else {
            for &child in chunk.children.values() {
                stack.push(child);
            }
        }
    }
    if reachable.len() != by_txid.len() {
        return Err("VTXO tree contains disconnected chunks".into());
    }

    let mut paying = Vec::new();
    for leaf in leaves {
        let txid = leaf.unsigned_tx.compute_txid();
        for (vout, output) in leaf.unsigned_tx.output.iter().enumerate() {
            if output == paid {
                paying.push(OutPoint::new(txid, vout as u32));
            }
        }
    }
    match paying.as_slice() {
        [vtxo] => Ok((reachable, *vtxo)),
        [] => {
            Err("the batch's VTXO tree does not pay the destination, so nothing was signed".into())
        }
        _ => Err("the batch's VTXO tree pays the destination twice, so nothing was signed".into()),
    }
}

fn extract_cosigner_pks(psbt: &Psbt) -> Result<Vec<secp256k1::PublicKey>, String> {
    let input = psbt
        .inputs
        .first()
        .ok_or_else(|| "tree PSBT has no input".to_owned())?;
    let mut pks = Vec::new();
    for (key, value) in &input.unknown {
        if key.key.starts_with(&VTXO_COSIGNER_PSBT_KEY) {
            let pk = secp256k1::PublicKey::from_slice(value)
                .map_err(|e| format!("invalid cosigner pubkey in tree PSBT: {e}"))?;
            pks.push(pk);
        }
    }
    Ok(pks)
}

fn tree_tx_sighash(
    psbt: &Psbt,
    tx_map: &HashMap<Txid, Psbt>,
    commitment: &Psbt,
) -> Result<[u8; 32], String> {
    let tx = &psbt.unsigned_tx;
    let prev_out = tx
        .input
        .first()
        .ok_or_else(|| "tree tx has no input".to_owned())?
        .previous_output;
    let parent = tx_map
        .get(&prev_out.txid)
        .or_else(|| (prev_out.txid == commitment.unsigned_tx.compute_txid()).then_some(commitment))
        .ok_or_else(|| {
            format!(
                "parent tx {} not found for tree tx {}",
                prev_out.txid,
                tx.compute_txid()
            )
        })?;
    let prev_txout = parent
        .unsigned_tx
        .output
        .get(prev_out.vout as usize)
        .ok_or_else(|| format!("parent output {prev_out} out of range"))?;
    let prevouts = [prev_txout];
    let sighash = SighashCache::new(tx)
        .taproot_key_spend_signature_hash(0, &Prevouts::All(&prevouts), TapSighashType::Default)
        .map_err(|e| format!("failed to compute tree tx sighash: {e}"))?;
    Ok(sighash.to_raw_hash().to_byte_array())
}

fn to_musig_point(pk: secp256k1::PublicKey) -> Result<Point, String> {
    Point::from_slice(&pk.serialize()).map_err(|e| format!("invalid point: {e}"))
}

fn generate_tree_tx_nonce(
    psbt: &Psbt,
    tx_map: &HashMap<Txid, Psbt>,
    commitment: &Psbt,
    own_pk: secp256k1::PublicKey,
    rng_bytes: &mut dyn FnMut(&mut [u8]),
) -> Result<(SecNonce, PubNonce), String> {
    let mut cosigners = extract_cosigner_pks(psbt)?;
    if !cosigners.contains(&own_pk) {
        return Err(format!(
            "cosigner pubkeys do not contain {own_pk} for tree tx {}",
            psbt.unsigned_tx.compute_txid()
        ));
    }
    cosigners.sort_by_key(|k| k.serialize());
    let points: Vec<Point> = cosigners
        .iter()
        .map(|&pk| to_musig_point(pk))
        .collect::<Result<_, _>>()?;
    let key_agg = KeyAggContext::new(points)
        .map_err(|e| format!("failed to aggregate cosigner keys: {e}"))?;
    let msg = tree_tx_sighash(psbt, tx_map, commitment)?;
    let mut seed = [0u8; 32];
    rng_bytes(&mut seed);
    let mut extra = [0u8; 32];
    rng_bytes(&mut extra);
    let sec_nonce = SecNonceBuilder::from_pubkey(NonceSeed(seed), to_musig_point(own_pk)?)
        .with_aggregated_pubkey(key_agg.aggregated_pubkey::<Point>())
        .with_message(&msg)
        .with_extra_input(&extra)
        .build();
    let pub_nonce = sec_nonce.public_nonce();
    Ok((sec_nonce, pub_nonce))
}

#[allow(clippy::too_many_arguments)]
fn sign_tree_tx_partial(
    psbt: &Psbt,
    tx_map: &HashMap<Txid, Psbt>,
    commitment: &Psbt,
    vtxo_tree_expiry: Sequence,
    server_forfeit_xonly: XOnlyPublicKey,
    own_cosigner: &Keypair,
    sec_nonce: SecNonce,
    agg_nonce: &AggNonce,
) -> Result<musig2::PartialSignature, String> {
    let own_pk = own_cosigner.public_key();
    let mut cosigners = extract_cosigner_pks(psbt)?;
    cosigners.sort_by_key(|k| k.serialize());
    if !cosigners.contains(&own_pk) {
        return Err("own cosigner pubkey not found in tree tx".into());
    }
    let points: Vec<Point> = cosigners
        .iter()
        .map(|&pk| to_musig_point(pk))
        .collect::<Result<_, _>>()?;
    let key_agg = KeyAggContext::new(points)
        .map_err(|e| format!("failed to aggregate cosigner keys: {e}"))?;
    let agg_xonly =
        XOnlyPublicKey::from_slice(&key_agg.aggregated_pubkey::<Point>().serialize_xonly())
            .map_err(|e| format!("invalid aggregated xonly key: {e}"))?;

    let sweep_script = csv_sig_script(vtxo_tree_expiry, server_forfeit_xonly);
    let secp = Secp256k1::new();
    let sweep_tap_tree = TaprootBuilder::new()
        .add_leaf_with_ver(0, sweep_script, LeafVersion::TapScript)
        .map_err(|e| format!("invalid sweep leaf: {e}"))?
        .finalize(&secp, agg_xonly)
        .map_err(|_| "failed to finalize sweep taproot tree".to_owned())?;
    let tweak_scalar = MaybeScalar::from_slice(sweep_tap_tree.tap_tweak().as_byte_array())
        .map_err(|e| format!("invalid taproot tweak: {e}"))?;
    let tweaked_ctx = key_agg
        .with_xonly_tweak(tweak_scalar)
        .map_err(|e| format!("failed to apply taproot tweak: {e}"))?;

    let msg = tree_tx_sighash(psbt, tx_map, commitment)?;
    let seckey = Scalar::from_slice(&own_cosigner.secret_bytes())
        .map_err(|e| format!("invalid cosigner secret key: {e}"))?;
    musig2::sign_partial(&tweaked_ctx, seckey, sec_nonce, agg_nonce, msg)
        .map_err(|e| format!("failed to compute MuSig2 partial signature: {e}"))
}

fn csv_sig_script(locktime: Sequence, pk: XOnlyPublicKey) -> ScriptBuf {
    ScriptBuf::builder()
        .push_int(locktime.to_consensus_u32() as i64)
        .push_opcode(OP_CSV)
        .push_opcode(OP_DROP)
        .push_x_only_key(&pk)
        .push_opcode(OP_CHECKSIG)
        .into_script()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::WalletSeed;
    use crate::spec::{EntryRecord, EscrowRecord};
    use coordinator_ark_escrow::{EntryEscrow, EscrowTerms, RelativeTimelock};
    use uuid::Uuid;

    fn test_keypair(byte: u8) -> Keypair {
        Keypair::from_seckey_slice(&Secp256k1::new(), &[byte; 32]).unwrap()
    }

    fn sample_escrow() -> (Escrow, EntryKey) {
        let seed = WalletSeed::from_bytes([7; 32]);
        let entry_id = Uuid::now_v7();
        let entry_key = seed.entry_key(Network::Signet, entry_id).unwrap();
        let server_kp = test_keypair(3);
        let coord_kp = test_keypair(2);
        let terms = EscrowTerms {
            player: entry_key.xonly(),
            coordinator: coord_kp.x_only_public_key().0,
            server: server_kp.x_only_public_key().0,
            refund_locktime: LockTime::from_time(1_700_000_000).unwrap(),
            exit_delay: RelativeTimelock::Seconds(512 * 168),
            unilateral_refund_delay: RelativeTimelock::Seconds(512 * 400),
        };
        let script = EntryEscrow::new(terms).unwrap();
        let entry = EntryRecord {
            network: "signet".into(),
            coordinator_pubkey: String::new(),
            user_pubkey: String::new(),
            competition_id: Uuid::nil(),
            entry_id,
            entry_pubkey: hex::encode(entry_key.point().serialize()),
            status: "escrowed".into(),
            escrow: Some(EscrowRecord {
                kind: "ark".into(),
                arkd_url: "https://mutinynet.arkade.sh".into(),
                server_pubkey: server_kp.x_only_public_key().0.to_string(),
                outpoint: Some(format!("{}:0", "ab".repeat(32))),
                amount_sat: Some(50_000),
                refund_locktime: 1_700_000_000,
                exit_delay_secs: 512 * 168,
                unilateral_refund_delay_secs: 512 * 400,
                tap_tree: script
                    .vtxo_script()
                    .scripts()
                    .iter()
                    .map(|s| hex::encode(s.as_bytes()))
                    .collect(),
                created_at: 0,
            }),
            ticket: None,
            contract: None,
            updated_at: 0,
        };
        let escrow = Escrow::new(&entry, &entry_key).unwrap().unwrap();
        (escrow, entry_key)
    }

    #[test]
    fn ark_address_roundtrips_and_checks_network() {
        let addr_str = "tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x";
        let addr = ArkAddress::decode(addr_str).unwrap();
        assert_eq!(addr.encode(), addr_str);
        assert!(addr.require_network(Network::Signet).is_ok());
        assert!(addr.require_network(Network::Bitcoin).is_err());
    }

    #[cfg(feature = "native")]
    #[test]
    fn live_refund_psbts_match_ark_core_byte_for_byte() {
        use ark_core::send::{
            build_offchain_transactions, sign_ark_transaction, sign_checkpoint_transaction,
            SendReceiver, VtxoInput,
        };

        let (escrow, key) = sample_escrow();
        let server_kp = test_keypair(3);
        let checkpoint_script = csv_sig_script(
            Sequence::from_seconds_ceil(512 * 24).unwrap(),
            server_kp.x_only_public_key().0,
        );
        let dest_str = "tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x";
        let dest = ArkAddress::decode(dest_str).unwrap();
        let ark_dest = ark_core::ArkAddress::decode(dest_str).unwrap();
        let info = ArkServerInfo {
            signer_pubkey: server_kp.public_key().to_string(),
            forfeit_pubkey: server_kp.public_key().to_string(),
            checkpoint_tapscript: hex::encode(checkpoint_script.as_bytes()),
            dust: 330,
            vtxo_min_amount: Some(330),
            digest: "d".into(),
        };
        let ark_info = ark_core::server::Info {
            version: String::new(),
            signer_pk: server_kp.public_key(),
            forfeit_pk: server_kp.public_key(),
            forfeit_address: bitcoin::Address::p2tr(
                &Secp256k1::new(),
                server_kp.x_only_public_key().0,
                None,
                Network::Signet,
            ),
            checkpoint_tapscript: checkpoint_script.clone(),
            network: Network::Signet,
            session_duration: 30,
            unilateral_exit_delay: Sequence::from_seconds_ceil(512 * 24).unwrap(),
            boarding_exit_delay: Sequence::from_seconds_ceil(512 * 24).unwrap(),
            utxo_min_amount: None,
            utxo_max_amount: None,
            vtxo_min_amount: Some(Amount::from_sat(330)),
            vtxo_max_amount: None,
            dust: Amount::from_sat(330),
            fees: None,
            scheduled_session: None,
            deprecated_signers: Vec::new(),
            service_status: HashMap::new(),
            digest: "d".into(),
            max_tx_weight: 0,
            max_op_return_outputs: 0,
        };

        let (mut our_ark, mut our_cp) =
            build_live_refund_psbts(&escrow, escrow.amount, dest, &info).unwrap();
        sign_psbt_script_input(&mut our_ark, 0, key.keypair()).unwrap();
        sign_psbt_script_input(&mut our_cp, 0, key.keypair()).unwrap();

        let input = VtxoInput::new(
            escrow.script.script(EscrowPath::Refund).clone(),
            Some(escrow.script.terms().refund_locktime),
            escrow.script.control_block(EscrowPath::Refund),
            escrow.script.vtxo_script().scripts().to_vec(),
            escrow.script.script_pubkey(),
            escrow.amount,
            escrow.outpoint,
            Vec::new(),
        );
        let mut ref_built = build_offchain_transactions(
            &[SendReceiver::bitcoin(ark_dest, escrow.amount)],
            &ark_dest,
            &[input],
            &ark_info,
        )
        .unwrap();
        let sign_fn = |_: &mut psbt::Input, msg: Message| {
            let sig = Secp256k1::new().sign_schnorr_no_aux_rand(&msg, &key.keypair());
            Ok(vec![(sig, key.keypair().x_only_public_key().0)])
        };
        sign_ark_transaction(sign_fn, &mut ref_built.ark_tx, 0).unwrap();
        sign_checkpoint_transaction(sign_fn, &mut ref_built.checkpoint_txs[0]).unwrap();

        assert_eq!(our_ark.serialize(), ref_built.ark_tx.serialize());
        assert_eq!(our_cp.serialize(), ref_built.checkpoint_txs[0].serialize());
    }

    #[cfg(feature = "native")]
    #[test]
    fn swept_intent_and_musig2_batch_signature_match_ark_core() {
        use ark_core::intent::{self, make_intent, IntentMessage};

        let (escrow, key) = sample_escrow();
        let dest = ArkAddress::decode("tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x").unwrap();
        let cosigner = test_keypair(9);
        let paid = TxOut {
            value: escrow.amount,
            script_pubkey: dest.to_p2tr_script_pubkey(),
        };

        let (our_proof, our_msg) = build_signed_refund_intent(
            &escrow,
            &key,
            &paid,
            cosigner.public_key(),
            1_700_000_100,
            1_700_000_400,
        )
        .unwrap();

        let ref_msg = IntentMessage::Register {
            onchain_output_indexes: Vec::new(),
            valid_at: 1_700_000_100,
            expire_at: 1_700_000_400,
            own_cosigner_pks: vec![cosigner.public_key()],
        };
        let vtxo_input = intent::Input::new(
            escrow.outpoint,
            Sequence::ENABLE_LOCKTIME_NO_RBF,
            Some(escrow.script.terms().refund_locktime),
            TxOut {
                value: escrow.amount,
                script_pubkey: escrow.script.script_pubkey(),
            },
            escrow.script.vtxo_script().scripts().to_vec(),
            (
                escrow.script.script(EscrowPath::Refund).clone(),
                escrow.script.control_block(EscrowPath::Refund),
            ),
            false,
            true,
            Vec::new(),
        );
        let sign_fn = |_: &mut psbt::Input, msg: Message| {
            let sig = Secp256k1::new().sign_schnorr_no_aux_rand(&msg, &key.keypair());
            Ok(vec![(sig, key.keypair().x_only_public_key().0)])
        };
        let ref_intent = make_intent(
            sign_fn,
            |_, _| unreachable!(),
            vec![vtxo_input],
            vec![intent::Output::Offchain(paid.clone())],
            ref_msg,
        )
        .unwrap();

        assert_eq!(our_msg, ref_intent.serialize_message().unwrap());
        assert_eq!(our_proof.serialize(), ref_intent.proof.serialize());

        // Cross-verify MuSig2 partial signature between our musig2 implementation and a peer
        // signing the same tweaked Taproot tree tx (2-of-2: cosigner + server).
        let server_kp = test_keypair(3);
        let expiry = Sequence::from_seconds_ceil(512 * 168).unwrap();
        let mut sorted_pks = [cosigner.public_key(), server_kp.public_key()];
        sorted_pks.sort_by_key(|k| k.serialize());
        let points: Vec<Point> = sorted_pks
            .iter()
            .map(|&pk| to_musig_point(pk).unwrap())
            .collect();
        let base_ctx = KeyAggContext::new(points).unwrap();
        let agg_xonly =
            XOnlyPublicKey::from_slice(&base_ctx.aggregated_pubkey::<Point>().serialize_xonly())
                .unwrap();
        let sweep_script = csv_sig_script(expiry, server_kp.x_only_public_key().0);
        let secp = Secp256k1::new();
        let tap_tree = TaprootBuilder::new()
            .add_leaf_with_ver(0, sweep_script, LeafVersion::TapScript)
            .unwrap()
            .finalize(&secp, agg_xonly)
            .unwrap();
        let tree_output_spk = tr_script_pubkey(&tap_tree);

        let commitment_tx = Transaction {
            version: Version::non_standard(3),
            lock_time: LockTime::ZERO,
            input: Vec::new(),
            output: vec![TxOut {
                value: escrow.amount,
                script_pubkey: tree_output_spk,
            }],
        };
        let commitment_psbt = Psbt::from_unsigned_tx(commitment_tx).unwrap();
        let leaf_tx = Transaction {
            version: Version::non_standard(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(commitment_psbt.unsigned_tx.compute_txid(), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![paid.clone(), anchor_output()],
        };
        let mut leaf_psbt = Psbt::from_unsigned_tx(leaf_tx).unwrap();
        for (i, pk) in sorted_pks.iter().enumerate() {
            let mut key_bytes = VTXO_COSIGNER_PSBT_KEY.to_vec();
            key_bytes.extend_from_slice(&(i as u32).to_be_bytes());
            leaf_psbt.inputs[0].unknown.insert(
                psbt::raw::Key {
                    type_value: 222,
                    key: key_bytes,
                },
                pk.serialize().to_vec(),
            );
        }

        let info = ArkServerInfo {
            signer_pubkey: server_kp.public_key().to_string(),
            forfeit_pubkey: server_kp.public_key().to_string(),
            checkpoint_tapscript: "51".into(),
            dust: 330,
            vtxo_min_amount: Some(330),
            digest: "d".into(),
        };
        let (mut recovery, _reg) = BatchRecovery::start(
            &escrow,
            &key,
            Network::Signet,
            &dest.encode(),
            &info,
            1_700_000_100,
            cosigner.secret_bytes(),
        )
        .unwrap();
        let intent_id = "intent-1".to_owned();
        let intent_hash = hex::encode(sha256::Hash::hash(intent_id.as_bytes()).to_byte_array());
        recovery.set_intent_id(intent_id.clone());

        let act = recovery
            .step(
                &serde_json::json!({
                    "batchStarted": {
                        "id": "batch-1",
                        "intentIdHashes": [intent_hash],
                        "batchExpiry": (512 * 168).to_string()
                    }
                }),
                &mut |_| {},
            )
            .unwrap();
        assert!(matches!(act, BatchAction::ConfirmRegistration { .. }));

        let leaf_txid = leaf_psbt.unsigned_tx.compute_txid();
        let act = recovery
            .step(
                &serde_json::json!({
                    "treeTx": {
                        "id": "batch-1",
                        "batchIndex": 0,
                        "txid": leaf_txid.to_string(),
                        "tx": encode_psbt_base64(&leaf_psbt),
                        "children": {}
                    }
                }),
                &mut |_| {},
            )
            .unwrap();
        assert!(matches!(act, BatchAction::Wait));

        let mut ctr = 1u8;
        let act = recovery
            .step(
                &serde_json::json!({
                    "treeSigningStarted": {
                        "id": "batch-1",
                        "cosignersPubkeys": [
                            hex::encode(cosigner.public_key().serialize()),
                            hex::encode(server_kp.public_key().serialize()),
                        ],
                        "unsignedCommitmentTx": encode_psbt_base64(&commitment_psbt),
                    }
                }),
                &mut |buf| {
                    buf.fill(ctr);
                    ctr = ctr.wrapping_add(1);
                },
            )
            .unwrap();
        let BatchAction::SubmitNonces { tree_nonces, .. } = act else {
            panic!("expected SubmitNonces");
        };
        let our_pub_nonce_hex = tree_nonces.get(&leaf_txid.to_string()).unwrap().clone();

        // Server generates its own nonce & partial sig using musig2 (same BIP-327 spec).
        let msg = tree_tx_sighash(
            &leaf_psbt,
            &HashMap::from([(leaf_txid, leaf_psbt.clone())]),
            &commitment_psbt,
        )
        .unwrap();
        let srv_sec_nonce = SecNonceBuilder::from_pubkey(
            NonceSeed([0x42; 32]),
            to_musig_point(server_kp.public_key()).unwrap(),
        )
        .with_aggregated_pubkey(base_ctx.aggregated_pubkey::<Point>())
        .with_message(&msg)
        .build();
        let srv_pub_nonce_hex = hex::encode(srv_sec_nonce.public_nonce().serialize());

        let act = recovery
            .step(
                &serde_json::json!({
                    "treeNonces": {
                        "id": "batch-1",
                        "txid": leaf_txid.to_string(),
                        "nonces": {
                            hex::encode(cosigner.x_only_public_key().0.serialize()): our_pub_nonce_hex,
                            hex::encode(server_kp.x_only_public_key().0.serialize()): srv_pub_nonce_hex,
                        }
                    }
                }),
                &mut |_| {},
            )
            .unwrap();
        let BatchAction::SubmitSignatures {
            tree_signatures, ..
        } = act
        else {
            panic!("expected SubmitSignatures");
        };

        // Aggregate our partial signature with the server's partial signature and verify the
        // resulting BIP-340 Schnorr signature against the Taproot output key!
        let our_partial = musig2::PartialSignature::from_slice(
            &hex::decode(tree_signatures.get(&leaf_txid.to_string()).unwrap()).unwrap(),
        )
        .unwrap();
        let our_pub_nonce =
            PubNonce::from_bytes(&hex::decode(&our_pub_nonce_hex).unwrap()).unwrap();
        let agg_nonce: AggNonce = [our_pub_nonce, srv_sec_nonce.public_nonce()].iter().sum();
        let tweak = MaybeScalar::from_slice(tap_tree.tap_tweak().as_byte_array()).unwrap();
        let tweaked_ctx = base_ctx.with_xonly_tweak(tweak).unwrap();
        let srv_partial: musig2::PartialSignature = musig2::sign_partial(
            &tweaked_ctx,
            Scalar::from_slice(&server_kp.secret_bytes()).unwrap(),
            srv_sec_nonce,
            &agg_nonce,
            msg,
        )
        .unwrap();
        let final_sig: musig2::CompactSignature = musig2::aggregate_partial_signatures(
            &tweaked_ctx,
            &agg_nonce,
            [our_partial, srv_partial],
            msg,
        )
        .unwrap();
        let schnorr_sig =
            bitcoin::secp256k1::schnorr::Signature::from_slice(&final_sig.serialize()).unwrap();
        secp.verify_schnorr(
            &schnorr_sig,
            &Message::from_digest(msg),
            &tap_tree.output_key().to_x_only_public_key(),
        )
        .expect("aggregated MuSig2 signature must verify against Taproot output key");

        let act = recovery
            .step(
                &serde_json::json!({
                    "batchFinalized": {
                        "id": "batch-1",
                        "commitmentTxid": commitment_psbt.unsigned_tx.compute_txid().to_string(),
                    }
                }),
                &mut |_| {},
            )
            .unwrap();
        assert!(matches!(act, BatchAction::Finalized { .. }));
    }

    #[test]
    fn sign_refund_checkpoints_verifies_server_signatures_and_rejects_substitution() {
        let (escrow, key) = sample_escrow();
        let server_kp = test_keypair(3);
        let dest = ArkAddress::decode(
            "tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x",
        )
        .unwrap();
        let info = ArkServerInfo {
            signer_pubkey: server_kp.public_key().to_string(),
            forfeit_pubkey: server_kp.public_key().to_string(),
            checkpoint_tapscript: "51".into(),
            dust: 330,
            vtxo_min_amount: Some(330),
            digest: "d".into(),
        };
        let (mut expected_ark, expected_cp) =
            build_live_refund_psbts(&escrow, escrow.amount, dest, &info).unwrap();
        sign_psbt_script_input(&mut expected_ark, 0, key.keypair()).unwrap();
        let expected_ark_b64 = encode_psbt_base64(&expected_ark);
        let expected_cp_b64 = encode_psbt_base64(&expected_cp);

        let mut server_signed_ark = expected_ark.clone();
        sign_psbt_script_input(&mut server_signed_ark, 0, server_kp).unwrap();
        let server_signed_ark_b64 = encode_psbt_base64(&server_signed_ark);

        let mut server_signed_cp = expected_cp.clone();
        sign_psbt_script_input(&mut server_signed_cp, 0, server_kp).unwrap();
        let server_signed_cp_b64 = encode_psbt_base64(&server_signed_cp);

        // 1. Valid server-signed ark_tx + checkpoint succeeds and produces both signatures.
        let finalized = sign_refund_checkpoints(
            &escrow,
            &key,
            &expected_ark_b64,
            &server_signed_ark_b64,
            std::slice::from_ref(&expected_cp_b64),
            std::slice::from_ref(&server_signed_cp_b64),
        )
        .unwrap();
        let final_cp = decode_psbt_base64(&finalized[0]).unwrap();
        assert_eq!(final_cp.unsigned_tx, expected_cp.unsigned_tx);
        assert_eq!(final_cp.inputs[0].tap_script_sigs.len(), 2);

        // 2. Unsigned returned ark_tx is rejected.
        assert!(sign_refund_checkpoints(
            &escrow,
            &key,
            &expected_ark_b64,
            &expected_ark_b64,
            std::slice::from_ref(&expected_cp_b64),
            std::slice::from_ref(&server_signed_cp_b64),
        )
        .is_err());

        // 3. Unsigned returned checkpoint is rejected.
        assert!(sign_refund_checkpoints(
            &escrow,
            &key,
            &expected_ark_b64,
            &server_signed_ark_b64,
            std::slice::from_ref(&expected_cp_b64),
            std::slice::from_ref(&expected_cp_b64),
        )
        .is_err());

        // 4. Malicious server substituting an arbitrary checkpoint PSBT is rejected.
        let mut substituted_cp = expected_cp.clone();
        substituted_cp.unsigned_tx.output[0].value = Amount::from_sat(10_000);
        sign_psbt_script_input(&mut substituted_cp, 0, server_kp).unwrap();
        let substituted_cp_b64 = encode_psbt_base64(&substituted_cp);
        assert!(sign_refund_checkpoints(
            &escrow,
            &key,
            &expected_ark_b64,
            &server_signed_ark_b64,
            std::slice::from_ref(&expected_cp_b64),
            std::slice::from_ref(&substituted_cp_b64),
        )
        .is_err());
    }
}
