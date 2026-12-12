//! I/O-free Arkade unilateral exit (unroll) tree ordering and PSBT finalization.
//!
//! Works on both native and `wasm32-unknown-unknown` without pulling in `ark-core`. Native tests
//! cross-verify tree ordering and witness finalization against `ark-core`.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::str::FromStr;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bitcoin::consensus::encode::deserialize_hex;
use bitcoin::consensus::Decodable;
use bitcoin::opcodes::all::{OP_CHECKSIG, OP_CHECKSIGVERIFY};
use bitcoin::psbt;
use bitcoin::script::Instruction;
use bitcoin::{Psbt, ScriptBuf, TapLeafHash, Transaction, Txid, VarInt, Witness, XOnlyPublicKey};
use serde::{Deserialize, Deserializer};

/// Input index spent by every Arkade virtual transaction in a unilateral exit chain.
const VTXO_INPUT_INDEX: usize = 0;

/// PSBT proprietary key `"condition"` under type 222 (extra witness elements such as preimages).
const VTXO_CONDITION_KEY: [u8; 9] = *b"condition";

/// Hard upper bound on the number of virtual transactions in an unroll chain.
pub const MAX_CHAIN_NODES: usize = 512;

/// Hard upper bound on DFS traversal depth when ordering an unroll chain.
pub const MAX_CHAIN_DEPTH: usize = 128;

/// One entry from arkd's `GET /v1/indexer/vtxo/{txid}/{vout}/chain` response.
#[derive(Debug, Clone, Deserialize)]
pub struct IndexerChainEntry {
    pub txid: String,
    #[serde(default, rename = "type", deserialize_with = "de_string_or_int")]
    pub tx_type: String,
    #[serde(default)]
    pub spends: Vec<String>,
}

/// Paginated response from arkd's `GET /v1/indexer/vtxo/{txid}/{vout}/chain`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VtxoChainResponse {
    #[serde(default)]
    pub chain: Vec<IndexerChainEntry>,
    #[serde(default, alias = "nextPageToken")]
    pub next_page_token: String,
}

/// Response from arkd's `GET /v1/indexer/virtualTx/{txids}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VirtualTxsResponse {
    #[serde(default)]
    pub txs: Vec<String>,
}

fn de_string_or_int<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    struct Visitor;
    impl serde::de::Visitor<'_> for Visitor {
        type Value = String;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("string or integer")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(v.to_owned())
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(v.to_string())
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(v.to_string())
        }
    }
    d.deserialize_any(Visitor)
}

fn is_commitment_type(tx_type: &str) -> bool {
    let normalized = tx_type.trim().to_ascii_uppercase();
    matches!(
        normalized.as_str(),
        "CHAINED_TX_TYPE_COMMITMENT" | "COMMITMENT" | "1"
    )
}

/// Topologically sort every virtual ancestor of `ark_txid` (parent-first, ending with `ark_txid`),
/// stopping at on-chain commitment transactions.
///
/// Mirrors `ark_core::unilateral_exit::build_unilateral_exit_tree_txids`, using an explicit
/// iterative traversal with strict depth and node caps so malicious `arkd` responses cannot
/// overflow the stack or exhaust memory.
pub fn exit_tree_txids(chain: &[IndexerChainEntry], ark_txid: Txid) -> Result<Vec<Txid>, String> {
    if chain.len() > MAX_CHAIN_NODES * 4 {
        return Err(format!(
            "arkd vtxo chain has {} entries, exceeding limit {}",
            chain.len(),
            MAX_CHAIN_NODES * 4
        ));
    }
    struct ParsedNode {
        is_commitment: bool,
        spends: Vec<Txid>,
    }

    let mut map: HashMap<Txid, ParsedNode> = HashMap::with_capacity(chain.len());
    for entry in chain {
        let txid = Txid::from_str(entry.txid.trim())
            .map_err(|e| format!("invalid txid {} in arkd vtxo chain: {e}", entry.txid))?;
        let mut spends = Vec::with_capacity(entry.spends.len());
        for parent in &entry.spends {
            let parent_txid = Txid::from_str(parent.trim())
                .map_err(|e| format!("invalid parent txid {parent} in arkd vtxo chain: {e}"))?;
            spends.push(parent_txid);
        }
        map.insert(
            txid,
            ParsedNode {
                is_commitment: is_commitment_type(&entry.tx_type),
                spends,
            },
        );
    }

    struct Frame {
        txid: Txid,
        next_parent: usize,
        reached_commitment: bool,
    }

    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    let mut sorted = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();

    let push_node = |txid: Txid,
                     map: &HashMap<Txid, ParsedNode>,
                     visiting: &mut HashSet<Txid>,
                     visited: &HashSet<Txid>,
                     stack: &mut Vec<Frame>|
     -> Result<(), String> {
        if !visiting.insert(txid) {
            return Err("arkd vtxo chain traversal led to a cycle".into());
        }
        if stack.len() >= MAX_CHAIN_DEPTH {
            return Err(format!(
                "arkd vtxo chain exceeds maximum depth of {MAX_CHAIN_DEPTH}"
            ));
        }
        if visited.len() + visiting.len() > MAX_CHAIN_NODES {
            return Err(format!(
                "arkd vtxo chain exceeds maximum node count of {MAX_CHAIN_NODES}"
            ));
        }
        let node = map
            .get(&txid)
            .ok_or_else(|| format!("could not find vtxo chain entry for txid {txid}"))?;
        if node.spends.is_empty() {
            return Err(format!(
                "dead end reached at txid {txid} with no commitment transaction"
            ));
        }
        stack.push(Frame {
            txid,
            next_parent: 0,
            reached_commitment: false,
        });
        Ok(())
    };

    push_node(ark_txid, &map, &mut visiting, &visited, &mut stack)?;
    let mut root_reached = false;

    while let Some(frame) = stack.last_mut() {
        let txid = frame.txid;
        let node = &map[&txid];
        if frame.next_parent < node.spends.len() {
            let parent = node.spends[frame.next_parent];
            frame.next_parent += 1;
            let parent_node = map.get(&parent).ok_or_else(|| {
                format!("could not find vtxo chain entry for parent txid {parent}")
            })?;
            if parent_node.is_commitment || visited.contains(&parent) {
                frame.reached_commitment = true;
            } else {
                push_node(parent, &map, &mut visiting, &visited, &mut stack)?;
            }
        } else {
            let finished = stack.pop().expect("stack non-empty");
            visiting.remove(&finished.txid);
            visited.insert(finished.txid);
            sorted.push(finished.txid);
            if let Some(parent_frame) = stack.last_mut() {
                parent_frame.reached_commitment |= finished.reached_commitment;
            } else {
                root_reached = finished.reached_commitment;
            }
        }
    }

    if !root_reached {
        return Err(format!(
            "no path found from Ark transaction {ark_txid} to a commitment transaction"
        ));
    }
    Ok(sorted)
}

/// Finalize the virtual transactions in `ordered_txids` from arkd's base64 PSBTs and the on-chain
/// commitment transactions (`commitment_txs_hex`).
///
/// Mirrors `ark_core::unilateral_exit::finalize_unilateral_exit_tree`.
pub fn finalize_exit_txs(
    ordered_txids: &[Txid],
    psbts_b64: &[String],
    commitment_txs_hex: &[String],
) -> Result<Vec<Transaction>, String> {
    let (finalized, _) =
        finalize_exit_txs_with_commitments(ordered_txids, psbts_b64, commitment_txs_hex)?;
    Ok(finalized)
}

/// Finalize the virtual transactions for `escrow` and cryptographically verify that:
/// 1. The terminal transaction creates `escrow.outpoint` with `escrow.amount` and
///    `escrow.script.script_pubkey()`.
/// 2. Every returned transaction is a genuine backward Bitcoin `TxIn` ancestor of
///    `escrow.outpoint.txid`, rooted in the supplied on-chain commitment transactions, with no
///    unrelated decoy transactions smuggled ahead of the escrow chain.
pub fn finalize_exit_txs_for_escrow(
    ordered_txids: &[Txid],
    psbts_b64: &[String],
    commitment_txs_hex: &[String],
    escrow: &crate::escrow::Escrow,
) -> Result<Vec<Transaction>, String> {
    let (finalized, commitments) =
        finalize_exit_txs_with_commitments(ordered_txids, psbts_b64, commitment_txs_hex)?;
    verify_exit_txs_for_escrow(&finalized, &commitments, escrow)?;
    Ok(finalized)
}

/// Verify that `txs` form a valid, decoy-free Bitcoin `TxIn` ancestor graph rooted in
/// `commitments` and terminating at `escrow.outpoint` with the expected script and amount.
pub fn verify_exit_txs_for_escrow(
    txs: &[Transaction],
    commitments: &[Transaction],
    escrow: &crate::escrow::Escrow,
) -> Result<(), String> {
    if txs.is_empty() {
        return Err("unroll exit tree is empty".into());
    }
    if txs.len() > MAX_CHAIN_NODES {
        return Err(format!(
            "unroll exit tree has {} transactions, exceeding limit {MAX_CHAIN_NODES}",
            txs.len()
        ));
    }

    let mut tx_by_id: HashMap<Txid, &Transaction> = HashMap::with_capacity(txs.len());
    for tx in txs {
        tx_by_id.insert(tx.compute_txid(), tx);
    }
    let commitment_by_id: HashMap<Txid, &Transaction> = commitments
        .iter()
        .map(|tx| (tx.compute_txid(), tx))
        .collect();

    let escrow_tx = tx_by_id
        .get(&escrow.outpoint.txid)
        .copied()
        .ok_or_else(|| {
            format!(
                "unroll exit tree does not contain escrow transaction {}",
                escrow.outpoint.txid
            )
        })?;
    let escrow_output = escrow_tx
        .output
        .get(escrow.outpoint.vout as usize)
        .ok_or_else(|| {
            format!(
                "escrow transaction {} has no output {}",
                escrow.outpoint.txid, escrow.outpoint.vout
            )
        })?;
    let expected_script = escrow.script.script_pubkey();
    if escrow_output.script_pubkey != expected_script {
        return Err(format!(
            "escrow output {} script does not match expected escrow taproot script",
            escrow.outpoint
        ));
    }
    if escrow_output.value != escrow.amount {
        return Err(format!(
            "escrow output {} value {} does not match expected escrow amount {}",
            escrow.outpoint, escrow_output.value, escrow.amount
        ));
    }

    // Walk backward from escrow.outpoint.txid over actual Bitcoin TxIn previous_output links.
    let mut reachable: HashSet<Txid> = HashSet::with_capacity(tx_by_id.len());
    let mut stack: Vec<Txid> = vec![escrow.outpoint.txid];
    let mut reached_commitment = false;

    while let Some(txid) = stack.pop() {
        if !reachable.insert(txid) {
            continue;
        }
        let tx = tx_by_id[&txid];
        if tx.input.is_empty() {
            return Err(format!("unroll transaction {txid} has no inputs"));
        }
        for input in &tx.input {
            let prev = input.previous_output;
            if let Some(parent_tx) = tx_by_id.get(&prev.txid) {
                if parent_tx.output.get(prev.vout as usize).is_none() {
                    return Err(format!(
                        "unroll transaction {txid} references missing output {prev}"
                    ));
                }
                stack.push(prev.txid);
            } else if let Some(commit_tx) = commitment_by_id.get(&prev.txid) {
                if commit_tx.output.get(prev.vout as usize).is_none() {
                    return Err(format!(
                        "unroll transaction {txid} references missing commitment output {prev}"
                    ));
                }
                reached_commitment = true;
            } else {
                return Err(format!(
                    "unroll transaction {txid} spends unknown parent outpoint {prev}"
                ));
            }
        }
    }

    if !reached_commitment {
        return Err(format!(
            "escrow transaction {} does not trace back to any supplied commitment transaction",
            escrow.outpoint.txid
        ));
    }
    if reachable.len() != tx_by_id.len() {
        return Err(
            "unroll exit tree contains decoy transaction(s) not on the escrow's Bitcoin ancestry"
                .into(),
        );
    }
    Ok(())
}

fn finalize_exit_txs_with_commitments(
    ordered_txids: &[Txid],
    psbts_b64: &[String],
    commitment_txs_hex: &[String],
) -> Result<(Vec<Transaction>, Vec<Transaction>), String> {
    if ordered_txids.len() > MAX_CHAIN_NODES {
        return Err(format!(
            "ordered exit tree has {} transactions, exceeding limit {MAX_CHAIN_NODES}",
            ordered_txids.len()
        ));
    }
    if psbts_b64.len() > MAX_CHAIN_NODES * 2 {
        return Err(format!(
            "virtual transaction batch has {} entries, exceeding limit {}",
            psbts_b64.len(),
            MAX_CHAIN_NODES * 2
        ));
    }
    if commitment_txs_hex.len() > MAX_CHAIN_NODES {
        return Err(format!(
            "commitment transaction batch has {} entries, exceeding limit {MAX_CHAIN_NODES}",
            commitment_txs_hex.len()
        ));
    }
    let mut psbt_by_txid: HashMap<Txid, Psbt> = HashMap::with_capacity(psbts_b64.len());
    for raw_b64 in psbts_b64 {
        let bytes = BASE64
            .decode(raw_b64.trim())
            .map_err(|e| format!("invalid base64 virtual transaction PSBT: {e}"))?;
        let psbt = Psbt::deserialize(&bytes)
            .map_err(|e| format!("invalid virtual transaction PSBT: {e}"))?;
        psbt_by_txid.insert(psbt.unsigned_tx.compute_txid(), psbt);
    }

    let mut commitments = Vec::with_capacity(commitment_txs_hex.len());
    for raw_hex in commitment_txs_hex {
        let tx: Transaction = deserialize_hex(raw_hex.trim())
            .map_err(|e| format!("invalid commitment transaction hex: {e}"))?;
        commitments.push(tx);
    }

    let mut ordered_psbts = Vec::with_capacity(ordered_txids.len());
    for txid in ordered_txids {
        let psbt = psbt_by_txid
            .get(txid)
            .cloned()
            .ok_or_else(|| format!("arkd did not return virtual transaction {txid}"))?;
        ordered_psbts.push(psbt);
    }

    let mut finalized = Vec::with_capacity(ordered_psbts.len());
    for psbt in &ordered_psbts {
        let mut psbt = psbt.clone();
        let prevout = psbt
            .unsigned_tx
            .input
            .get(VTXO_INPUT_INDEX)
            .ok_or_else(|| {
                format!(
                    "virtual transaction {} has no input {VTXO_INPUT_INDEX}",
                    psbt.unsigned_tx.compute_txid()
                )
            })?
            .previous_output;

        let witness_utxo = ordered_psbts
            .iter()
            .map(|p| &p.unsigned_tx)
            .chain(commitments.iter())
            .find_map(|tx| {
                (tx.compute_txid() == prevout.txid)
                    .then(|| tx.output.get(prevout.vout as usize).cloned())
                    .flatten()
            })
            .ok_or_else(|| format!("no witness UTXO found for virtual tx outpoint {prevout}"))?;

        let input = psbt.inputs.get_mut(VTXO_INPUT_INDEX).ok_or_else(|| {
            format!(
                "virtual transaction PSBT {} missing input metadata",
                psbt.unsigned_tx.compute_txid()
            )
        })?;
        input.witness_utxo = Some(witness_utxo);

        if let Some(tap_key_sig) = input.tap_key_sig {
            input.final_script_witness = Some(Witness::p2tr_key_spend(&tap_key_sig));
        } else {
            input.final_script_witness = Some(finalize_taproot_script_spend_witness(input)?);
        }

        let tx = psbt
            .extract_tx()
            .map_err(|e| format!("failed to extract finalized virtual transaction: {e}"))?;
        finalized.push(tx);
    }

    Ok((finalized, commitments))
}

fn finalize_taproot_script_spend_witness(input: &psbt::Input) -> Result<Witness, String> {
    for (control_block, (script, leaf_version)) in &input.tap_scripts {
        let leaf_hash = TapLeafHash::from_script(script, *leaf_version);
        let pubkeys = extract_checksig_pubkeys(script);
        if pubkeys.is_empty() {
            continue;
        }
        let signatures = pubkeys
            .iter()
            .map(|pk| {
                input
                    .tap_script_sigs
                    .get(&(*pk, leaf_hash))
                    .map(|sig| sig.to_vec())
            })
            .collect::<Option<Vec<_>>>();
        let Some(signatures) = signatures else {
            continue;
        };

        let mut witness = Witness::new();
        for sig in signatures.into_iter().rev() {
            witness.push(sig);
        }
        for elem in condition_witness_elements(input)? {
            witness.push(elem);
        }
        witness.push(script.as_bytes());
        witness.push(control_block.serialize());
        return Ok(witness);
    }
    Err("no satisfiable taproot script-spend leaf found in virtual transaction PSBT".into())
}

fn extract_checksig_pubkeys(script: &ScriptBuf) -> Vec<XOnlyPublicKey> {
    let instructions: Vec<_> = script.instructions().filter_map(Result::ok).collect();
    let mut pubkeys = Vec::new();
    for window in instructions.windows(2) {
        if let (Instruction::PushBytes(bytes), Instruction::Op(op)) = (&window[0], &window[1]) {
            if bytes.len() == 32 && (*op == OP_CHECKSIG || *op == OP_CHECKSIGVERIFY) {
                if let Ok(pk) = XOnlyPublicKey::from_slice(bytes.as_bytes()) {
                    pubkeys.push(pk);
                }
            }
        }
    }
    pubkeys
}

fn condition_witness_elements(input: &psbt::Input) -> Result<Vec<Vec<u8>>, String> {
    let condition_key = psbt::raw::Key {
        type_value: 222,
        key: VTXO_CONDITION_KEY.to_vec(),
    };
    let Some(data) = input.unknown.get(&condition_key) else {
        return Ok(Vec::new());
    };
    let mut cursor = Cursor::new(data);
    let count = VarInt::consensus_decode(&mut cursor)
        .map_err(|e| format!("failed to decode virtual tx condition count: {e}"))?
        .0;
    let count_end =
        usize::try_from(cursor.position()).map_err(|_| "condition cursor overflow".to_owned())?;
    let remaining = data.len().saturating_sub(count_end);
    let count = usize::try_from(count).map_err(|_| "condition count overflow".to_owned())?;
    if count > remaining {
        return Err(format!(
            "condition witness count {count} exceeds remaining buffer {remaining}"
        ));
    }
    let mut elements = Vec::with_capacity(count);
    for _ in 0..count {
        let len = VarInt::consensus_decode(&mut cursor)
            .map_err(|e| format!("failed to decode virtual tx condition element length: {e}"))?
            .0;
        let len = usize::try_from(len).map_err(|_| "condition length overflow".to_owned())?;
        let start = usize::try_from(cursor.position())
            .map_err(|_| "condition cursor overflow".to_owned())?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| "condition end overflow".to_owned())?;
        if data.len() < end {
            return Err(format!(
                "condition witness element too short: expected {len} bytes"
            ));
        }
        elements.push(data[start..end].to_vec());
        cursor.set_position(end as u64);
    }
    Ok(elements)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::absolute::LockTime;
    use bitcoin::consensus::encode::serialize_hex;
    use bitcoin::hashes::Hash;
    use bitcoin::key::{Keypair, Secp256k1};
    use bitcoin::secp256k1::Message;
    use bitcoin::sighash::{Prevouts, SighashCache};
    use bitcoin::taproot::{LeafVersion, TaprootBuilder};
    use bitcoin::transaction::Version;
    use bitcoin::{Amount, OutPoint, ScriptBuf, Sequence, TapSighashType, TxIn, TxOut};

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    #[test]
    fn orders_linear_and_dag_chains_parent_first() {
        let commit = txid(1);
        let tree_a = txid(2);
        let tree_b = txid(3);
        let ark = txid(4);
        let entries = vec![
            IndexerChainEntry {
                txid: commit.to_string(),
                tx_type: "CHAINED_TX_TYPE_COMMITMENT".into(),
                spends: vec![],
            },
            IndexerChainEntry {
                txid: tree_a.to_string(),
                tx_type: "CHAINED_TX_TYPE_TREE".into(),
                spends: vec![commit.to_string()],
            },
            IndexerChainEntry {
                txid: tree_b.to_string(),
                tx_type: "CHAINED_TX_TYPE_CHECKPOINT".into(),
                spends: vec![tree_a.to_string()],
            },
            IndexerChainEntry {
                txid: ark.to_string(),
                tx_type: "CHAINED_TX_TYPE_ARK".into(),
                spends: vec![tree_b.to_string(), tree_a.to_string()],
            },
        ];
        let ordered = exit_tree_txids(&entries, ark).unwrap();
        assert_eq!(ordered, vec![tree_a, tree_b, ark]);
    }

    #[test]
    fn rejects_cycle_and_dead_end() {
        let a = txid(10);
        let b = txid(11);
        let cyclic = vec![
            IndexerChainEntry {
                txid: a.to_string(),
                tx_type: "CHAINED_TX_TYPE_ARK".into(),
                spends: vec![b.to_string()],
            },
            IndexerChainEntry {
                txid: b.to_string(),
                tx_type: "CHAINED_TX_TYPE_TREE".into(),
                spends: vec![a.to_string()],
            },
        ];
        assert!(exit_tree_txids(&cyclic, a).unwrap_err().contains("cycle"));

        let dead = vec![IndexerChainEntry {
            txid: a.to_string(),
            tx_type: "CHAINED_TX_TYPE_ARK".into(),
            spends: vec![],
        }];
        assert!(exit_tree_txids(&dead, a).unwrap_err().contains("dead end"));
    }

    #[test]
    fn finalizes_key_spend_and_script_spend_virtual_txs() {
        let secp = Secp256k1::new();
        let tree_kp = Keypair::from_seckey_slice(&secp, &[0x11; 32]).unwrap();
        let leaf_kp = Keypair::from_seckey_slice(&secp, &[0x22; 32]).unwrap();
        let (tree_xonly, _) = tree_kp.x_only_public_key();
        let (leaf_xonly, _) = leaf_kp.x_only_public_key();

        let commit_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(100_000),
                script_pubkey: ScriptBuf::new_p2tr(&secp, tree_xonly, None),
            }],
        };

        // Leaf script: <leaf_xonly> OP_CHECKSIG
        let leaf_script = bitcoin::Script::builder()
            .push_x_only_key(&leaf_xonly)
            .push_opcode(OP_CHECKSIG)
            .into_script();
        let spend_info = TaprootBuilder::new()
            .add_leaf(0, leaf_script.clone())
            .unwrap()
            .finalize(&secp, tree_xonly)
            .unwrap();
        let control_block = spend_info
            .control_block(&(leaf_script.clone(), LeafVersion::TapScript))
            .unwrap();

        // Virtual tx 1 (key spend of commit_tx:0 -> taproot script-tree output + P2A anchor).
        let tree_unsigned = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(commit_tx.compute_txid(), 0),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                ..TxIn::default()
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(100_000),
                    script_pubkey: ScriptBuf::new_p2tr_tweaked(spend_info.output_key()),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: crate::fees::p2a_script(),
                },
            ],
        };
        let mut tree_psbt = Psbt::from_unsigned_tx(tree_unsigned.clone()).unwrap();
        let tree_sighash = SighashCache::new(&tree_unsigned)
            .taproot_key_spend_signature_hash(
                0,
                &Prevouts::All(&[commit_tx.output[0].clone()]),
                TapSighashType::Default,
            )
            .unwrap();
        let tweaked_tree = bitcoin::key::TapTweak::tap_tweak(tree_kp, &secp, None).to_keypair();
        tree_psbt.inputs[0].tap_key_sig = Some(bitcoin::taproot::Signature {
            signature: secp.sign_schnorr_no_aux_rand(
                &Message::from_digest(tree_sighash.to_byte_array()),
                &tweaked_tree,
            ),
            sighash_type: TapSighashType::Default,
        });

        // Virtual tx 2 (script spend of tree_unsigned:0 -> final escrow output + P2A anchor).
        let ark_unsigned = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(tree_unsigned.compute_txid(), 0),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                ..TxIn::default()
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(100_000),
                    script_pubkey: ScriptBuf::new_p2tr(&secp, leaf_xonly, None),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: crate::fees::p2a_script(),
                },
            ],
        };
        let mut ark_psbt = Psbt::from_unsigned_tx(ark_unsigned.clone()).unwrap();
        let leaf_hash = TapLeafHash::from_script(&leaf_script, LeafVersion::TapScript);
        let ark_sighash = SighashCache::new(&ark_unsigned)
            .taproot_script_spend_signature_hash(
                0,
                &Prevouts::All(&[tree_unsigned.output[0].clone()]),
                leaf_hash,
                TapSighashType::Default,
            )
            .unwrap();
        let sig = bitcoin::taproot::Signature {
            signature: secp.sign_schnorr_no_aux_rand(
                &Message::from_digest(ark_sighash.to_byte_array()),
                &leaf_kp,
            ),
            sighash_type: TapSighashType::Default,
        };
        ark_psbt.inputs[0]
            .tap_scripts
            .insert(control_block, (leaf_script, LeafVersion::TapScript));
        ark_psbt.inputs[0]
            .tap_script_sigs
            .insert((leaf_xonly, leaf_hash), sig);

        let ordered = vec![tree_unsigned.compute_txid(), ark_unsigned.compute_txid()];
        let finalized = finalize_exit_txs(
            &ordered,
            &[
                BASE64.encode(tree_psbt.serialize()),
                BASE64.encode(ark_psbt.serialize()),
            ],
            &[serialize_hex(&commit_tx)],
        )
        .unwrap();

        assert_eq!(finalized.len(), 2);
        assert_eq!(finalized[0].compute_txid(), tree_unsigned.compute_txid());
        assert_eq!(finalized[0].input[0].witness.len(), 1);
        assert_eq!(finalized[1].compute_txid(), ark_unsigned.compute_txid());
        assert_eq!(finalized[1].input[0].witness.len(), 3);

        #[cfg(feature = "native")]
        {
            let tree = ark_core::unilateral_exit::UnilateralExitTree::new(
                vec![commit_tx.compute_txid()],
                vec![vec![tree_psbt, ark_psbt]],
            );
            let ark_core_finalized =
                ark_core::unilateral_exit::finalize_unilateral_exit_tree(&tree, &[commit_tx])
                    .unwrap();
            assert_eq!(ark_core_finalized.len(), 1);
            assert_eq!(ark_core_finalized[0], finalized);
        }
    }

    #[test]
    fn rejects_excessive_chain_depth_and_decoy_exit_txs() {
        let mut deep = Vec::new();
        let commit = Txid::from_byte_array([0xAA; 32]);
        deep.push(IndexerChainEntry {
            txid: commit.to_string(),
            tx_type: "CHAINED_TX_TYPE_COMMITMENT".into(),
            spends: vec![],
        });
        let mut prev = commit;
        for i in 1..=(MAX_CHAIN_DEPTH + 2) {
            let mut bytes = [0u8; 32];
            bytes[0..8].copy_from_slice(&(i as u64).to_le_bytes());
            let cur = Txid::from_byte_array(bytes);
            deep.push(IndexerChainEntry {
                txid: cur.to_string(),
                tx_type: "CHAINED_TX_TYPE_TREE".into(),
                spends: vec![prev.to_string()],
            });
            prev = cur;
        }
        assert!(exit_tree_txids(&deep, prev).unwrap_err().contains("depth"));

        let secp = Secp256k1::new();
        let kp = |b: u8| Keypair::from_seckey_slice(&secp, &[b; 32]).unwrap();
        let escrow_script =
            coordinator_ark_escrow::EntryEscrow::new(coordinator_ark_escrow::EscrowTerms {
                player: kp(1).x_only_public_key().0,
                coordinator: kp(2).x_only_public_key().0,
                server: kp(3).x_only_public_key().0,
                refund_locktime: LockTime::from_consensus(1_800_000_000),
                unilateral_refund_delay: coordinator_ark_escrow::RelativeTimelock::Seconds(1024),
                exit_delay: coordinator_ark_escrow::RelativeTimelock::Seconds(512),
            })
            .unwrap();
        let commit_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: ScriptBuf::new(),
                },
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: ScriptBuf::new(),
                },
            ],
        };
        let escrow_tx = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(commit_tx.compute_txid(), 0),
                sequence: Sequence::MAX,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: escrow_script.script_pubkey(),
            }],
        };
        let decoy_tx = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(commit_tx.compute_txid(), 1),
                sequence: Sequence::MAX,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let escrow = crate::escrow::Escrow {
            outpoint: OutPoint::new(escrow_tx.compute_txid(), 0),
            amount: Amount::from_sat(10_000),
            script: escrow_script,
        };
        assert!(verify_exit_txs_for_escrow(
            std::slice::from_ref(&escrow_tx),
            std::slice::from_ref(&commit_tx),
            &escrow,
        )
        .is_ok());
        assert!(
            verify_exit_txs_for_escrow(&[decoy_tx, escrow_tx], &[commit_tx], &escrow)
                .unwrap_err()
                .contains("decoy")
        );
    }
}
