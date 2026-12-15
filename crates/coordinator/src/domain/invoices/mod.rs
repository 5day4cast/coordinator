mod invoice_subscriber;
mod invoice_watcher;
mod payment_subscriber;
mod payout_watcher;
mod subscription_health;

pub use coordinator_core::PaymentStatus;
pub use invoice_subscriber::InvoiceSubscriber;
pub use invoice_watcher::InvoiceWatcher;
pub use payment_subscriber::PaymentSubscriber;
pub use payout_watcher::PayoutWatcher;
use serde::{Deserialize, Serialize};
pub use subscription_health::SubscriptionHealth;

#[derive(Debug, Serialize, Deserialize)]
pub struct PaymentLookupResponse {
    pub status: PaymentStatus,
    pub payment_error: Option<String>,
    pub payment_preimage: Option<String>,
    pub payment_hash: String,
    pub value_sat: String,
    pub fee_sat: String,
}
