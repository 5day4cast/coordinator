//! coordinator-core: Shared types for coordinator server and WASM client
//!
//! This crate contains types that are shared between the server and browser client.

pub mod satellite;
pub mod types;

#[cfg(feature = "keymeld")]
pub mod keymeld;

#[cfg(feature = "server")]
pub mod nip98;

#[cfg(feature = "server")]
pub mod request_context;

#[cfg(feature = "server")]
pub use nip98::create_auth_event;
#[cfg(feature = "server")]
pub use request_context::ParentRequestId;
pub use satellite::{live_loop_options, loop_hours, LiveLoopOption};
pub use types::*;
