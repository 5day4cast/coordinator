use async_trait::async_trait;
use bitcoin::hashes::{sha256, Hash};
use log::{debug, info};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::lightning::{
    extract_payment_hash_from_invoice, InvoiceAddResponse, InvoiceLookupResponse, InvoiceState,
    InvoiceUpdate, Ln, PaymentLookupResponse, PaymentNotFound, PaymentUpdate, SentPayment,
};
use coordinator_core::PaymentStatus;

/// A mock invoice stored in the MockLnClient
#[derive(Debug, Clone)]
struct MockInvoice {
    payment_hash: String,
    payment_request: String,
    state: InvoiceState,
    value_sats: u64,
    memo: Option<String>,
    created_at: OffsetDateTime,
    preimage: Option<String>,
}

/// A mock Lightning Network client for E2E testing.
///
/// This client simulates LND behavior without requiring a real Lightning node.
/// Invoices can be auto-accepted after a configurable delay, or manually
/// controlled via the `accept_invoice` and `settle_invoice` methods.
#[derive(Clone)]
pub struct MockLnClient {
    invoices: Arc<RwLock<HashMap<String, MockInvoice>>>,
    payments: Arc<RwLock<HashMap<String, PaymentStatus>>>,
    /// The proof of each payment, when the invoice reveals it: `MockLnurlPay` uses an
    /// invoice's preimage as its payment secret, as a real payee's node would return it.
    preimages: Arc<RwLock<HashMap<String, String>>>,
    /// Payments sent, so a test can tell a resumed payout or refund never paid twice.
    sent: Arc<std::sync::atomic::AtomicUsize>,
    /// Every payment sent, as LND's payment history lists it.
    history: Arc<RwLock<Vec<SentPayment>>>,
    auto_accept_delay: Option<Duration>,
    invoice_counter: Arc<RwLock<u64>>,
    /// Senders for invoice update subscriptions
    invoice_subscribers: Arc<RwLock<Vec<mpsc::Sender<InvoiceUpdate>>>>,
    /// Senders for payment update subscriptions
    payment_subscribers: Arc<RwLock<Vec<mpsc::Sender<PaymentUpdate>>>>,
}

impl Default for MockLnClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MockLnClient {
    /// Create a new MockLnClient with no auto-accept behavior.
    pub fn new() -> Self {
        Self {
            invoices: Arc::new(RwLock::new(HashMap::new())),
            payments: Arc::new(RwLock::new(HashMap::new())),
            preimages: Arc::new(RwLock::new(HashMap::new())),
            sent: Arc::default(),
            history: Arc::default(),
            auto_accept_delay: None,
            invoice_counter: Arc::new(RwLock::new(0)),
            invoice_subscribers: Arc::new(RwLock::new(Vec::new())),
            payment_subscribers: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Create a new MockLnClient that auto-accepts invoices after the given delay.
    pub fn with_auto_accept(delay: Duration) -> Self {
        Self {
            invoices: Arc::new(RwLock::new(HashMap::new())),
            payments: Arc::new(RwLock::new(HashMap::new())),
            preimages: Arc::new(RwLock::new(HashMap::new())),
            sent: Arc::default(),
            history: Arc::default(),
            auto_accept_delay: Some(delay),
            invoice_counter: Arc::new(RwLock::new(0)),
            invoice_subscribers: Arc::new(RwLock::new(Vec::new())),
            payment_subscribers: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Manually accept an invoice by its payment hash (hex-encoded).
    /// This simulates a user paying the invoice.
    pub fn accept_invoice(&self, payment_hash_hex: &str) -> Result<(), String> {
        let update = self.mark_invoice_accepted(payment_hash_hex)?;
        self.broadcast_invoice_update(update);
        Ok(())
    }

    fn mark_invoice_accepted(&self, payment_hash_hex: &str) -> Result<InvoiceUpdate, String> {
        let mut invoices = self.invoices.write().map_err(|e| e.to_string())?;
        let invoice = invoices
            .get_mut(payment_hash_hex)
            .ok_or_else(|| format!("Invoice {} not found", payment_hash_hex))?;
        if invoice.state != InvoiceState::Open {
            return Err(format!(
                "Invoice {} is not in Open state (current: {:?})",
                payment_hash_hex, invoice.state
            ));
        }
        invoice.state = InvoiceState::Accepted;
        info!("Mock: Invoice {} accepted", payment_hash_hex);
        Ok(InvoiceUpdate {
            payment_hash: payment_hash_hex.to_string(),
            state: InvoiceState::Accepted,
            amt_paid_sat: Some(invoice.value_sats),
        })
    }

    /// Manually settle an invoice by its payment hash (hex-encoded).
    pub fn settle_invoice_by_hash(&self, payment_hash_hex: &str) -> Result<(), String> {
        let update = self.mark_invoice_settled(payment_hash_hex)?;
        self.broadcast_invoice_update(update);
        Ok(())
    }

    fn mark_invoice_settled(&self, payment_hash_hex: &str) -> Result<InvoiceUpdate, String> {
        let mut invoices = self.invoices.write().map_err(|e| e.to_string())?;
        let invoice = invoices
            .get_mut(payment_hash_hex)
            .ok_or_else(|| format!("Invoice {} not found", payment_hash_hex))?;
        if invoice.state != InvoiceState::Accepted && invoice.state != InvoiceState::Open {
            return Err(format!(
                "Invoice {} cannot be settled (current: {:?})",
                payment_hash_hex, invoice.state
            ));
        }
        invoice.state = InvoiceState::Settled;
        info!("Mock: Invoice {} settled", payment_hash_hex);
        Ok(InvoiceUpdate {
            payment_hash: payment_hash_hex.to_string(),
            state: InvoiceState::Settled,
            amt_paid_sat: Some(invoice.value_sats),
        })
    }

    /// How many payments were sent.
    pub fn payments_sent(&self) -> usize {
        self.sent.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many invoices were added, so a test can tell a retried request issued no second one.
    pub fn invoices_added(&self) -> u64 {
        self.invoice_counter
            .read()
            .map(|counter| *counter)
            .unwrap_or(0)
    }

    /// Reset all mock state (invoices and payments).
    pub fn reset(&self) {
        if let Ok(mut invoices) = self.invoices.write() {
            invoices.clear();
        }
        if let Ok(mut preimages) = self.preimages.write() {
            preimages.clear();
        }
        if let Ok(mut payments) = self.payments.write() {
            payments.clear();
        }
        if let Ok(mut counter) = self.invoice_counter.write() {
            *counter = 0;
        }
        if let Ok(mut subs) = self.invoice_subscribers.write() {
            subs.clear();
        }
        if let Ok(mut subs) = self.payment_subscribers.write() {
            subs.clear();
        }
        info!("Mock LN client state reset");
    }

    /// Get the current state of an invoice by payment hash.
    pub fn get_invoice_state(&self, payment_hash_hex: &str) -> Option<InvoiceState> {
        self.invoices
            .read()
            .ok()
            .and_then(|invoices| invoices.get(payment_hash_hex).map(|i| i.state.clone()))
    }

    /// A real, signed regtest BOLT11 invoice for `payment_hash_hex`, so the
    /// browser wallet's invoice checks (amount, network, expiry) pass in e2e runs.
    /// It is signed by a fixed test key; nothing can pay it.
    fn generate_mock_invoice(
        &self,
        value_sats: u64,
        payment_hash_hex: &str,
    ) -> Result<String, anyhow::Error> {
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

        let mut payment_hash = [0u8; 32];
        hex::decode_to_slice(payment_hash_hex, &mut payment_hash)
            .map_err(|e| anyhow::anyhow!("payment hash is not 32 bytes of hex: {e}"))?;
        let key = SecretKey::from_slice(&[0x42; 32])?;
        let invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("mock invoice".into())
            .payment_hash(sha256::Hash::from_byte_array(payment_hash))
            .payment_secret(PaymentSecret([0x24; 32]))
            .amount_milli_satoshis(value_sats * 1000)
            .current_timestamp()
            .min_final_cltv_expiry_delta(18)
            .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))?;
        Ok(invoice.to_string())
    }

    fn spawn_auto_accept(&self, payment_hash_hex: String, delay: Duration) {
        let invoices = self.invoices.clone();
        let invoice_subscribers = self.invoice_subscribers.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let update = Self::auto_accept_update(&invoices, &payment_hash_hex, delay);

            // Broadcast update outside the lock
            if let Some(update) = update {
                if let Ok(subs) = invoice_subscribers.read() {
                    for tx in subs.iter() {
                        let _ = tx.try_send(update.clone());
                    }
                }
            }
        });
    }

    fn auto_accept_update(
        invoices: &RwLock<HashMap<String, MockInvoice>>,
        payment_hash_hex: &str,
        delay: Duration,
    ) -> Option<InvoiceUpdate> {
        let mut invoices = invoices.write().ok()?;
        let invoice = invoices.get_mut(payment_hash_hex)?;
        if invoice.state != InvoiceState::Open {
            return None;
        }
        invoice.state = InvoiceState::Accepted;
        info!(
            "Mock: Auto-accepted invoice {} after {:?}",
            payment_hash_hex, delay
        );
        Some(InvoiceUpdate {
            payment_hash: payment_hash_hex.to_string(),
            state: InvoiceState::Accepted,
            amt_paid_sat: Some(invoice.value_sats),
        })
    }

    /// An invoice for `payment_hash_hex`, as a payee would issue it; nothing is stored.
    pub fn invoice_for_hash(
        &self,
        value_sats: u64,
        payment_hash_hex: &str,
    ) -> anyhow::Result<String> {
        self.generate_mock_invoice(value_sats, payment_hash_hex)
    }

    /// Record what LND knows of a payment, as if this node had sent it.
    pub fn set_payment(
        &self,
        payment_hash_hex: &str,
        status: PaymentStatus,
        preimage: Option<String>,
    ) -> anyhow::Result<()> {
        self.record_payment_status(payment_hash_hex.to_owned(), status)?;
        if let Some(preimage) = preimage {
            self.preimages
                .write()
                .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?
                .insert(payment_hash_hex.to_owned(), preimage);
        }
        Ok(())
    }

    fn store_invoice(&self, invoice: MockInvoice) -> anyhow::Result<()> {
        let mut invoices = self
            .invoices
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
        invoices.insert(invoice.payment_hash.clone(), invoice);
        Ok(())
    }

    fn record_payment_status(
        &self,
        payment_hash: String,
        status: PaymentStatus,
    ) -> anyhow::Result<()> {
        let mut payments = self
            .payments
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
        payments.insert(payment_hash, status);
        Ok(())
    }

    fn register_invoice_subscriber(&self, tx: mpsc::Sender<InvoiceUpdate>) -> anyhow::Result<()> {
        let mut subs = self
            .invoice_subscribers
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
        subs.push(tx);
        Ok(())
    }

    fn register_payment_subscriber(&self, tx: mpsc::Sender<PaymentUpdate>) -> anyhow::Result<()> {
        let mut subs = self
            .payment_subscribers
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
        subs.push(tx);
        Ok(())
    }

    /// Broadcast an invoice update to all subscribers
    fn broadcast_invoice_update(&self, update: InvoiceUpdate) {
        if let Ok(mut subs) = self.invoice_subscribers.write() {
            // Remove closed channels
            subs.retain(|tx| !tx.is_closed());
            for tx in subs.iter() {
                let _ = tx.try_send(update.clone());
            }
        }
    }

    /// Broadcast a payment update to all subscribers
    fn broadcast_payment_update(&self, update: PaymentUpdate) {
        if let Ok(mut subs) = self.payment_subscribers.write() {
            // Remove closed channels
            subs.retain(|tx| !tx.is_closed());
            for tx in subs.iter() {
                let _ = tx.try_send(update.clone());
            }
        }
    }
}

#[async_trait]
impl Ln for MockLnClient {
    async fn ping(&self) -> Result<(), anyhow::Error> {
        info!("Mock LN: ping successful");
        Ok(())
    }

    async fn add_hold_invoice(
        &self,
        value: u64,
        _expiry_time_secs: u64,
        ticket_hash_hex: String,
        competition_id: Uuid,
    ) -> Result<InvoiceAddResponse, anyhow::Error> {
        debug!(
            "Mock LN: Creating hold invoice for {} sats, competition {}",
            value, competition_id
        );

        let payment_request = self.generate_mock_invoice(value, &ticket_hash_hex)?;

        let memo = format!("c:{}", competition_id);

        let invoice = MockInvoice {
            payment_hash: ticket_hash_hex.clone(),
            payment_request: payment_request.clone(),
            state: InvoiceState::Open,
            value_sats: value,
            memo: Some(memo),
            created_at: OffsetDateTime::now_utc(),
            preimage: None,
        };

        self.store_invoice(invoice)?;

        // If auto-accept is enabled, schedule acceptance
        if let Some(delay) = self.auto_accept_delay {
            self.spawn_auto_accept(ticket_hash_hex, delay);
        }

        let mut counter = self
            .invoice_counter
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
        *counter += 1;
        let add_index = counter.to_string();

        Ok(InvoiceAddResponse {
            payment_request,
            add_index,
            payment_addr: String::new(),
        })
    }

    async fn add_invoice(
        &self,
        value: u64,
        _expiry_time_secs: u64,
        memo: String,
        competition_id: Uuid,
    ) -> Result<InvoiceAddResponse, anyhow::Error> {
        debug!(
            "Mock LN: Creating regular invoice for {} sats, competition {}",
            value, competition_id
        );

        // Generate a deterministic payment hash
        let hash_input = format!("{}:{}:{}", competition_id, value, memo);
        let payment_hash = sha256::Hash::hash(hash_input.as_bytes());
        let payment_hash_hex = hex::encode(payment_hash.to_byte_array());

        let payment_request = self.generate_mock_invoice(value, &payment_hash_hex)?;

        let invoice = MockInvoice {
            payment_hash: payment_hash_hex.clone(),
            payment_request: payment_request.clone(),
            state: InvoiceState::Open,
            value_sats: value,
            memo: Some(format!("{} - competition_id:{}", memo, competition_id)),
            created_at: OffsetDateTime::now_utc(),
            preimage: None,
        };

        self.store_invoice(invoice)?;

        let mut counter = self
            .invoice_counter
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;
        *counter += 1;
        let add_index = counter.to_string();

        Ok(InvoiceAddResponse {
            payment_request,
            add_index,
            payment_addr: String::new(),
        })
    }

    async fn create_invoice(
        &self,
        value: u64,
        _expiry_time_secs: u64,
    ) -> Result<String, anyhow::Error> {
        let hash_input = format!(
            "simple:{}:{}",
            value,
            OffsetDateTime::now_utc().unix_timestamp()
        );
        let payment_hash = sha256::Hash::hash(hash_input.as_bytes());
        let payment_hash_hex = hex::encode(payment_hash.to_byte_array());

        let payment_request = self.generate_mock_invoice(value, &payment_hash_hex)?;

        let invoice = MockInvoice {
            payment_hash: payment_hash_hex.clone(),
            payment_request: payment_request.clone(),
            state: InvoiceState::Open,
            value_sats: value,
            memo: None,
            created_at: OffsetDateTime::now_utc(),
            preimage: None,
        };

        self.store_invoice(invoice)?;

        Ok(payment_request)
    }

    async fn cancel_hold_invoice(&self, ticket_hash_hex: String) -> Result<(), anyhow::Error> {
        let mut invoices = self
            .invoices
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;

        if let Some(invoice) = invoices.get_mut(&ticket_hash_hex) {
            invoice.state = InvoiceState::Canceled;
            info!("Mock LN: Canceled invoice {}", ticket_hash_hex);
            Ok(())
        } else {
            Err(anyhow::anyhow!("Invoice {} not found", ticket_hash_hex))
        }
    }

    async fn settle_hold_invoice(&self, ticket_preimage: String) -> Result<(), anyhow::Error> {
        // Compute the payment hash from the preimage
        let preimage_bytes = hex::decode(&ticket_preimage)
            .map_err(|e| anyhow::anyhow!("Failed to decode preimage: {}", e))?;
        let payment_hash = sha256::Hash::hash(&preimage_bytes);
        let payment_hash_hex = hex::encode(payment_hash.to_byte_array());

        let mut invoices = self
            .invoices
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;

        if let Some(invoice) = invoices.get_mut(&payment_hash_hex) {
            if invoice.state == InvoiceState::Accepted {
                invoice.state = InvoiceState::Settled;
                invoice.preimage = Some(ticket_preimage);
                info!("Mock LN: Settled invoice {}", payment_hash_hex);
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "Invoice {} is not in Accepted state",
                    payment_hash_hex
                ))
            }
        } else {
            Err(anyhow::anyhow!("Invoice {} not found", payment_hash_hex))
        }
    }

    async fn lookup_invoice(&self, r_hash: &str) -> Result<InvoiceLookupResponse, anyhow::Error> {
        let invoices = self
            .invoices
            .read()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;

        if let Some(invoice) = invoices.get(r_hash) {
            Ok(InvoiceLookupResponse {
                state: invoice.state.clone(),
                memo: invoice.memo.clone(),
                r_hash: invoice.payment_hash.clone(),
                value: invoice.value_sats.to_string(),
                settled: invoice.state == InvoiceState::Settled,
                creation_date: invoice.created_at.unix_timestamp().to_string(),
                settle_date: if invoice.state == InvoiceState::Settled {
                    OffsetDateTime::now_utc().unix_timestamp().to_string()
                } else {
                    "0".to_string()
                },
                payment_request: invoice.payment_request.clone(),
                expiry: "3600".to_string(),
            })
        } else {
            Err(anyhow::anyhow!("Invoice {} not found", r_hash))
        }
    }

    async fn lookup_payment(&self, r_hash: &str) -> Result<PaymentLookupResponse, anyhow::Error> {
        let payments = self
            .payments
            .read()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?;

        let status = payments.get(r_hash).cloned().ok_or(PaymentNotFound)?;
        let payment_preimage = self
            .preimages
            .read()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?
            .get(r_hash)
            .cloned();

        Ok(PaymentLookupResponse {
            payment_hash: r_hash.to_string(),
            value: "0".to_string(),
            creation_date: OffsetDateTime::now_utc().unix_timestamp().to_string(),
            fee: "0".to_string(),
            payment_preimage,
            value_sat: "0".to_string(),
            value_msat: "0".to_string(),
            payment_request: String::new(),
            status,
            fee_sat: "0".to_string(),
            fee_msat: "0".to_string(),
            creation_time_ns: "0".to_string(),
            failure_reason: String::new(),
        })
    }

    async fn send_payment(
        &self,
        payout_payment_request: String,
        amount_sats: u64,
        _timeout_seconds: u64,
        _fee_limit_sat: u64,
    ) -> Result<(), anyhow::Error> {
        debug!(
            "Mock LN: Sending payment of {} sats to {}",
            amount_sats, payout_payment_request
        );

        let payment_hash_hex = extract_payment_hash_from_invoice(&payout_payment_request)?;
        self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        self.record_payment_status(payment_hash_hex.clone(), PaymentStatus::Succeeded)?;
        self.history
            .write()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?
            .push(SentPayment {
                payment_hash: payment_hash_hex.clone(),
                payment_request: payout_payment_request.clone(),
                value_sat: amount_sats,
                status: PaymentStatus::Succeeded,
                creation_time_ns: u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos())
                    .unwrap_or_default(),
            });
        if let Ok(invoice) = payout_payment_request.parse::<lightning_invoice::Bolt11Invoice>() {
            let secret = invoice.payment_secret().0;
            if hex::encode(sha256::Hash::hash(&secret).to_byte_array()) == payment_hash_hex {
                self.preimages
                    .write()
                    .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?
                    .insert(payment_hash_hex.clone(), hex::encode(secret));
            }
        }

        // Broadcast payment update to subscribers
        self.broadcast_payment_update(PaymentUpdate {
            payment_hash: payment_hash_hex,
            status: PaymentStatus::Succeeded,
            failure_reason: None,
            preimage: None,
        });

        info!("Mock LN: Payment sent successfully");
        Ok(())
    }

    async fn send_payment_before_height(
        &self,
        invoice: String,
        amount_sats: u64,
        timeout_seconds: u64,
        fee_limit_sat: u64,
        _deadline: super::lightning::PaymentDeadline,
    ) -> Result<(), anyhow::Error> {
        self.send_payment(invoice, amount_sats, timeout_seconds, fee_limit_sat)
            .await
    }

    async fn payments_since(&self, since: i64) -> anyhow::Result<Vec<SentPayment>> {
        let since_ns = u64::try_from(since.max(0))
            .unwrap_or_default()
            .saturating_mul(1_000_000_000);
        Ok(self
            .history
            .read()
            .map_err(|e| anyhow::anyhow!("Lock error: {}", e))?
            .iter()
            .filter(|payment| payment.creation_time_ns >= since_ns)
            .cloned()
            .collect())
    }

    async fn subscribe_invoices(&self) -> Result<mpsc::Receiver<InvoiceUpdate>, anyhow::Error> {
        let (tx, rx) = mpsc::channel(100);

        self.register_invoice_subscriber(tx)?;

        info!("Mock LN: New invoice subscription registered");
        Ok(rx)
    }

    async fn subscribe_payments(&self) -> Result<mpsc::Receiver<PaymentUpdate>, anyhow::Error> {
        let (tx, rx) = mpsc::channel(100);

        self.register_payment_subscriber(tx)?;

        info!("Mock LN: New payment subscription registered");
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mock_ln_ping() {
        let client = MockLnClient::new();
        assert!(client.ping().await.is_ok());
    }

    #[tokio::test]
    async fn test_mock_ln_add_hold_invoice() {
        let client = MockLnClient::new();
        let competition_id = Uuid::now_v7();
        let ticket_hash = "a".repeat(64); // 32 bytes hex

        let response = client
            .add_hold_invoice(1000, 3600, ticket_hash.clone(), competition_id)
            .await
            .unwrap();

        let invoice: lightning_invoice::Bolt11Invoice = response.payment_request.parse().unwrap();
        assert_eq!(invoice.currency(), lightning_invoice::Currency::Regtest);
        assert_eq!(invoice.amount_milli_satoshis(), Some(1_000_000));
        assert_eq!(
            extract_payment_hash_from_invoice(&response.payment_request).unwrap(),
            ticket_hash
        );

        // Invoice should be in Open state
        let state = client.get_invoice_state(&ticket_hash).unwrap();
        assert_eq!(state, InvoiceState::Open);
    }

    #[tokio::test]
    async fn test_mock_ln_accept_invoice() {
        let client = MockLnClient::new();
        let competition_id = Uuid::now_v7();
        let ticket_hash = "b".repeat(64);

        client
            .add_hold_invoice(1000, 3600, ticket_hash.clone(), competition_id)
            .await
            .unwrap();

        // Accept the invoice
        client.accept_invoice(&ticket_hash).unwrap();

        let state = client.get_invoice_state(&ticket_hash).unwrap();
        assert_eq!(state, InvoiceState::Accepted);
    }

    #[tokio::test(start_paused = true)]
    async fn test_mock_ln_auto_accept() {
        let client = MockLnClient::with_auto_accept(Duration::from_millis(100));
        let competition_id = Uuid::now_v7();
        let ticket_hash = "c".repeat(64);

        client
            .add_hold_invoice(1000, 3600, ticket_hash.clone(), competition_id)
            .await
            .unwrap();

        // Wait for auto-accept
        tokio::time::sleep(Duration::from_millis(200)).await;

        let state = client.get_invoice_state(&ticket_hash).unwrap();
        assert_eq!(state, InvoiceState::Accepted);
    }

    #[tokio::test]
    async fn test_mock_ln_lookup_invoice() {
        let client = MockLnClient::new();
        let competition_id = Uuid::now_v7();
        let ticket_hash = "d".repeat(64);

        client
            .add_hold_invoice(1000, 3600, ticket_hash.clone(), competition_id)
            .await
            .unwrap();

        let lookup = client.lookup_invoice(&ticket_hash).await.unwrap();
        assert_eq!(lookup.value, "1000");
        assert_eq!(lookup.state, InvoiceState::Open);
    }

    #[tokio::test]
    async fn test_mock_ln_reset() {
        let client = MockLnClient::new();
        let competition_id = Uuid::now_v7();
        let ticket_hash = "e".repeat(64);

        client
            .add_hold_invoice(1000, 3600, ticket_hash.clone(), competition_id)
            .await
            .unwrap();

        client.reset();

        assert!(client.get_invoice_state(&ticket_hash).is_none());
    }
}
