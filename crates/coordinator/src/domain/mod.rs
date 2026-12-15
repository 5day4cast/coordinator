//! Domain re-export facade over `coordinator-competitions` and `coordinator-social`.

pub use coordinator_competitions::*;
pub use coordinator_social::{feedback, mainnet_signup, users, watch_videos, SocialError};
pub use users::*;
