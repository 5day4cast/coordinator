//! coordinator-core: Shared types for coordinator server, templates, and WASM client.
//!
//! This crate contains pure types, constants, and stateless math shared across workspace crates.

pub mod admin_reports;
pub mod admin_weather;
pub mod cache;
pub mod competition;
pub mod coordinator_fee;
pub mod feedback;
pub mod leaderboard;
pub mod mainnet_signup;
pub mod oracle;
pub mod query;
pub mod satellite;
pub mod types;
pub mod visitor_logs;
pub mod watch_videos;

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
pub use satellite::{live_loop_options, loop_hours, LiveLoopOption, SATELLITE_PATH};
pub use types::*;
