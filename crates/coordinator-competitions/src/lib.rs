//! Competition lifecycle, invoices, payouts, leaderboards, and recovery records for coordinator.

mod competitions;
mod invoices;
pub mod leaderboard;
pub mod recovery;

pub use competitions::*;
pub use invoices::*;

use coordinator_infra::{db::DatabaseWriteError, oracle::Error as OracleError};
use coordinator_social::SocialError;
use thiserror::Error;
use time::OffsetDateTime;

#[derive(Error, Debug)]
pub enum Error {
    #[error("item not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    BadRequest(String),
    /// The request contradicts what an earlier one already fixed.
    #[error("{0}")]
    Conflict(String),
    #[error("problem querying db: {0}")]
    DbError(#[from] sqlx::Error),
    #[error("database write failed: {0}")]
    DatabaseWrite(#[from] DatabaseWriteError),
    #[error("{0}")]
    OracleFailed(#[from] OracleError),
    #[error("invalid signature for request")]
    InvalidSignature(String),
    #[error("invalid json: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("background thread died: {0}")]
    Thread(String),
    #[error("internal error")]
    Bitcoin(#[from] anyhow::Error),
    #[error("Competition full, total_allowed_entries matches total_entries")]
    CompetitionFull,
    #[error("No ticket available for competition")]
    NoAvailableTickets,
    #[error("Too late to sign with ticket. Signing must end by {0}, but current time is {1}")]
    TooLateToSign(OffsetDateTime, OffsetDateTime),
    #[error("Payout payment failed: {0}")]
    PaymentFailed(String),
    /// Retryable: a ticket is never priced without a network fee estimate.
    #[error("{}", competitions::FEE_ESTIMATE_UNAVAILABLE)]
    FeeEstimateUnavailable,
    /// Retryable later: no ticket is issued while the network fee would be too large a share of
    /// the entry.
    #[error("{}", competitions::ENTRIES_PAUSED)]
    EntriesPaused,
    /// Retryable later: no ticket for an Arkade competition is issued while the Arkade server is
    /// failing batch steps.
    #[error("{}", competitions::ARKADE_UNAVAILABLE)]
    ArkadeUnavailable,
    /// Retryable: the swap service cannot fund an entry's swap right now.
    #[error("{}", competitions::SWAPS_UNAVAILABLE)]
    SwapsUnavailable,
    /// The coordinator only settles what it owes: no competition, ticket or entry is taken.
    #[error("{}", competitions::SETTLE_ONLY_PAUSED)]
    SettleOnly,
}

impl Error {
    /// A refusal the player can act on, such as a full competition or a used ticket, rather
    /// than a fault. Routes log these as warnings, so errors mean something is broken.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Error::NoAvailableTickets
                | Error::CompetitionFull
                | Error::BadRequest(_)
                | Error::Conflict(_)
                | Error::NotFound(_)
                | Error::InvalidSignature(_)
                | Error::FeeEstimateUnavailable
                | Error::EntriesPaused
                | Error::ArkadeUnavailable
                | Error::SwapsUnavailable
                | Error::SettleOnly
        )
    }

    /// The error with its causes, for logs. Players see `Bitcoin` errors only as "internal
    /// error", which says nothing to an operator.
    pub fn detail(&self) -> String {
        match self {
            Error::Bitcoin(error) => format!("{error:#}"),
            other => other.to_string(),
        }
    }
}

impl From<SocialError> for Error {
    fn from(error: SocialError) -> Self {
        match error {
            SocialError::NotFound(message) => Self::NotFound(message),
            SocialError::BadRequest(message) => Self::BadRequest(message),
            SocialError::DbError(err) => Self::DbError(err),
            SocialError::DatabaseWrite(err) => Self::DatabaseWrite(err),
            SocialError::InvalidJson(err) => Self::InvalidJson(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use coordinator_infra::db::sole_writer_audit;

    /// Every write transaction is opened with `BEGIN IMMEDIATE` inside `sole-writer`,
    /// so production stores in `coordinator-competitions` must never open manual `BEGIN` /
    /// `begin_with` transactions.
    #[test]
    fn write_transactions_take_the_write_lock_when_they_begin() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        sole_writer_audit::assert_sole_writer_owns_transactions(
            &manifest_dir.join("src"),
            "coordinator-competitions",
            80,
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
