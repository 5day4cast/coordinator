//! Preserve the original spend scripts across SubmitTx. Arkade can omit witness_script
//! from both returned PSBTs. Only signatures verified against local data may cross back.
use super::*;
use ark_core::contract::SpendPathKind;
use ark_core::send::build_asset_send_transactions;
use bitcoin::XOnlyPublicKey;
use coordinator_ark::OffchainSubmission;
use std::collections::HashMap;

pub(super) struct Payment {
    pub(super) built: OffchainTransactions,
    pub(super) signers: Vec<XOnlyPublicKey>,
}

impl ArkWallet {
    pub(super) async fn prepare_payment(
        &self,
        selected: Vec<OutPoint>,
        address: ArkAddress,
        amount: Amount,
    ) -> anyhow::Result<Payment> {
        let mut remaining: HashSet<_> = selected.iter().copied().collect();
        anyhow::ensure!(
            !remaining.is_empty() && remaining.len() == selected.len(),
            "invalid escrow input selection"
        );
        let listed = self
            .client
            .list_vtxos_for_outpoints(selected)
            .await
            .map_err(|e| anyhow::anyhow!("resolve escrow payment inputs: {e}"))?;
        let info = self
            .client
            .server_info()
            .await
            .map_err(|e| anyhow::anyhow!("read payment server info: {e}"))?;
        let now = unix_now();
        let mut inputs = Vec::new();
        let mut signers = Vec::new();
        for entry in listed.spendable_offchain_at(&info, now) {
            let coin = entry.vtxo();
            anyhow::ensure!(
                remaining.remove(&coin.outpoint),
                "duplicate or unexpected escrow input"
            );
            anyhow::ensure!(
                coin.expires_at >= now.saturating_add(self.margins.pay_secs),
                "escrow input too close to expiry"
            );
            anyhow::ensure!(
                entry.owner_pk()? == self.swapper_key() && entry.script_pubkey() == coin.script,
                "escrow input is not this wallet's"
            );
            signers.push(entry.server_pk()?);
            inputs.push(VtxoInput::new_with_spend_selection(
                entry.spend_selection(SpendPathKind::Forfeit)?,
                entry.tapscripts(),
                entry.script_pubkey(),
                coin.amount,
                coin.outpoint,
                coin.assets.clone(),
            ));
        }
        anyhow::ensure!(
            remaining.is_empty(),
            "selected escrow inputs are no longer spendable"
        );
        let (change, _) = self
            .client
            .get_offchain_address()
            .await
            .map_err(|e| anyhow::anyhow!("get escrow change address: {e}"))?;
        let total = inputs
            .iter()
            .try_fold(Amount::ZERO, |total, input| {
                total.checked_add(input.amount())
            })
            .context("escrow input amount overflow")?;
        if inputs.iter().any(|input| !input.assets().is_empty()) {
            anyhow::ensure!(
                total
                    .checked_sub(amount)
                    .is_some_and(|change| change >= info.dust),
                "escrow payment needs a spendable asset change output"
            );
        }
        let built = build_asset_send_transactions(
            &[SendReceiver::bitcoin(address, amount)],
            &change,
            &inputs,
            &info,
        )?;
        Ok(Payment { built, signers })
    }

    pub(super) async fn submit_payment<F, Fut>(
        &self,
        mut payment: Payment,
        before_send: F,
    ) -> anyhow::Result<Txid>
    where
        F: FnOnce(Txid) -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        let secp = Secp256k1::new();
        let sign = |_: &mut psbt::Input, msg: secp256k1::Message| {
            Ok(vec![(
                secp.sign_schnorr_no_aux_rand(&msg, &self.keypair),
                self.swapper_key(),
            )])
        };
        let built = &mut payment.built;
        for index in 0..built.ark_tx.inputs.len() {
            sign_ark_transaction(sign, &mut built.ark_tx, index)?;
        }
        let txid = built.ark_tx.unsigned_tx.compute_txid();
        // From here even a transport error can mean arkd reserved the inputs.
        before_send(txid).await?;
        let response = self
            .server
            .client()
            .submit_offchain(built.ark_tx.clone(), built.checkpoint_txs.clone())
            .await?;
        let mut checkpoints = payment.verified_checkpoints(response)?;
        for checkpoint in &mut checkpoints {
            sign_checkpoint_transaction(sign, checkpoint)?;
        }
        // Keep the SDK's bounded retries of this exact signed transaction.
        self.client
            .finalize_offchain_tx(txid, checkpoints)
            .await
            .map_err(|e| anyhow::anyhow!("finalize escrow payment: {e}"))?;
        Ok(txid)
    }
}

impl Payment {
    pub(super) fn verified_checkpoints(
        self,
        response: OffchainSubmission,
    ) -> anyhow::Result<Vec<bitcoin::Psbt>> {
        verify_server_signatures(
            &self.signers,
            &self.built.ark_tx,
            &response.ark_tx,
            "payment ark",
        )?;
        anyhow::ensure!(
            response.checkpoints.len() == self.signers.len()
                && self.built.checkpoint_txs.len() == self.signers.len(),
            "unexpected payment checkpoint count"
        );
        // SubmitTx can reorder checkpoints. Consume each matching response exactly once.
        let mut returned: HashMap<_, _> = response
            .checkpoints
            .into_iter()
            .map(|cp| (cp.unsigned_tx.compute_txid(), cp))
            .collect();
        let mut checkpoints = self.built.checkpoint_txs;
        for (checkpoint, signer) in checkpoints.iter_mut().zip(self.signers) {
            let signed = returned
                .remove(&checkpoint.unsigned_tx.compute_txid())
                .context("missing payment checkpoint")?;
            let (leaf, signature) =
                verify_server_signatures(&[signer], checkpoint, &signed, "payment checkpoint")?[0];
            checkpoint.inputs[0]
                .tap_script_sigs
                .insert((signer, leaf), signature);
        }
        Ok(checkpoints)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use coordinator_ark::testing::{keypair, mock_info, xonly};

    pub(in crate::wallet) fn receiver() -> ArkAddress {
        let server = keypair(2);
        let info = mock_info(&server);
        ark_core::Vtxo::new_default(
            &Secp256k1::new(),
            xonly(&server),
            xonly(&keypair(3)),
            info.unilateral_exit_delay,
            info.network,
        )
        .unwrap()
        .to_ark_address()
    }

    // Reproduce SubmitTx rebuilding the PSBTs without either witness_script.
    pub(in crate::wallet) fn submitted(count: u8) -> (Payment, OffchainSubmission) {
        let owner = keypair(1);
        let server = keypair(2);
        let info = mock_info(&server);
        let vtxo = ark_core::Vtxo::new_default(
            &Secp256k1::new(),
            xonly(&server),
            xonly(&owner),
            info.unilateral_exit_delay,
            info.network,
        )
        .unwrap();
        let address = vtxo.to_ark_address();
        let inputs: Vec<_> = (0..count)
            .map(|i| {
                let (script, control) = vtxo.forfeit_spend_info().unwrap();
                VtxoInput::new(
                    script,
                    None,
                    control,
                    vtxo.tapscripts(),
                    vtxo.script_pubkey(),
                    Amount::from_sat(200_000 / u64::from(count)),
                    OutPoint::new(Txid::from_byte_array([i; 32]), 0),
                    vec![],
                )
            })
            .collect();
        let mut built = build_asset_send_transactions(
            &[SendReceiver::bitcoin(receiver(), Amount::from_sat(5_382))],
            &address,
            &inputs,
            &info,
        )
        .unwrap();
        let sign = |key: Keypair| {
            move |_: &mut psbt::Input, message: secp256k1::Message| {
                Ok(vec![(
                    Secp256k1::new().sign_schnorr_no_aux_rand(&message, &key),
                    xonly(&key),
                )])
            }
        };
        for i in 0..inputs.len() {
            sign_ark_transaction(sign(owner), &mut built.ark_tx, i).unwrap();
        }
        let mut ark_tx = built.ark_tx.clone();
        for i in 0..inputs.len() {
            sign_ark_transaction(sign(server), &mut ark_tx, i).unwrap();
            ark_tx.inputs[i].witness_script = None;
        }
        let mut checkpoints = built.checkpoint_txs.clone();
        for cp in &mut checkpoints {
            sign_checkpoint_transaction(sign(server), cp).unwrap();
            cp.inputs[0].witness_script = None;
            cp.inputs[0].unknown.clear();
        }
        checkpoints.reverse();
        (
            Payment {
                built,
                signers: vec![xonly(&server); inputs.len()],
            },
            OffchainSubmission {
                ark_tx,
                checkpoints,
            },
        )
    }

    #[test]
    fn verified_local_checkpoints_keep_the_wallet_scripts_and_change() {
        for count in [1, 2] {
            let (payment, response) = submitted(count);
            let expected = payment.built.clone();
            assert_eq!(
                expected.ark_tx.unsigned_tx.output[1].value,
                Amount::from_sat(194_618)
            );
            let mut checkpoints = payment.verified_checkpoints(response).unwrap();
            assert_eq!(checkpoints.len(), usize::from(count));
            for (cp, local) in checkpoints.iter_mut().zip(&expected.checkpoint_txs) {
                assert_eq!(cp.unsigned_tx, local.unsigned_tx);
                assert!(cp.inputs[0].witness_script.is_some());
                assert_eq!(cp.inputs[0].witness_script, local.inputs[0].witness_script);
                assert_eq!(cp.inputs[0].unknown, local.inputs[0].unknown);
                assert_eq!(cp.inputs[0].tap_script_sigs.len(), 1);
                let owner = keypair(1);
                sign_checkpoint_transaction(
                    |_, msg| {
                        Ok(vec![(
                            Secp256k1::new().sign_schnorr_no_aux_rand(&msg, &owner),
                            xonly(&owner),
                        )])
                    },
                    cp,
                )
                .unwrap();
                assert_eq!(cp.inputs[0].tap_script_sigs.len(), 2);
            }
        }
    }

    #[test]
    fn cannot_countersign_an_incomplete_or_substituted_payment() {
        let (payment, mut response) = submitted(2);
        response.ark_tx.inputs[1].tap_script_sigs.clear();
        assert!(payment.verified_checkpoints(response).is_err());
        let (payment, mut response) = submitted(2);
        response.checkpoints[0] = response.checkpoints[1].clone();
        assert!(payment.verified_checkpoints(response).is_err());
        let (payment, mut response) = submitted(2);
        response.checkpoints[0].inputs[0].tap_script_sigs =
            response.checkpoints[1].inputs[0].tap_script_sigs.clone();
        assert!(payment.verified_checkpoints(response).is_err());
        let (payment, mut response) = submitted(1);
        response.ark_tx.unsigned_tx.output[1].value = Amount::ONE_SAT;
        assert!(payment.verified_checkpoints(response).is_err());
    }
}
