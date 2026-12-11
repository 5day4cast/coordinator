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
/// Mirrors `ark_core::unilateral_exit::build_unilateral_exit_tree_txids`.
pub fn exit_tree_txids(chain: &[IndexerChainEntry], ark_txid: Txid) -> Result<Vec<Txid>, String> {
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

    fn visit(
        current: Txid,
        map: &HashMap<Txid, ParsedNode>,
        visiting: &mut HashSet<Txid>,
        visited: &mut HashSet<Txid>,
        sorted: &mut Vec<Txid>,
    ) -> Result<bool, String> {
        if visited.contains(&current) {
            return Ok(true);
        }
        if !visiting.insert(current) {
            return Err("arkd vtxo chain traversal led to a cycle".into());
        }
        let node = map
            .get(&current)
            .ok_or_else(|| format!("could not find vtxo chain entry for txid {current}"))?;
        if node.spends.is_empty() {
            return Err(format!(
                "dead end reached at txid {current} with no commitment transaction"
            ));
        }

        let mut reached_commitment = false;
        for &parent in &node.spends {
            let parent_node = map.get(&parent).ok_or_else(|| {
                format!("could not find vtxo chain entry for parent txid {parent}")
            })?;
            if parent_node.is_commitment {
                reached_commitment = true;
            } else {
                reached_commitment |= visit(parent, map, visiting, visited, sorted)?;
            }
        }

        visiting.remove(&current);
        visited.insert(current);
        sorted.push(current);
        Ok(reached_commitment)
    }

    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    let mut sorted = Vec::new();
    if !visit(ark_txid, &map, &mut visiting, &mut visited, &mut sorted)? {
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

    Ok(finalized)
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
}
