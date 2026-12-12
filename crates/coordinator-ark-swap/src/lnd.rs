//! The LND REST calls for hold invoices.

use anyhow::{anyhow, Context};
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use base64::Engine;
use serde::Deserialize;
use serde_json::json;

use crate::config::LndConfig;
use crate::invoices::{InvoiceSource, SeenState};

const MACAROON_HEADER: &str = "Grpc-Metadata-macaroon";

/// How long an invoice stream may stay open. It is dropped once its swap leaves
/// `AwaitingPayment`, well within this; the other calls keep the client's 20 second timeout.
const STREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// Upper bound on a single NDJSON line from LND's invoice stream so a corrupt or hostile stream
/// without newlines cannot exhaust memory.
pub const MAX_STREAM_LINE_BYTES: usize = 1024 * 1024;

/// A hold invoice's state in LND.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum InvoiceState {
    Open,
    /// The payer's HTLC has arrived and is held until we settle or cancel.
    Accepted,
    Settled,
    Canceled,
}

/// Minimum remaining HTLC CLTV blocks required before paying an irreversible Arkade escrow.
pub const MIN_HTLC_CLTV_MARGIN_BLOCKS: u32 = 10;

/// Hold invoice state plus the earliest expiry block height among accepted HTLCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldInvoice {
    pub state: InvoiceState,
    pub min_htlc_expiry_height: Option<u32>,
}

impl HeldInvoice {
    /// Whether the invoice is still `Accepted` with at least `min_margin` blocks remaining
    /// before its earliest accepted HTLC expires at `block_height`.
    pub fn has_safe_cltv_margin(self, block_height: u32, min_margin: u32) -> bool {
        self.state == InvoiceState::Accepted
            && self
                .min_htlc_expiry_height
                .is_some_and(|expiry| expiry.saturating_sub(block_height) >= min_margin)
    }
}

#[derive(Clone)]
pub struct Lnd {
    client: reqwest::Client,
    base_url: String,
    macaroon: String,
}

impl Lnd {
    pub fn new(config: &LndConfig) -> anyhow::Result<Self> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(20));
        if let Some(path) = &config.tls_cert_file {
            let pem = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        let macaroon = std::fs::read(&config.macaroon_file)
            .with_context(|| format!("read {}", config.macaroon_file.display()))?;
        let mut base_url = config.rest_url.clone();
        if !base_url.ends_with('/') {
            base_url.push('/');
        }
        Ok(Self {
            client: builder.build()?,
            base_url,
            macaroon: hex::encode(macaroon),
        })
    }

    /// Add a hold invoice for `payment_hash`, returning the BOLT11 payment request.
    pub async fn add_hold_invoice(
        &self,
        payment_hash: &[u8; 32],
        amount_sat: u64,
        expiry_secs: u64,
        cltv_expiry: u32,
        memo: &str,
    ) -> anyhow::Result<String> {
        #[derive(Deserialize)]
        struct Added {
            payment_request: String,
        }
        let body = json!({
            "hash": STANDARD.encode(payment_hash),
            "value": amount_sat.to_string(),
            "expiry": expiry_secs.to_string(),
            "cltv_expiry": cltv_expiry.to_string(),
            "memo": memo,
        });
        let added: Added = self.post("v2/invoices/hodl", body).await?.json().await?;
        Ok(added.payment_request)
    }

    pub async fn invoice_state(&self, payment_hash: &[u8; 32]) -> anyhow::Result<InvoiceState> {
        Ok(self.invoice_status(payment_hash).await?.state)
    }

    /// Look up the invoice state and the earliest expiry height among its accepted HTLCs.
    pub async fn invoice_status(&self, payment_hash: &[u8; 32]) -> anyhow::Result<HeldInvoice> {
        #[derive(Deserialize)]
        struct Htlc {
            #[serde(default)]
            state: String,
            #[serde(default)]
            expiry_height: u32,
        }
        #[derive(Deserialize)]
        struct Lookup {
            state: InvoiceState,
            #[serde(default)]
            htlcs: Vec<Htlc>,
        }
        let response = self
            .client
            .get(format!(
                "{}v2/invoices/lookup?payment_hash={}",
                self.base_url,
                URL_SAFE.encode(payment_hash)
            ))
            .header(MACAROON_HEADER, &self.macaroon)
            .send()
            .await?;
        let response = checked(response, "look up the invoice").await?;
        let lookup: Lookup = response.json().await?;
        let min_htlc_expiry_height = lookup
            .htlcs
            .iter()
            .filter(|htlc| htlc.state == "ACCEPTED" && htlc.expiry_height > 0)
            .map(|htlc| htlc.expiry_height)
            .min();
        Ok(HeldInvoice {
            state: lookup.state,
            min_htlc_expiry_height,
        })
    }

    /// Current chain tip height as seen by LND (`GET /v1/getinfo`).
    pub async fn block_height(&self) -> anyhow::Result<u32> {
        #[derive(Deserialize)]
        struct Info {
            block_height: u32,
        }
        let response = self
            .client
            .get(format!("{}v1/getinfo", self.base_url))
            .header(MACAROON_HEADER, &self.macaroon)
            .send()
            .await?;
        let response = checked(response, "read LND node info").await?;
        Ok(response.json::<Info>().await?.block_height)
    }

    /// Follow one invoice on LND's `SubscribeSingleInvoice` stream, recording each state it
    /// shows in `seen`, until the stream ends. LND sends the invoice's current state first.
    pub async fn follow_invoice(
        &self,
        payment_hash: [u8; 32],
        seen: SeenState,
    ) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Update {
            result: Option<Invoice>,
            error: Option<serde_json::Value>,
        }
        #[derive(Deserialize)]
        struct Invoice {
            state: InvoiceState,
        }
        let response = self
            .client
            .get(format!(
                "{}v2/invoices/subscribe/{}",
                self.base_url,
                URL_SAFE.encode(payment_hash)
            ))
            .header(MACAROON_HEADER, &self.macaroon)
            .timeout(STREAM_TIMEOUT)
            .send()
            .await?;
        let mut response = checked(response, "subscribe to the invoice").await?;
        // One JSON object per line, which may arrive split across chunks.
        let mut pending = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            pending.extend_from_slice(&chunk);
            while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                if line.len() > MAX_STREAM_LINE_BYTES {
                    return Err(anyhow!(
                        "LND invoice stream line exceeded {MAX_STREAM_LINE_BYTES} bytes"
                    ));
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let update: Update =
                    serde_json::from_slice(&line).context("read an invoice stream update")?;
                if let Some(error) = update.error {
                    return Err(anyhow!("LND invoice stream error: {error}"));
                }
                if let Some(invoice) = update.result {
                    seen.record(invoice.state);
                }
            }
            if pending.len() > MAX_STREAM_LINE_BYTES {
                return Err(anyhow!(
                    "LND invoice stream line exceeded {MAX_STREAM_LINE_BYTES} bytes without newline"
                ));
            }
        }
        if !pending.iter().all(u8::is_ascii_whitespace) {
            let update: Update =
                serde_json::from_slice(&pending).context("read truncated invoice stream tail")?;
            if let Some(error) = update.error {
                return Err(anyhow!("LND invoice stream error: {error}"));
            }
            if let Some(invoice) = update.result {
                seen.record(invoice.state);
            }
        }
        Ok(())
    }

    pub async fn settle(&self, preimage: &[u8; 32]) -> anyhow::Result<()> {
        self.post(
            "v2/invoices/settle",
            json!({ "preimage": STANDARD.encode(preimage) }),
        )
        .await?;
        Ok(())
    }

    pub async fn cancel(&self, payment_hash: &[u8; 32]) -> anyhow::Result<()> {
        self.post(
            "v2/invoices/cancel",
            json!({ "payment_hash": STANDARD.encode(payment_hash) }),
        )
        .await?;
        Ok(())
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> anyhow::Result<reqwest::Response> {
        let response = self
            .client
            .post(format!("{}{path}", self.base_url))
            .header(MACAROON_HEADER, &self.macaroon)
            .json(&body)
            .send()
            .await?;
        checked(response, path).await
    }
}

impl InvoiceSource for Lnd {
    async fn invoice_state(&self, payment_hash: &[u8; 32]) -> anyhow::Result<InvoiceState> {
        Lnd::invoice_state(self, payment_hash).await
    }

    async fn follow_invoice(&self, payment_hash: [u8; 32], seen: SeenState) -> anyhow::Result<()> {
        Lnd::follow_invoice(self, payment_hash, seen).await
    }
}

async fn checked(response: reqwest::Response, what: &str) -> anyhow::Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Err(anyhow!("LND {what} failed: {status} {body}"))
}
