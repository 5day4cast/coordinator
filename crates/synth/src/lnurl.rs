//! Minimal LNURL-pay (LUD-06 / LUD-16) client for fetching BOLT11 invoices for synthetic
//! players' Lightning Addresses when claiming player-authorized expiry refunds.

use anyhow::{bail, ensure, Context, Result};
use lightning_invoice::Bolt11Invoice;
use serde::Deserialize;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
struct LnurlPayRequest {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    callback: String,
    #[serde(default, rename = "minSendable")]
    min_sendable: u64,
    #[serde(default, rename = "maxSendable")]
    max_sendable: u64,
}

#[derive(Debug, Deserialize)]
struct LnurlCallbackResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    pr: String,
}

/// Parse `user@domain` into normalized `(user, domain)`.
pub fn parse_lightning_address(address: &str) -> Result<(String, String)> {
    let trimmed = address.trim();
    let (user, domain) = trimmed
        .split_once('@')
        .context("Lightning Address must be in user@domain form")?;
    ensure!(
        !user.is_empty() && !domain.is_empty() && !domain.contains('@'),
        "invalid Lightning Address: {trimmed}"
    );
    ensure!(
        user.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+')),
        "invalid Lightning Address user: {trimmed}"
    );
    ensure!(
        domain.contains('.')
            && domain
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')),
        "invalid Lightning Address domain: {trimmed}"
    );
    Ok((user.to_ascii_lowercase(), domain.to_ascii_lowercase()))
}

/// Resolve `lightning_address` via LNURL-pay and return a verified BOLT11 invoice for exact
/// `amount_msat`.
pub async fn fetch_invoice(
    http: &reqwest::Client,
    lightning_address: &str,
    amount_msat: u64,
) -> Result<String> {
    let (user, domain) = parse_lightning_address(lightning_address)?;
    let url = format!("https://{domain}/.well-known/lnurlp/{user}");
    fetch_invoice_from_url(http, &url, amount_msat).await
}

/// Fetch an LNURL-pay invoice starting from an explicit pay-request URL (used directly in tests).
pub(crate) async fn fetch_invoice_from_url(
    http: &reqwest::Client,
    pay_request_url: &str,
    amount_msat: u64,
) -> Result<String> {
    ensure!(amount_msat > 0, "LNURL invoice amount must be positive");
    let allow_http = pay_request_url.starts_with("http://");
    let resp = http
        .get(pay_request_url)
        .send()
        .await
        .with_context(|| format!("fetch LNURL-pay metadata from {pay_request_url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("LNURL-pay metadata returned HTTP {status}");
    }
    let meta: LnurlPayRequest = resp.json().await.context("parse LNURL-pay metadata")?;
    if meta
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("ERROR"))
    {
        bail!(
            "LNURL-pay metadata error: {}",
            meta.reason.as_deref().unwrap_or("unknown error")
        );
    }
    ensure!(
        meta.tag == "payRequest",
        "unexpected LNURL tag {:?}, expected payRequest",
        meta.tag
    );
    ensure!(
        amount_msat >= meta.min_sendable && amount_msat <= meta.max_sendable,
        "requested {amount_msat} msat is outside LNURL bounds [{}..={}]",
        meta.min_sendable,
        meta.max_sendable
    );
    ensure!(
        meta.callback.starts_with("https://")
            || (allow_http && meta.callback.starts_with("http://")),
        "refusing non-HTTPS LNURL callback {}",
        meta.callback
    );

    let sep = if meta.callback.contains('?') {
        '&'
    } else {
        '?'
    };
    let callback_url = format!("{}{sep}amount={amount_msat}", meta.callback);
    let resp = http
        .get(&callback_url)
        .send()
        .await
        .with_context(|| format!("request LNURL invoice from {}", meta.callback))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("LNURL callback returned HTTP {status}");
    }
    let body: LnurlCallbackResponse = resp.json().await.context("parse LNURL callback response")?;
    if body
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("ERROR"))
    {
        bail!(
            "LNURL callback error: {}",
            body.reason.as_deref().unwrap_or("unknown error")
        );
    }
    ensure!(!body.pr.is_empty(), "LNURL callback returned empty invoice");

    let parsed = Bolt11Invoice::from_str(&body.pr).context("decode LNURL BOLT11 invoice")?;
    ensure!(
        parsed.amount_milli_satoshis() == Some(amount_msat),
        "LNURL invoice amount {:?} does not match requested {amount_msat} msat",
        parsed.amount_milli_satoshis()
    );
    ensure!(!parsed.is_expired(), "LNURL returned an expired invoice");
    Ok(body.pr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, routing::get, Json, Router};
    use dlctix::bitcoin::hashes::{sha256, Hash};
    use dlctix::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    use std::collections::HashMap;
    use std::time::Duration;

    fn test_invoice(amount_msat: u64) -> String {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[19; 32]).unwrap();
        let created = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        InvoiceBuilder::new(Currency::Signet)
            .description("expiry refund".into())
            .payment_hash(sha256::Hash::from_byte_array([5; 32]))
            .payment_secret(PaymentSecret([9; 32]))
            .duration_since_epoch(Duration::from_secs(created))
            .min_final_cltv_expiry_delta(144)
            .expiry_time(Duration::from_secs(600))
            .amount_milli_satoshis(amount_msat)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string()
    }

    #[test]
    fn lightning_address_parsing_validates_and_normalizes() {
        assert_eq!(
            parse_lightning_address("Alice+1@LNURL.Example.com").unwrap(),
            ("alice+1".to_string(), "lnurl.example.com".to_string())
        );
        for bad in [
            "alice",
            "@example.com",
            "alice@",
            "a/b@example.com",
            "a@localhost",
        ] {
            assert!(parse_lightning_address(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn fetch_invoice_succeeds_and_verifies_amount() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let callback = format!("{base}/callback");
        let app = Router::new()
            .route(
                "/.well-known/lnurlp/alice",
                get(move || {
                    let callback = callback.clone();
                    async move {
                        Json(serde_json::json!({
                            "tag": "payRequest",
                            "callback": callback,
                            "minSendable": 1_000,
                            "maxSendable": 100_000_000,
                        }))
                    }
                }),
            )
            .route(
                "/callback",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    let amount: u64 = params.get("amount").unwrap().parse().unwrap();
                    Json(serde_json::json!({ "pr": test_invoice(amount) }))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = reqwest::Client::new();
        let pr = fetch_invoice_from_url(
            &http,
            &format!("{base}/.well-known/lnurlp/alice"),
            5_000_000,
        )
        .await
        .unwrap();
        let parsed = Bolt11Invoice::from_str(&pr).unwrap();
        assert_eq!(parsed.amount_milli_satoshis(), Some(5_000_000));

        // Amount outside min/max bounds is rejected before calling callback.
        assert!(
            fetch_invoice_from_url(&http, &format!("{base}/.well-known/lnurlp/alice"), 500)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fetch_invoice_rejects_mismatched_amount_and_lnurl_errors() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let wrong_cb = format!("{base}/wrong");
        let err_cb = format!("{base}/err");
        let app = Router::new()
            .route(
                "/wrong-meta",
                get(move || {
                    let wrong_cb = wrong_cb.clone();
                    async move {
                        Json(serde_json::json!({
                            "tag": "payRequest",
                            "callback": wrong_cb,
                            "minSendable": 1_000,
                            "maxSendable": 100_000_000,
                        }))
                    }
                }),
            )
            .route(
                "/wrong",
                get(|| async { Json(serde_json::json!({ "pr": test_invoice(9_000_000) })) }),
            )
            .route(
                "/err-meta",
                get(move || {
                    let err_cb = err_cb.clone();
                    async move {
                        Json(serde_json::json!({
                            "tag": "payRequest",
                            "callback": err_cb,
                            "minSendable": 1_000,
                            "maxSendable": 100_000_000,
                        }))
                    }
                }),
            )
            .route(
                "/err",
                get(|| async {
                    Json(serde_json::json!({ "status": "ERROR", "reason": "wallet offline" }))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = reqwest::Client::new();
        let mismatch = fetch_invoice_from_url(&http, &format!("{base}/wrong-meta"), 5_000_000)
            .await
            .unwrap_err();
        assert!(
            mismatch.to_string().contains("does not match"),
            "{mismatch:#}"
        );

        let err = fetch_invoice_from_url(&http, &format!("{base}/err-meta"), 5_000_000)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("wallet offline"), "{err:#}");
    }
}
