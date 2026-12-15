mod coordinator;
mod home;
#[cfg(test)]
mod list_projection_tests;
mod pages;
mod system;

use axum::{
    response::{IntoResponse, Response},
    Json,
};
use hyper::StatusCode;
use serde_json::json;
use std::borrow::Borrow;

use crate::{
    api::extractors::AuthError,
    domain::{Error, PowRejection, SocialError},
    infra::db::{is_sqlite_busy, DatabaseWriteError},
};

pub use coordinator::*;
pub use pages::*;
pub use system::*;

/// Pages that answer 401 without a signature. Each must also be in
/// `AUTH_REQUIRED` in `templates/shared/htmx_auth.js`: htmx does not swap a 4xx
/// (see `HTMX_CONFIG`), so an unsigned account page leaves the content blank and
/// a player reads it as their log-in not having taken.
/// `every_account_page_is_signed_by_the_htmx_extension` holds the two together.
#[cfg(test)]
pub(crate) const ACCOUNT_PAGES: [&str; 2] = ["/entries", "/payouts"];

/// Preserve typed failures until Axum builds the HTTP response.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(transparent)]
    Domain(#[from] Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// An account creation without a valid proof of work. The body names it with
    /// `"code": "pow_rejected"`, so the page can solve a fresh challenge and send again.
    #[error(transparent)]
    Pow(#[from] PowRejection),
    /// A passkey account attempted to pay for its first entry before saving its recovery key.
    #[error("Save your recovery key before paying for your first entry.")]
    RecoveryKeyNotSaved,
    #[error("{0}")]
    Status(StatusCode),
}

impl From<SocialError> for ApiError {
    fn from(error: SocialError) -> Self {
        Self::Domain(Error::from(error))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Domain(error) => error.into_response(),
            Self::Auth(error) => error.into_response(),
            Self::Pow(rejection) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": rejection.to_string(), "code": "pow_rejected" })),
            )
                .into_response(),
            Self::RecoveryKeyNotSaved => (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "Save your recovery key before paying for your first entry.",
                    "code": "recovery_key_not_saved"
                })),
            )
                .into_response(),
            Self::Status(status) => status.into_response(),
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, error_message) = match self.borrow() {
            Error::NoAvailableTickets => (StatusCode::BAD_REQUEST, self.to_string()),
            Error::CompetitionFull => (StatusCode::BAD_REQUEST, self.to_string()),
            Error::BadRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Error::Conflict(_) => (StatusCode::CONFLICT, self.to_string()),
            Error::PaymentFailed(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Error::NotFound(_) => (StatusCode::NOT_FOUND, self.to_string()),
            Error::InvalidSignature(_) => (StatusCode::FORBIDDEN, self.to_string()),
            Error::FeeEstimateUnavailable => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            Error::EntriesPaused => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            Error::ArkadeUnavailable => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            Error::SwapsUnavailable => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            Error::SettleOnly => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
            // Retryable: the oracle is restarting or has not fitted its lines yet. Its message
            // may name internal addresses, so it is logged rather than returned.
            Error::OracleFailed(error) => {
                log::warn!("Oracle request failed: {error}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    String::from("the oracle is unavailable right now; try again in a moment"),
                )
            }
            Error::DatabaseWrite(error) => {
                log::error!("Database write failed: {error}");
                match error {
                    DatabaseWriteError::Unavailable => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        String::from("database write was not accepted"),
                    ),
                    DatabaseWriteError::Database(sqlx_error) if is_sqlite_busy(sqlx_error) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        String::from("database is busy; please retry shortly"),
                    ),
                    DatabaseWriteError::OutcomeUnknown => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        String::from(
                            "database write outcome is unknown; do not retry automatically",
                        ),
                    ),
                    DatabaseWriteError::Database(_) | DatabaseWriteError::Invariant(_) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        String::from("internal server error"),
                    ),
                }
            }
            Error::DbError(sqlx_error) if is_sqlite_busy(sqlx_error) => {
                log::warn!("Database read busy: {sqlx_error}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    String::from("database is busy; please retry shortly"),
                )
            }
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                String::from("internal server error"),
            ),
        };
        let body = Json(json!({
            "error": error_message,
        }));
        (status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn client_errors_keep_their_message_and_internal_ones_do_not() {
        for (error, status, message) in [
            (
                Error::NotFound("entry 1".into()),
                StatusCode::NOT_FOUND,
                "item not found: entry 1",
            ),
            (
                Error::BadRequest("bad".into()),
                StatusCode::BAD_REQUEST,
                "bad",
            ),
            (
                Error::Conflict("taken".into()),
                StatusCode::CONFLICT,
                "taken",
            ),
            (
                Error::InvalidSignature("nope".into()),
                StatusCode::FORBIDDEN,
                "invalid signature for request",
            ),
            (
                Error::PaymentFailed("routing".into()),
                StatusCode::BAD_REQUEST,
                "Payout payment failed: routing",
            ),
            (
                Error::EntriesPaused,
                StatusCode::SERVICE_UNAVAILABLE,
                "Entries are paused while Bitcoin network fees are high",
            ),
            (
                Error::ArkadeUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "Entries are paused while the Arkade network recovers; try again in a little while",
            ),
            (
                Error::SettleOnly,
                StatusCode::SERVICE_UNAVAILABLE,
                "Entries are paused",
            ),
            (
                Error::FeeEstimateUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "The Bitcoin network fee estimate is unavailable right now, so no ticket was issued; try again in a moment",
            ),
            (
                Error::SwapsUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "Lightning payments are unavailable for a moment, so no invoice was made; try again in a moment",
            ),
            (
                Error::OracleFailed(crate::infra::oracle::Error::BadRequest(
                    "no line has been fitted yet".into(),
                )),
                StatusCode::SERVICE_UNAVAILABLE,
                "the oracle is unavailable right now; try again in a moment",
            ),
            (
                Error::Bitcoin(anyhow::anyhow!("private node detail")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
            (
                Error::Thread("worker".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status(), status);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body, json!({ "error": message }));
        }
    }

    #[tokio::test]
    async fn a_refused_proof_of_work_says_so_and_names_its_code() {
        let response = ApiError::from(PowRejection::Expired).into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body,
            json!({
                "error": "The sign-up proof of work expired; try again",
                "code": "pow_rejected",
            })
        );
    }

    #[derive(Debug)]
    struct FakeBusyDbError;

    impl std::fmt::Display for FakeBusyDbError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("database is locked (private path detail)")
        }
    }

    impl std::error::Error for FakeBusyDbError {}

    impl sqlx::error::DatabaseError for FakeBusyDbError {
        fn message(&self) -> &str {
            "database is locked"
        }

        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(std::borrow::Cow::Borrowed("5"))
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[tokio::test]
    async fn write_failures_distinguish_rejection_from_unknown_outcome() {
        for (error, status, message) in [
            (
                Error::DatabaseWrite(DatabaseWriteError::Unavailable),
                StatusCode::SERVICE_UNAVAILABLE,
                "database write was not accepted",
            ),
            (
                Error::DatabaseWrite(DatabaseWriteError::Database(sqlx::Error::Database(
                    Box::new(FakeBusyDbError),
                ))),
                StatusCode::SERVICE_UNAVAILABLE,
                "database is busy; please retry shortly",
            ),
            (
                Error::DbError(sqlx::Error::Database(Box::new(FakeBusyDbError))),
                StatusCode::SERVICE_UNAVAILABLE,
                "database is busy; please retry shortly",
            ),
            (
                Error::DatabaseWrite(DatabaseWriteError::OutcomeUnknown),
                StatusCode::INTERNAL_SERVER_ERROR,
                "database write outcome is unknown; do not retry automatically",
            ),
            (
                Error::DatabaseWrite(DatabaseWriteError::Database(sqlx::Error::Protocol(
                    "private database detail".into(),
                ))),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
            (
                Error::DatabaseWrite(DatabaseWriteError::Invariant("internal invariant")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status(), status);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body, json!({ "error": message }));
        }
    }
}
