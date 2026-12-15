//! User accounts, authentication proof-of-work, feedback, mainnet signups, and watch-video
//! curation for coordinator.

pub mod feedback;
pub mod mainnet_signup;
pub mod users;
pub mod watch_videos;

use coordinator_infra::db::DatabaseWriteError;
use thiserror::Error;

/// Errors returned by `coordinator-social` stores and account helpers.
#[derive(Error, Debug)]
pub enum SocialError {
    #[error("item not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("problem querying db: {0}")]
    DbError(#[from] sqlx::Error),
    #[error("database write failed: {0}")]
    DatabaseWrite(#[from] DatabaseWriteError),
    #[error("invalid json: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use coordinator_infra::db::sole_writer_audit;

    /// Every write transaction is opened with `BEGIN IMMEDIATE` inside `sole-writer`,
    /// so production stores in `coordinator-social` must never open manual `BEGIN` /
    /// `begin_with` transactions.
    #[test]
    fn write_transactions_take_the_write_lock_when_they_begin() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        sole_writer_audit::assert_sole_writer_owns_transactions(
            &manifest_dir.join("src"),
            "coordinator-social",
            8,
        );
    }

    #[test]
    fn write_lock_audit_catches_begin_after_inline_cfg_test_helper() {
        let source = "\
            #[cfg(test)]\n\
            fn helper() { let _ = conn.begin(); }\n\
            pub fn prod() { let _ = conn.begin(); }\n";
        assert_eq!(
            sole_writer_audit::find_manual_write_transactions(source),
            vec![3]
        );
    }
}
