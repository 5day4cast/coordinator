//! Explicit Signet recovery of previously submitted single-input BTC payments.
//! Finalization pays even a cancelled escrow. Require a commitment to every
//! transaction and failed swap, and verify the entire plan before signing.
use super::*;
use crate::lnd::InvoiceState;
use crate::swap::Swapper;
use anyhow::ensure;
use ark_core::server::{Info, PendingTx};
use coordinator_ark::OffchainSubmission;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering;
use tokio::sync::watch;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    expires_at: i64,
    escrow_sat: u64,
    expected_change_sat: u64,
    payments: Vec<Entry>,
    #[serde(default)]
    execute: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    txid_sha256: String,
    swap_sha256: String,
    input_sat: u64,
}

pub(super) fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

struct Verified {
    txid: Txid,
    checkpoints: Vec<bitcoin::Psbt>,
    expires_at: i64,
}

fn exactly_one<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

impl Plan {
    fn validate(&self, network: bitcoin::Network, now: i64) -> anyhow::Result<()> {
        ensure!(
            network == bitcoin::Network::Signet,
            "only available on Signet"
        );
        ensure!(
            self.expires_at > now && self.expires_at <= now.saturating_add(86400),
            "invalid recovery deadline"
        );
        ensure!(
            (1..=10).contains(&self.payments.len()) && self.escrow_sat > 0,
            "invalid payment count or amount"
        );
        let mut seen = HashSet::new();
        let mut total = 0_u64;
        for entry in &self.payments {
            for id in [&entry.txid_sha256, &entry.swap_sha256] {
                ensure!(
                    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                    "expected full lowercase SHA256"
                );
            }
            ensure!(seen.insert(&entry.txid_sha256), "duplicate transaction");
            ensure!(entry.input_sat > self.escrow_sat, "payment has no change");
            total = total
                .checked_add(entry.input_sat - self.escrow_sat)
                .context("change overflow")?;
        }
        ensure!(total == self.expected_change_sat, "unexpected total change");
        Ok(())
    }

    async fn preflight(&self, swapper: &Swapper) -> anyhow::Result<Vec<Verified>> {
        let wallet = &swapper.wallet;
        let info = wallet.server.info();
        self.validate(info.network, unix_now())?;
        let candidates = swapper
            .store
            .recovery_candidates(self.escrow_sat)
            .await
            .context("recovery swap lookup")?;
        let (change, vtxo) = wallet
            .client
            .get_offchain_address()
            .await
            .context("wallet address lookup")?;
        ensure!(
            vtxo.owner_pk() == wallet.swapper_key()
                && vtxo.server_pk() == wallet.server_key()
                && change == vtxo.to_ark_address(),
            "wrong wallet"
        );
        let coins = wallet
            .pending_coins()
            .await
            .context("pending inventory unavailable")?;
        let mut pending = wallet
            .client
            .list_pending_offchain_txs()
            .await
            .context("pending PSBTs unavailable")?;
        let mut inputs = HashSet::new();
        let mut verified = Vec::new();
        for entry in &self.payments {
            let candidate = exactly_one(
                candidates
                    .iter()
                    .filter(|row| digest(&row.id) == entry.swap_sha256),
            )
            .context("missing or ambiguous recovery swap")?;
            ensure!(
                candidate
                    .ark_txid
                    .as_deref()
                    .is_none_or(|txid| digest(txid) == entry.txid_sha256),
                "payment differs from the reserved transaction"
            );
            let mut payment_hash = [0; 32];
            hex::decode_to_slice(&candidate.payment_hash, &mut payment_hash)
                .context("invalid payment hash")?;
            ensure!(
                swapper
                    .lnd
                    .invoice_state(&payment_hash)
                    .await
                    .context("invoice lookup")?
                    == InvoiceState::Canceled,
                "invoice is not cancelled"
            );
            let escrow = wallet
                .escrow_address(&candidate.escrow_address)
                .context("invalid escrow address")?;
            let index = exactly_one(pending.iter().enumerate().filter_map(|(i, tx)| {
                (digest(&tx.ark_txid.to_string()) == entry.txid_sha256).then_some(i)
            }))
            .context("missing or ambiguous pending transaction")?;
            let tx = pending.swap_remove(index);
            let coin = exactly_one(
                coins
                    .iter()
                    .filter(|coin| coin.ark_txid == Some(tx.ark_txid)),
            )
            .context("expected one pending input")?;
            ensure!(
                inputs.insert(coin.outpoint) && coin.amount.to_sat() == entry.input_sat,
                "unexpected input or amount"
            );
            verified.push(rebuild(
                info,
                &vtxo,
                coin,
                tx,
                escrow,
                Amount::from_sat(self.escrow_sat),
            )?);
        }
        Ok(verified)
    }

    /// Run once on the lease holder. Only read-only discovery can be retried.
    pub async fn run(&self, swapper: &Swapper, dir: &Path, mut stopped: watch::Receiver<bool>) {
        if let Err(error) = self.validate(swapper.wallet.server.info().network, unix_now()) {
            log::warn!("Ark recovery disabled: {error}");
            return;
        }
        let mut attempts = 0;
        while unix_now() < self.expires_at {
            if *stopped.borrow() {
                return;
            }
            if swapper.holding.load(Ordering::SeqCst) {
                attempts += 1;
                let result = tokio::select! {
                    _ = stopped.changed() => return,
                    result = tokio::time::timeout(Duration::from_secs(60), self.preflight(swapper)) => result,
                };
                match result {
                    Ok(Ok(batch)) => {
                        log::info!("Ark recovery verified count={} escrow_each_sat={} change_sat={} execute={}", batch.len(), self.escrow_sat, self.expected_change_sat, self.execute);
                        if self.execute {
                            if let Err(error) = self.finalize(swapper, dir, batch, &stopped).await {
                                log::error!("Ark recovery stopped, reconcile before further action: {error}");
                            }
                        }
                        return;
                    }
                    Ok(Err(error)) => log::warn!("Ark recovery preflight failed: {error}"),
                    Err(_) => log::warn!("Ark recovery preflight timed out"),
                }
                if attempts >= 3 {
                    return;
                }
            }
            let delay = if attempts == 0 { 1 } else { 240 };
            tokio::select! {
                _ = stopped.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
            }
        }
    }

    async fn finalize(
        &self,
        swapper: &Swapper,
        dir: &Path,
        batch: Vec<Verified>,
        stopped: &watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let wallet = &swapper.wallet;
        let secp = Secp256k1::new();
        for mut payment in batch {
            let _turn = wallet.locks.payment().await;
            ensure!(
                swapper
                    .store
                    .holds_lease(&swapper.holder)
                    .await
                    .context("lease lookup")?
                    && swapper.holding.load(Ordering::SeqCst)
                    && !*stopped.borrow(),
                "lease lost or stopping"
            );
            let now = unix_now();
            ensure!(
                now < self.expires_at && payment.expires_at > now.saturating_add(3600),
                "deadline or input expiry"
            );
            reserve(dir, payment.txid)
                .context("already attempted or could not reserve transaction")?;
            for checkpoint in &mut payment.checkpoints {
                sign_checkpoint_transaction(
                    |_, msg| {
                        Ok(vec![(
                            secp.sign_schnorr_no_aux_rand(&msg, &wallet.keypair),
                            wallet.swapper_key(),
                        )])
                    },
                    checkpoint,
                )
                .context("checkpoint signing failed")?;
            }
            let _forget = ForgetReadingOnDrop::new(&wallet.reading);
            let fingerprint = digest(&payment.txid.to_string());
            log::info!("Ark recovery finalizing fingerprint={}", &fingerprint[..24]);
            wallet
                .server
                .client()
                .finalize_offchain(payment.txid, payment.checkpoints)
                .await
                .context("unconfirmed finalization")?;
            log::info!("Ark recovery finalized fingerprint={}", &fingerprint[..24]);
        }
        Ok(())
    }
}

// The two rollout slots share the wallet directory. Retain the marker even on
// timeout or crash: a lost reply does not mean the server rejected a signature.
fn reserve(dir: &Path, txid: Txid) -> std::io::Result<()> {
    let marker = dir.join(format!("recovery-{}", digest(&txid.to_string())));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(marker)?
        .sync_all()?;
    std::fs::File::open(dir)?.sync_all()
}

fn rebuild(
    info: &Info,
    vtxo: &ark_core::Vtxo,
    coin: &VirtualTxOutPoint,
    tx: PendingTx,
    escrow: ArkAddress,
    amount: Amount,
) -> anyhow::Result<Verified> {
    ensure!(
        coin.script == vtxo.script_pubkey()
            && coin.is_spent
            && coin.ark_txid == Some(tx.ark_txid)
            && coin.settled_by.is_none()
            && !coin.is_swept
            && !coin.is_unrolled
            && coin.assets.is_empty()
            && coin.expires_at > unix_now().saturating_add(3600),
        "ineligible pending input"
    );
    let change = coin
        .amount
        .checked_sub(amount)
        .context("insufficient input")?;
    ensure!(
        change >= info.dust && amount >= info.dust,
        "sub-dust payment or change"
    );
    let (script, control) = vtxo
        .forfeit_spend_info()
        .context("missing wallet spend path")?;
    let input = VtxoInput::new(
        script,
        None,
        control,
        vtxo.tapscripts(),
        coin.script.clone(),
        coin.amount,
        coin.outpoint,
        vec![],
    );
    let built = build_offchain_transactions(
        &[SendReceiver::bitcoin(escrow, amount)],
        &vtxo.to_ark_address(),
        &[input],
        info,
    )
    .context("cannot reconstruct payment")?;
    ensure!(
        built.ark_tx.unsigned_tx.compute_txid() == tx.ark_txid
            && built
                .ark_tx
                .unsigned_tx
                .output
                .get(1)
                .is_some_and(|out| out.value == change && out.script_pubkey == coin.script),
        "payment or change does not match"
    );
    ensure!(
        coin.spent_by.is_none_or(|id| built
            .checkpoint_txs
            .first()
            .is_some_and(|cp| cp.unsigned_tx.compute_txid() == id)),
        "wrong checkpoint"
    );
    verify_server_signatures(
        &[vtxo.owner_pk()],
        &built.ark_tx,
        &tx.signed_ark_tx,
        "original wallet",
    )
    .context("missing or invalid original wallet signature")?;
    let payment = payment::Payment {
        built,
        signers: vec![vtxo.server_pk()],
    };
    let checkpoints = payment
        .verified_checkpoints(OffchainSubmission {
            ark_tx: tx.signed_ark_tx,
            checkpoints: tx.signed_checkpoint_txs,
        })
        .context("unverified server signatures or changed PSBT")?;
    Ok(Verified {
        txid: tx.ark_txid,
        checkpoints,
        expires_at: coin.expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Network;
    use coordinator_ark::testing::{keypair, mock_info, xonly};

    #[test]
    fn authorization_is_exact_short_lived_and_read_only_by_default() {
        let mut plan: Plan = toml::from_str(&format!(
            r#"
            escrow_sat = 5000
            expected_change_sat = 30000
            expires_at = 3600
            [[payments]]
            txid_sha256 = "{}"
            swap_sha256 = "{}"
            input_sat = 35000
        "#,
            digest("a"),
            digest("swap")
        ))
        .unwrap();
        assert!(!plan.execute);
        assert!(plan.validate(Network::Signet, 1).is_ok());
        assert!(plan.validate(Network::Bitcoin, 1).is_err());
        assert!(plan.validate(Network::Signet, 3600).is_err());
        assert!(plan.validate(Network::Signet, -86400).is_err());
        plan.expected_change_sat *= 2;
        assert!(plan.validate(Network::Signet, 1).is_err());
        plan.payments.push(plan.payments[0].clone());
        assert!(plan.validate(Network::Signet, 1).is_err());
        plan.payments[1].txid_sha256 = digest("b");
        assert!(plan.validate(Network::Signet, 1).is_ok());
        plan.payments[1].txid_sha256.truncate(24);
        assert!(plan.validate(Network::Signet, 1).is_err());
    }

    fn submitted() -> (Info, ark_core::Vtxo, VirtualTxOutPoint, PendingTx) {
        let server = keypair(2);
        let info = mock_info(&server);
        let wallet = ark_core::Vtxo::new_default(
            &Secp256k1::new(),
            xonly(&server),
            xonly(&keypair(1)),
            info.unilateral_exit_delay,
            info.network,
        )
        .unwrap();
        let (_, response) = payment::tests::submitted(1);
        let tx = PendingTx {
            ark_txid: response.ark_tx.unsigned_tx.compute_txid(),
            signed_ark_tx: response.ark_tx,
            signed_checkpoint_txs: response.checkpoints,
        };
        let mut coin = super::super::tests::vtxo(0, 200_000, unix_now(), true);
        coin.ark_txid = Some(tx.ark_txid);
        coin.spent_by = Some(tx.signed_checkpoint_txs[0].unsigned_tx.compute_txid());
        coin.script = wallet.script_pubkey();
        (info, wallet, coin, tx)
    }

    #[test]
    fn recovers_only_the_original_signed_payment_and_reserves_once() {
        let (info, wallet, coin, tx) = submitted();
        let amount = Amount::from_sat(5382);
        let check = |tx, coin: &VirtualTxOutPoint, amount| {
            rebuild(&info, &wallet, coin, tx, payment::tests::receiver(), amount)
        };
        let verified = check(tx.clone(), &coin, amount).unwrap();
        assert_eq!(verified.txid, tx.ark_txid);
        assert!(verified.checkpoints[0].inputs[0].witness_script.is_some());
        let dir = tempfile::tempdir().unwrap();
        reserve(dir.path(), verified.txid).unwrap();
        assert_eq!(
            reserve(dir.path(), verified.txid).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(check(tx.clone(), &coin, Amount::from_sat(5383)).is_err());
        assert!(rebuild(
            &info,
            &wallet,
            &coin,
            tx.clone(),
            wallet.to_ark_address(),
            amount
        )
        .is_err());
        let mut wrong_checkpoint = coin.clone();
        wrong_checkpoint.spent_by = Some(tx.ark_txid);
        assert!(check(tx.clone(), &wrong_checkpoint, amount).is_err());
        let mut unsigned = tx.clone();
        unsigned.signed_ark_tx.inputs[0]
            .tap_script_sigs
            .retain(|(key, _), _| *key != wallet.owner_pk());
        assert!(check(unsigned, &coin, amount).is_err());
        let mut tampered = tx.clone();
        tampered.signed_ark_tx.unsigned_tx.output[1].script_pubkey = bitcoin::ScriptBuf::new();
        assert!(check(tampered, &coin, amount).is_err());
        let mut expired = coin;
        expired.expires_at = unix_now();
        assert!(check(tx, &expired, amount).is_err());
    }
}
