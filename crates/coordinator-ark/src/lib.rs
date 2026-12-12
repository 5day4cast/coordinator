//! Arkade batches for queued competitions, over arkd's gRPC API.
//!
//! Each entry's buy-in waits in an escrow VTXO (see `coordinator-ark-escrow`).
//! At kickoff, [`fund_pool`] spends a pool's escrows into its on-chain DLC funding output in one Arkade batch.
//! The Arkade server supplies the on-chain liquidity, so the coordinator fronts nothing.
//!
//! - [`ArkServer`]: connect, read `/v1/info`, and issue escrows the server will accept.
//! - [`EscrowSigner`]: Keymeld signs as each player, and the coordinator signs with its own key.
//! - [`KickoffHooks::before_forfeits`]: runs once the commitment transaction is known, before anything is forfeited.
//! - [`DlcKickoff`]: signs the pool's ticketed DLC in that hook, against the batch's funding output.
//! - [`delete_pool_intent`], [`delete_escrow_intent`]: take escrows out of arkd's batch queue, where
//!   an intent that was never confirmed would otherwise hold them.
//! - [`build_refund`]: an escrow's refund, offchain, into the swap that pays its player.
//! - [`recover_escrow`]: the same refund in a batch, for an escrow whose VTXO expired.
//!
//! See `docs/QUEUED_COMPETITIONS.md`.

mod dlc;
mod error;
pub mod indexer_budget;
mod intent_fee;
mod kickoff;
mod recover;
mod refund;
mod server;
mod signer;
#[cfg(feature = "test-utils")]
pub mod testing;
mod transport;

pub use dlc::{ContractSigner, DlcKickoff, LocalContractSigner};
pub use error::{BoxError, Error};
pub use intent_fee::intent_fee;
pub use kickoff::{
    delete_escrow_intent, delete_pool_intent, fund_pool, EscrowInput, Kickoff, KickoffConfig,
    KickoffHooks, PoolFunding,
};
pub use recover::{recover_escrow, recover_escrow_into, Recovery};
pub use refund::{
    build_refund, sign_refund_ark_tx, sign_refund_checkpoint, verify_server_offchain_submission,
    RefundTransactions,
};
pub use server::{address_hrp, escrow_terms, server_rules, ArkServer};
pub use signer::{
    script_spend_sighash, EscrowSigner, KeypairSigner, SigningPurpose, SigningRequest,
};
pub use transport::{
    ArkClient, ArkTransport, EventStream, OffchainSubmission, ScriptTransaction, SubscriptionEvent,
    SubscriptionStream,
};

/// What [`ArkTransport::vtxos`] lists, and the addresses it lists them for.
pub use ark_core::server::VirtualTxOutPoint;
pub use ark_core::ArkAddress;
