//! Which recovery transactions can be fee bumped, and the child that bumps them.
//!
//! Outcome, expiry and split transactions are signed at a fixed fee rate. The win transaction
//! cannot pay for them: it waits `delta` blocks behind the split. Contracts built without anchors
//! (every contract from before dlctix 0.2.0) cannot be bumped, so a recovery that does not
//! confirm in a fee spike can only wait. Contracts built with dlctix 0.2's anchors put a
//! pay-to-anchor (P2A) output last on each of those transactions: anyone can spend it in a child
//! transaction that pays for both (CPFP). [`bump_status`] finds it with dlctix's
//! `anchor::find_anchor`; an [`AnchorBumper`] builds the child, and [`FeeCoin`] is the one the
//! CLI uses, paying from a coin of the player's own. Arkade's virtual transactions carry an
//! anchor too and pay no fee at all; the same coin pays for them when an escrow is unrolled.

use bitcoin::key::{Keypair, Secp256k1, TapTweak};
use bitcoin::secp256k1::Message;
use bitcoin::sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType};
use bitcoin::transaction::{InputWeightPrediction, Version};
use bitcoin::{
    ecdsa, taproot, Amount, CompressedPublicKey, FeeRate, OutPoint, PrivateKey, ScriptBuf,
    Transaction, TxOut, Witness,
};
use dlctix::anchor::{cpfp_child_template, find_anchor, CpfpFundingInput};
use serde::Serialize;

/// Maximum fee rate (sat/vB) accepted by recovery transaction builders and fee estimators.
pub const MAX_FEE_RATE_SAT_VB: f64 = 1_000.0;

/// Maximum `FeeRate` accepted by recovery transaction signers (`1_000 sat/vB = 250_000 sat/kwu`).
pub const MAX_FEE_RATE: FeeRate = FeeRate::from_sat_per_kwu(250_000);

/// Validate that a `FeeRate` is within the safe recovery bounds (`[1, MAX_FEE_RATE_SAT_VB]`).
pub fn check_fee_rate(fee_rate: FeeRate) -> Result<(), String> {
    if fee_rate < FeeRate::from_sat_per_kwu(250) {
        return Err("the fee rate must be at least 1 sat/vB".into());
    }
    if fee_rate > MAX_FEE_RATE {
        return Err(format!(
            "fee rate {} sat/vB exceeds safety cap of {} sat/vB",
            fee_rate.to_sat_per_vb_ceil(),
            MAX_FEE_RATE_SAT_VB as u64
        ));
    }
    Ok(())
}

/// Parse and bound a user- or API-supplied sat/vB fee rate.
pub fn parse_bounded_fee_rate(sat_per_vb: f64) -> Result<FeeRate, String> {
    if !sat_per_vb.is_finite() || sat_per_vb < 1.0 {
        return Err("the fee rate must be at least 1 sat/vB".into());
    }
    if sat_per_vb > MAX_FEE_RATE_SAT_VB {
        return Err(format!(
            "fee rate {sat_per_vb} sat/vB exceeds safety cap of {} sat/vB",
            MAX_FEE_RATE_SAT_VB as u64
        ));
    }
    let fee_rate = FeeRate::from_sat_per_kwu((sat_per_vb * 250.0).ceil() as u64);
    check_fee_rate(fee_rate)?;
    Ok(fee_rate)
}

/// The pay-to-anchor output script: `OP_1 <0x4e73>`.
pub fn p2a_script() -> ScriptBuf {
    dlctix::anchor::anchor_script_pubkey()
}

/// Whether a transaction can be fee bumped, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BumpStatus {
    /// No anchor: the transaction pays what it was signed with, and cannot be bumped.
    Fixed { fee_sat: Option<u64> },
    /// A child spending this anchor can pay for the transaction. `fee_sat` is what the
    /// transaction pays on its own, if known.
    Anchor {
        outpoint: OutPoint,
        value_sat: u64,
        fee_sat: Option<u64>,
    },
}

impl BumpStatus {
    pub fn describe(&self) -> String {
        match self {
            BumpStatus::Fixed { fee_sat: Some(fee) } => format!(
                "pays the fixed {fee} sat fee it was signed with; it has no anchor and cannot be fee bumped"
            ),
            BumpStatus::Fixed { fee_sat: None } => {
                "pays the fee it was signed with; it has no anchor and cannot be fee bumped".into()
            }
            BumpStatus::Anchor {
                outpoint,
                fee_sat: Some(fee),
                ..
            } => format!(
                "pays {fee} sat on its own and can be fee bumped by a child spending its anchor {outpoint}"
            ),
            BumpStatus::Anchor { outpoint, .. } => {
                format!("can be fee bumped by a child spending its anchor {outpoint}")
            }
        }
    }

    /// The fee an anchored transaction pays on its own, if that is below `target` for its size:
    /// the transaction a child should bump. `None` when it has no anchor or pays enough.
    pub fn below(&self, tx: &Transaction, target: FeeRate) -> Option<Amount> {
        let BumpStatus::Anchor {
            fee_sat: Some(fee), ..
        } = self
        else {
            return None;
        };
        let fee = Amount::from_sat(*fee);
        let wanted = target.fee_vb(tx.weight().to_vbytes_ceil())?;
        (fee < wanted).then_some(fee)
    }
}

/// `tx`'s anchor, if it has one. `fee` is what it pays, if known (its inputs' values).
pub fn bump_status(tx: &Transaction, fee: Option<Amount>) -> BumpStatus {
    match find_anchor(tx) {
        Some((outpoint, output)) => BumpStatus::Anchor {
            outpoint,
            value_sat: output.value.to_sat(),
            fee_sat: fee.map(Amount::to_sat),
        },
        None => BumpStatus::Fixed {
            fee_sat: fee.map(Amount::to_sat),
        },
    }
}

/// What `fee` on `tx` comes to per vbyte, rounded up, for messages.
pub fn sat_per_vb(tx: &Transaction, fee: Amount) -> u64 {
    fee.to_sat().div_ceil(tx.weight().to_vbytes_ceil().max(1))
}

/// Builds a signed child that spends a parent's anchor so that the parent, paying `parent_fee`
/// on its own, and the child together pay `fee_rate`. The child goes out with its parent, as a
/// package where the parent cannot relay alone.
pub trait AnchorBumper {
    fn bump(
        &self,
        parent: &Transaction,
        parent_fee: Amount,
        fee_rate: FeeRate,
    ) -> Result<Transaction, String>;
}

/// One confirmed coin of the player's, spendable by a single key, that pays for a CPFP child.
/// The coin's output is looked up on chain, not taken from the player, and the key must be the
/// one it pays: a P2WPKH output for the key, or a P2TR output for the key with no script tree
/// (BIP 86), as single-key wallets make them. Its change goes to `change`, by default back to
/// the coin's own address, so the same key can pay for the next child once it confirms. One
/// coin pays for one child.
pub struct FeeCoin {
    outpoint: OutPoint,
    prevout: TxOut,
    key: PrivateKey,
    change: ScriptBuf,
}

impl FeeCoin {
    pub fn new(
        outpoint: OutPoint,
        prevout: TxOut,
        key: PrivateKey,
        change: Option<ScriptBuf>,
    ) -> Result<Self, String> {
        let change = change.unwrap_or_else(|| prevout.script_pubkey.clone());
        let coin = Self {
            outpoint,
            prevout,
            key,
            change,
        };
        coin.input_weight()?;
        Ok(coin)
    }

    pub fn outpoint(&self) -> OutPoint {
        self.outpoint
    }

    pub fn value(&self) -> Amount {
        self.prevout.value
    }

    fn input_weight(&self) -> Result<InputWeightPrediction, String> {
        let secp = Secp256k1::new();
        let script = &self.prevout.script_pubkey;
        if *script == self.p2wpkh_script()? {
            Ok(InputWeightPrediction::P2WPKH_MAX)
        } else if *script == ScriptBuf::new_p2tr(&secp, self.keypair().x_only_public_key().0, None)
        {
            Ok(InputWeightPrediction::P2TR_KEY_DEFAULT_SIGHASH)
        } else {
            Err(format!(
                "the fee key does not spend {}: it must pay the key's P2WPKH or single-key P2TR address",
                self.outpoint
            ))
        }
    }

    fn p2wpkh_script(&self) -> Result<ScriptBuf, String> {
        let pubkey = CompressedPublicKey::from_private_key(&Secp256k1::new(), &self.key)
            .map_err(|_| "the fee key must be a compressed key".to_owned())?;
        Ok(ScriptBuf::new_p2wpkh(&pubkey.wpubkey_hash()))
    }

    fn keypair(&self) -> Keypair {
        Keypair::from_secret_key(&Secp256k1::new(), &self.key.inner)
    }

    /// Sign the coin's input, input 1 of `child`; input 0 is the anchor.
    fn sign(&self, child: &mut Transaction, anchor_output: TxOut) -> Result<(), String> {
        let secp = Secp256k1::new();
        let prevouts = [anchor_output, self.prevout.clone()];
        let mut cache = SighashCache::new(&*child);
        let witness = if self.prevout.script_pubkey.is_p2wpkh() {
            let sighash = cache
                .p2wpkh_signature_hash(
                    1,
                    &self.prevout.script_pubkey,
                    self.prevout.value,
                    EcdsaSighashType::All,
                )
                .map_err(|e| e.to_string())?;
            let signature = ecdsa::Signature::sighash_all(
                secp.sign_ecdsa(&Message::from(sighash), &self.key.inner),
            );
            Witness::p2wpkh(&signature, &self.key.public_key(&secp).inner)
        } else {
            let sighash = cache
                .taproot_key_spend_signature_hash(
                    1,
                    &Prevouts::All(&prevouts),
                    TapSighashType::Default,
                )
                .map_err(|e| e.to_string())?;
            let tweaked = self.keypair().tap_tweak(&secp, None).to_keypair();
            let signature = taproot::Signature {
                signature: secp.sign_schnorr_no_aux_rand(&Message::from(sighash), &tweaked),
                sighash_type: TapSighashType::Default,
            };
            Witness::p2tr_key_spend(&signature)
        };
        child.input[1].witness = witness;
        Ok(())
    }
}

impl AnchorBumper for FeeCoin {
    fn bump(
        &self,
        parent: &Transaction,
        parent_fee: Amount,
        fee_rate: FeeRate,
    ) -> Result<Transaction, String> {
        check_fee_rate(fee_rate)?;
        let (_, anchor_output) =
            find_anchor(parent).ok_or("the transaction has no anchor to spend")?;
        let anchor_output = anchor_output.clone();
        let mut child = cpfp_child_template(
            parent,
            parent_fee,
            &[CpfpFundingInput {
                outpoint: self.outpoint,
                prevout: self.prevout.clone(),
                weight: self.input_weight()?,
            }],
            self.change.clone(),
            fee_rate,
        )
        .map_err(|e| format!("cannot pay for the child from {}: {e}", self.outpoint))?;
        // A TRUC (version 3) parent, as Arkade's virtual transactions are, takes only a
        // version 3 child.
        if parent.version == Version(3) {
            child.version = Version(3);
        }
        self.sign(&mut child, anchor_output)?;
        Ok(child)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::absolute::LockTime;
    use bitcoin::hashes::Hash;
    use bitcoin::{Network, Txid};

    #[test]
    fn finds_a_p2a_anchor_or_reports_a_fixed_fee() {
        let mut tx = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![TxOut {
                value: Amount::from_sat(1000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        assert_eq!(
            bump_status(&tx, Some(Amount::from_sat(300))),
            BumpStatus::Fixed { fee_sat: Some(300) }
        );
        tx.output.push(TxOut {
            value: Amount::from_sat(240),
            script_pubkey: p2a_script(),
        });
        assert!(matches!(
            bump_status(&tx, None),
            BumpStatus::Anchor { outpoint, value_sat: 240, fee_sat: None } if outpoint.vout == 1
        ));
    }

    /// A zero-fee version 3 parent with a zero-value anchor, as Arkade's virtual transactions
    /// are, gets a version 3 child from a P2WPKH coin, with change back to the coin's address.
    #[test]
    fn a_truc_parent_gets_a_truc_child() {
        let secp = Secp256k1::new();
        let key = PrivateKey::new(
            bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
            Network::Signet,
        );
        let script = ScriptBuf::new_p2wpkh(
            &CompressedPublicKey::from_private_key(&secp, &key)
                .unwrap()
                .wpubkey_hash(),
        );
        let prevout = TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: script.clone(),
        };
        let outpoint = OutPoint::new(Txid::from_byte_array([3; 32]), 0);
        let coin = FeeCoin::new(outpoint, prevout.clone(), key, None).unwrap();
        let parent = Transaction {
            version: Version(3),
            lock_time: LockTime::ZERO,
            input: vec![bitcoin::TxIn::default()],
            output: vec![
                TxOut {
                    value: Amount::from_sat(10_000),
                    script_pubkey: ScriptBuf::from_bytes(vec![0x51]),
                },
                TxOut {
                    value: Amount::ZERO,
                    script_pubkey: p2a_script(),
                },
            ],
        };
        let rate = FeeRate::from_sat_per_vb(5).unwrap();
        let child = coin.bump(&parent, Amount::ZERO, rate).unwrap();
        assert_eq!(child.version, Version(3));
        assert_eq!(
            child.input[0].previous_output,
            OutPoint::new(parent.compute_txid(), 1)
        );
        assert!(child.input[0].witness.is_empty());
        assert_eq!(child.input[1].previous_output, outpoint);
        assert_eq!(child.input[1].witness.len(), 2);
        assert_eq!(child.output.len(), 1);
        assert_eq!(child.output[0].script_pubkey, script);
        // The pair pays the rate on its own weights, the parent paying nothing.
        let fee = coin.value() - child.output[0].value;
        let package = parent.weight().to_vbytes_ceil() + child.weight().to_vbytes_ceil();
        assert!(fee >= rate.fee_vb(package).unwrap());
        assert!(fee <= rate.fee_vb(package + 10).unwrap());
        // A key that does not pay the coin is refused before anything is signed.
        let other = PrivateKey::new(
            bitcoin::secp256k1::SecretKey::from_slice(&[8; 32]).unwrap(),
            Network::Signet,
        );
        assert!(FeeCoin::new(outpoint, prevout, other, None).is_err());
    }

    #[test]
    fn rates_round_up() {
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![],
        };
        let vsize = tx.weight().to_vbytes_ceil();
        assert_eq!(sat_per_vb(&tx, Amount::from_sat(vsize * 3)), 3);
        assert_eq!(sat_per_vb(&tx, Amount::from_sat(vsize * 3 + 1)), 4);
    }
}
