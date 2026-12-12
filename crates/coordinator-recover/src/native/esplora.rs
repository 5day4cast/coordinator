//! Chain state and broadcasting through any Esplora API.

use std::str::FromStr;
use std::time::Duration;

use bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use bitcoin::{FeeRate, Network, Transaction, Txid};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::chain::{ChainView, Outspend, Query, TxStatus};
use crate::fees::MAX_FEE_RATE_SAT_VB;

const ESPLORA_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const ESPLORA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The public Esplora for `network`, if there is one: mempool.space on mainnet, Mutinynet's on
/// signet.
pub fn default_url(network: Network) -> Option<&'static str> {
    match network {
        Network::Bitcoin => Some("https://mempool.space/api"),
        Network::Signet => Some("https://mutinynet.com/api"),
        Network::Testnet => Some("https://mempool.space/testnet/api"),
        Network::Testnet4 => Some("https://mempool.space/testnet4/api"),
        _ => None,
    }
}

pub struct Esplora {
    client: Client,
    base: String,
}

/// Fee estimates in sat/vB by confirmation target, as Esplora's `/fee-estimates` gives them.
#[derive(Debug, Clone, Default)]
pub struct FeeEstimates(std::collections::BTreeMap<u16, f64>);

impl FeeEstimates {
    /// The estimate for the longest target within `blocks`, clamped to `[1, MAX_FEE_RATE_SAT_VB]`.
    pub fn within(&self, blocks: u16) -> FeeRate {
        let rate = self
            .0
            .range(..=blocks)
            .rev()
            .find_map(|(_, rate)| (rate.is_finite() && *rate > 0.0).then_some(*rate))
            .map_or(1.0, |rate| rate.clamp(1.0, MAX_FEE_RATE_SAT_VB));
        FeeRate::from_sat_per_kwu((rate * 250.0).ceil() as u64)
    }

    /// Checked variant that refuses implausible API estimates above `MAX_FEE_RATE_SAT_VB`
    /// instead of silently clamping them.
    pub fn within_checked(&self, blocks: u16) -> Result<FeeRate, String> {
        if let Some((_, rate)) = self.0.range(..=blocks).next_back() {
            if !rate.is_finite() || *rate <= 0.0 {
                return Err(format!("Esplora returned an invalid fee estimate: {rate}"));
            }
            if *rate > MAX_FEE_RATE_SAT_VB {
                return Err(format!(
                    "Esplora returned an implausible fee estimate of {rate} sat/vB \
                     (above safety cap of {} sat/vB); pass --fee-rate explicitly",
                    MAX_FEE_RATE_SAT_VB as u64
                ));
            }
        }
        Ok(self.within(blocks))
    }
}

#[derive(Deserialize)]
struct StatusJson {
    confirmed: bool,
    block_height: Option<u32>,
}

#[derive(Deserialize)]
struct OutspendJson {
    spent: bool,
    txid: Option<String>,
    status: Option<StatusJson>,
}

#[derive(Deserialize)]
struct BlockJson {
    mediantime: u64,
}

fn is_allowed_esplora_url(base: &str) -> Result<String, String> {
    let trimmed = base.trim().trim_end_matches('/');
    let url =
        reqwest::Url::parse(trimmed).map_err(|e| format!("invalid Esplora URL {base}: {e}"))?;
    match url.scheme() {
        "https" => Ok(trimmed.to_owned()),
        "http" => {
            let is_loopback = url.host_str().is_some_and(|host| {
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            });
            if is_loopback {
                Ok(trimmed.to_owned())
            } else {
                Err(format!(
                    "refusing non-HTTPS Esplora URL {base} (plain HTTP is only allowed for loopback hosts)"
                ))
            }
        }
        scheme => Err(format!(
            "unsupported Esplora URL scheme {scheme:?} in {base}"
        )),
    }
}

fn build_esplora_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(ESPLORA_CONNECT_TIMEOUT)
        .timeout(ESPLORA_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("failed to build Esplora HTTP client: {e}"))
}

impl Esplora {
    pub fn try_new(base: &str) -> Result<Self, String> {
        let base = is_allowed_esplora_url(base)?;
        let client = build_esplora_client()?;
        Ok(Self { client, base })
    }

    pub fn new(base: &str) -> Self {
        Self {
            client: build_esplora_client().unwrap_or_else(|_| Client::new()),
            base: base.trim_end_matches('/').to_owned(),
        }
    }

    async fn get(&self, path: &str) -> Result<Option<reqwest::Response>, String> {
        let url = format!("{}{path}", self.base);
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        match response.status() {
            StatusCode::NOT_FOUND => Ok(None),
            status if status.is_success() => Ok(Some(response)),
            status => Err(format!("{url}: {status}")),
        }
    }

    async fn get_text(&self, path: &str) -> Result<String, String> {
        self.get(path)
            .await?
            .ok_or_else(|| format!("{path}: not found"))?
            .text()
            .await
            .map_err(|e| e.to_string())
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Option<T>, String> {
        match self.get(path).await? {
            Some(response) => response.json().await.map(Some).map_err(|e| e.to_string()),
            None => Ok(None),
        }
    }

    /// The tip's height and median time past.
    pub async fn tip(&self) -> Result<(u32, u64), String> {
        let hash = self.get_text("/blocks/tip/hash").await?;
        let block: BlockJson = self
            .get_json(&format!("/block/{}", hash.trim()))
            .await?
            .ok_or("the tip block is not found")?;
        let height = self
            .get_text("/blocks/tip/height")
            .await?
            .trim()
            .parse()
            .map_err(|e| format!("tip height: {e}"))?;
        Ok((height, block.mediantime))
    }

    pub async fn tx_status(&self, txid: Txid) -> Result<Option<TxStatus>, String> {
        let status: Option<StatusJson> = self.get_json(&format!("/tx/{txid}/status")).await?;
        Ok(status.map(|status| TxStatus {
            confirmed_height: status.block_height.filter(|_| status.confirmed),
        }))
    }

    pub async fn outspend(&self, txid: Txid, vout: u32) -> Result<Outspend, String> {
        let outspend: Option<OutspendJson> = self
            .get_json(&format!("/tx/{txid}/outspend/{vout}"))
            .await?;
        let Some(outspend) = outspend.filter(|outspend| outspend.spent) else {
            return Ok(Outspend {
                spent_by: None,
                confirmed_height: None,
            });
        };
        Ok(Outspend {
            spent_by: outspend
                .txid
                .as_deref()
                .map(Txid::from_str)
                .transpose()
                .map_err(|e| e.to_string())?,
            confirmed_height: outspend
                .status
                .filter(|status| status.confirmed)
                .and_then(|status| status.block_height),
        })
    }

    pub async fn transaction(&self, txid: Txid) -> Result<Option<Transaction>, String> {
        match self.get(&format!("/tx/{txid}/hex")).await? {
            Some(response) => {
                let hex = response.text().await.map_err(|e| e.to_string())?;
                deserialize_hex(hex.trim())
                    .map(Some)
                    .map_err(|e| format!("transaction {txid}: {e}"))
            }
            None => Ok(None),
        }
    }

    /// The median time past of the block at `height`.
    pub async fn median_time_at(&self, height: u32) -> Result<u64, String> {
        let hash = self.get_text(&format!("/block-height/{height}")).await?;
        let block: BlockJson = self
            .get_json(&format!("/block/{}", hash.trim()))
            .await?
            .ok_or_else(|| format!("block {height} is not found"))?;
        Ok(block.mediantime)
    }

    pub async fn broadcast(&self, tx: &Transaction) -> Result<Txid, String> {
        let url = format!("{}/tx", self.base);
        let response = self
            .client
            .post(&url)
            .body(serialize_hex(tx))
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "broadcast of {} refused: {body}",
                tx.compute_txid()
            ));
        }
        Txid::from_str(body.trim()).map_err(|e| format!("broadcast answer {body}: {e}"))
    }

    /// Broadcast `parent` with its CPFP `child` as a package (`POST /txs/package`), so a parent
    /// below the mempool minimum still relays. On an Esplora without the package endpoint they go
    /// one after the other, which works when the parent pays the relay minimum on its own, as
    /// anchored contract transactions do. A parent the chain already has is not sent again.
    pub async fn broadcast_package(
        &self,
        parent: &Transaction,
        child: &Transaction,
    ) -> Result<(), String> {
        let url = format!("{}/txs/package", self.base);
        let response = self
            .client
            .post(&url)
            .json(&[serialize_hex(parent), serialize_hex(child)])
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if status.is_success() {
            // Bitcoin Core's submitpackage answer: "success", or why the package was refused.
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|answer| answer["package_msg"].as_str().map(str::to_owned));
            return match message.as_deref() {
                None | Some("success") => Ok(()),
                Some(message) => Err(format!(
                    "package of {} and {} refused: {message}",
                    parent.compute_txid(),
                    child.compute_txid()
                )),
            };
        }
        if !matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Err(format!(
                "package of {} and {} refused: {body}",
                parent.compute_txid(),
                child.compute_txid()
            ));
        }
        if self.tx_status(parent.compute_txid()).await?.is_none() {
            self.broadcast(parent).await?;
        }
        self.broadcast(child).await.map(|_| ())
    }

    /// Esplora's fee estimates, sat/vB by confirmation target in blocks.
    pub async fn fee_estimates(&self) -> Result<FeeEstimates, String> {
        let estimates: std::collections::HashMap<String, f64> =
            self.get_json("/fee-estimates").await?.unwrap_or_default();
        Ok(FeeEstimates(
            estimates
                .into_iter()
                .filter_map(|(target, rate)| {
                    (rate.is_finite() && rate > 0.0).then_some((target.parse::<u16>().ok()?, rate))
                })
                .collect(),
        ))
    }

    /// The fee rate Esplora estimates for confirmation within `blocks`, bounded by
    /// `[1, MAX_FEE_RATE_SAT_VB]`.
    pub async fn fee_rate(&self, blocks: u16) -> Result<FeeRate, String> {
        self.fee_estimates().await?.within_checked(blocks)
    }

    /// The average seconds between the last `blocks` blocks, by their median times past: about
    /// 600 on mainnet, 30 on Mutinynet.
    pub async fn block_interval(&self, tip: u32, tip_mtp: u64, blocks: u32) -> Result<u32, String> {
        let start = tip.saturating_sub(blocks);
        let count = tip - start;
        if count == 0 {
            return Ok(0);
        }
        let earlier = self.median_time_at(start).await?;
        let seconds = tip_mtp.saturating_sub(earlier) / u64::from(count);
        u32::try_from(seconds).map_err(|e| format!("block interval: {e}"))
    }

    /// Answer every lookup `chain` is missing, until a round asks for nothing new.
    pub async fn fill(&self, chain: &mut ChainView, queries: Vec<Query>) -> Result<(), String> {
        for query in queries {
            match query {
                Query::Tx(txid) => {
                    let status = self.tx_status(txid).await?;
                    chain.insert_tx(txid, status);
                }
                Query::Outspend(outpoint) => {
                    let outspend = self.outspend(outpoint.txid, outpoint.vout).await?;
                    chain.insert_outspend(outpoint, outspend);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_estimate_for_the_longest_target_within() {
        let estimates = FeeEstimates([(1, 20.0), (6, 5.5), (144, 0.5)].into_iter().collect());
        assert_eq!(estimates.within(1), FeeRate::from_sat_per_kwu(5_000));
        assert_eq!(estimates.within(6), FeeRate::from_sat_per_kwu(1_375));
        assert_eq!(estimates.within(100), FeeRate::from_sat_per_kwu(1_375));
        // Never below 1 sat/vB, and 1 sat/vB with no estimates at all.
        assert_eq!(estimates.within(1_000), FeeRate::from_sat_per_kwu(250));
        assert_eq!(
            FeeEstimates::default().within(6),
            FeeRate::from_sat_per_kwu(250)
        );
    }

    #[test]
    fn rejects_implausible_fee_estimates_and_non_https_remote_urls() {
        let hostile = FeeEstimates([(6, 50_000.0)].into_iter().collect());
        assert!(hostile.within_checked(6).is_err());
        assert_eq!(hostile.within(6), crate::fees::MAX_FEE_RATE);

        let nan_est = FeeEstimates([(6, f64::NAN)].into_iter().collect());
        assert!(nan_est.within_checked(6).is_err());
        assert_eq!(nan_est.within(6), FeeRate::from_sat_per_kwu(250));

        assert!(Esplora::try_new("https://mempool.space/api").is_ok());
        assert!(Esplora::try_new("http://127.0.0.1:3000").is_ok());
        assert!(Esplora::try_new("http://localhost:3000").is_ok());
        assert!(Esplora::try_new("http://[::1]:3000").is_ok());
        assert!(Esplora::try_new("http://mempool.space/api").is_err());
    }
}
