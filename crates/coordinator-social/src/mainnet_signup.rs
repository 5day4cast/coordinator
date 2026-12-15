//! Email addresses submitted for the mainnet launch announcement.
pub use coordinator_core::mainnet_signup::SignupRow;
use coordinator_core::mainnet_signup::MAX_EMAIL_BYTES;
use coordinator_infra::db::DBConnection;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    feedback::{FeedbackLimits, FEEDBACK_POW_BITS, FEEDBACK_POW_MAX_BITS, FEEDBACK_POW_STEP},
    users::SignupPow,
    SocialError as Error,
};

pub struct MainnetSignup {
    pub enabled: bool,
    pub store: MainnetSignupStore,
    pub pow: SignupPow,
    pub limits: FeedbackLimits,
}

impl MainnetSignup {
    pub fn new(enabled: bool, db: DBConnection) -> Self {
        Self {
            enabled,
            store: MainnetSignupStore { db },
            pow: SignupPow::adaptive(FEEDBACK_POW_BITS, FEEDBACK_POW_MAX_BITS, FEEDBACK_POW_STEP),
            limits: FeedbackLimits::default(),
        }
    }
}

/// Accept a single ASCII mailbox, including plus addressing; never silently truncate it.
/// Case and surrounding whitespace do not create another signup.
pub fn normalize_email(value: &str) -> Option<String> {
    let email = value.trim();
    if email.len() > MAX_EMAIL_BYTES || !email.is_ascii() {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".!#$%&'*+-/=?^_`{|}~".contains(&b))
    {
        return None;
    }
    if !domain.contains('.')
        || !domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    Some(email.to_ascii_lowercase())
}

#[derive(Clone)]
pub struct MainnetSignupStore {
    db: DBConnection,
}

#[derive(sqlx::FromRow)]
struct SignupDbRow {
    email: String,
    created_at: String,
}

impl From<SignupDbRow> for SignupRow {
    fn from(row: SignupDbRow) -> Self {
        Self {
            email: row.email,
            created_at: row.created_at,
        }
    }
}

impl MainnetSignupStore {
    /// The unique key makes retries and concurrent submissions idempotent.
    #[sole_writer::write(conn)]
    pub async fn insert(&self, email: String, at: OffsetDateTime) -> Result<(), Error> {
        let created_at = at.format(&Rfc3339).expect("UTC timestamp formats");
        sqlx::query(
            "INSERT INTO mainnet_signups (email, created_at) VALUES (?, ?) ON CONFLICT(email) DO NOTHING",
        )
        .bind(email)
        .bind(created_at)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    pub async fn exists(&self, email: &str) -> Result<bool, Error> {
        let found: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM mainnet_signups WHERE email = ? LIMIT 1")
                .bind(email)
                .fetch_optional(self.db.read())
                .await?;
        Ok(found.is_some())
    }

    pub async fn list(&self, limit: i64, offset: i64) -> Result<Vec<SignupRow>, Error> {
        let rows: Vec<SignupDbRow> = sqlx::query_as("SELECT email, created_at FROM mainnet_signups ORDER BY created_at DESC, email LIMIT ? OFFSET ?")
            .bind(limit).bind(offset).fetch_all(self.db.read()).await?;
        Ok(rows.into_iter().map(SignupRow::from).collect())
    }

    pub async fn count(&self) -> Result<i64, Error> {
        Ok(sqlx::query_scalar("SELECT COUNT(*) FROM mainnet_signups")
            .fetch_one(self.db.read())
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_a_single_email_without_rewriting_invalid_input() {
        assert_eq!(
            normalize_email("  Player+Mainnet@Example.COM  ").as_deref(),
            Some("player+mainnet@example.com")
        );
        for email in [
            "",
            "a",
            "a@",
            "@example.com",
            "a@localhost",
            "a@@example.com",
            "a b@example.com",
            "a\nb@example.com",
            "a@example.com,b@example.com",
            "a@-example.com",
            "a@example..com",
            ".a@example.com",
            "a..b@example.com",
            "a@example.com<script>",
            "a\u{200b}@example.com",
        ] {
            assert!(normalize_email(email).is_none(), "{email:?}");
        }
        assert!(normalize_email(&format!("{}@example.com", "x".repeat(65))).is_none());
        assert!(normalize_email(&format!("a@{}.com", "x".repeat(64))).is_none());
    }
}
