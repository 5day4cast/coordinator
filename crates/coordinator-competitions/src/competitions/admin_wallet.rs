//! Bounded, read-only wallet observations. Missing observations never become zero balances.

pub use coordinator_core::admin_reports::wallet::{
    ChannelBalances, OnchainBalance, WalletOverview,
};

/// How long the wallet page waits for a first read of the settled contracts' outputs.
const SETTLED_OUTPUTS_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

async fn observe<T>(future: impl std::future::Future<Output = anyhow::Result<T>>) -> Option<T> {
    tokio::time::timeout(std::time::Duration::from_secs(4), future)
        .await
        .ok()?
        .ok()
}

impl super::Coordinator {
    pub async fn admin_wallet_overview(&self) -> WalletOverview {
        let ark = self.ark();
        let (node, channels, onchain, wallet, settled) = tokio::join!(
            observe(self.ln.node_info()),
            observe(self.ln.channel_balance()),
            observe(self.bitcoin.get_balance()),
            async {
                match ark {
                    Some(ark) => observe(ark.swaps.wallet()).await,
                    None => None,
                }
            },
            self.settled_outputs(SETTLED_OUTPUTS_WAIT)
        );
        WalletOverview {
            node,
            channels: channels.map(|c| c.to_balances()),
            onchain: onchain.map(|b| OnchainBalance {
                confirmed_sat: b.confirmed.to_sat(),
                unconfirmed_sat: b.unconfirmed.to_sat(),
                locked_sat: b.locked.to_sat(),
            }),
            ark_configured: ark.is_some(),
            ark: wallet,
            settled_address: self
                .settled_outputs_address()
                .map(|address| address.to_string()),
            settled: settled
                .latest
                .as_ref()
                .and_then(|read| read.value.map(|funds| (funds, read.fetched_at))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coordinator_infra::{ark_swap::SwapWallet, lightning::ChannelBalance};

    #[tokio::test(start_paused = true)]
    async fn admin_wallet_reads_end_on_timeout_and_preserve_failures() {
        let never = std::future::pending::<anyhow::Result<u64>>();
        assert_eq!(observe(never).await, None);
        assert_eq!(
            observe(async { anyhow::bail!("offline") }).await,
            None::<u64>
        );
        assert_eq!(observe(async { Ok(0_u64) }).await, Some(0));
    }

    #[test]
    fn admin_wallet_old_ark_responses_do_not_invent_zero_balances() {
        let wallet: SwapWallet = serde_json::from_str("{}").unwrap();
        assert_eq!(wallet.payable_sat, None);
        let wallet: SwapWallet = serde_json::from_str(
            r#"{"payable_sat":0,"boarding_sat":12000,"last_board_success_at":123}"#,
        )
        .unwrap();
        assert_eq!(wallet.payable_sat, Some(0));
        assert_eq!(wallet.boarding_sat, Some(12000));
        assert_eq!(wallet.confirmed_sat, None);
    }

    #[test]
    fn admin_wallet_channel_amounts_reject_invalid_or_missing_values() {
        let amounts: ChannelBalance = serde_json::from_str(
            r#"{"local_balance":{"sat":"42000"},"remote_balance":{"sat":"-1"}}"#,
        )
        .unwrap();
        let parsed = amounts.to_balances();
        assert_eq!(parsed.local_sat, Some(42_000));
        assert_eq!(parsed.remote_sat, None);
        assert_eq!(parsed.unsettled_local_sat, None);
    }
}
