//! `ark-swapd` library target: swaps Lightning payments into Arkade escrow VTXOs.
//!
//! Exposes the swapper, wallet, store, LND, Electrum, and worker modules so fault, fuzz,
//! property, and mutation test harnesses can exercise them directly.

pub mod api;
pub mod coins;
pub mod config;
pub mod electrum;
#[cfg(test)]
mod indexer_accounting_tests;
pub mod indexer_backoff;
pub mod indexer_budget;
pub mod invoices;
pub mod lnd;
pub mod onchain_wallet;
pub mod preimages;
pub mod read_retry;
pub mod refund;
pub mod request_context;
pub mod store;
pub mod swap;
pub mod vtxo_sync;
pub mod wallet;
pub mod worker;
