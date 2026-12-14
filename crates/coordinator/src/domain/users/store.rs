use serde::{Deserialize, Serialize};
use sqlx::{sqlite::SqliteRow, FromRow, Row};
use time::OffsetDateTime;

use coordinator_core::RegisterPayload;

use crate::{
    domain::Error,
    infra::db::{parse_required_datetime, DBConnection},
};

/// Maximum number of passkey backup copies allowed per account.
pub const MAX_PASSKEY_COPIES_PER_USER: i64 = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPasskeyCopy {
    pub v: u8,
    pub credential_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub npub: String,
    pub cipher: String,
    pub nonce: String,
    pub ciphertext: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub nostr_pubkey: String,
    pub encrypted_bitcoin_private_key: String,
    pub network: String,
    pub username: Option<String>,
    /// Never sent to clients, not even the account's owner.
    #[serde(skip_serializing)]
    pub password_hash: Option<String>,
    pub encrypted_nsec: Option<String>,
    /// LUD-16 address winnings are paid to; `None` only for accounts that
    /// predate the requirement.
    pub lightning_address: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl FromRow<'_, SqliteRow> for User {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(User {
            nostr_pubkey: row.get("nostr_pubkey"),
            encrypted_bitcoin_private_key: row.get("encrypted_bitcoin_private_key"),
            network: row.get("network"),
            username: row.get("username"),
            password_hash: row.get("password_hash"),
            encrypted_nsec: row.get("encrypted_nsec"),
            lightning_address: row.get("lightning_address"),
            created_at: parse_required_datetime(row, "created_at")?,
            updated_at: parse_required_datetime(row, "updated_at")?,
        })
    }
}

/// A username/password account as created at signup. The password hash is
/// the Argon2 hash of the client-derived auth key; the nsec is sealed
/// client-side.
pub struct NewUsernameUser {
    pub nostr_pubkey: String,
    pub username: String,
    pub password_hash: String,
    pub encrypted_nsec: String,
    pub encrypted_bitcoin_private_key: String,
    pub network: String,
    pub lightning_address: String,
}

#[derive(Debug, Clone)]
pub struct UserStore {
    db_connection: DBConnection,
}

impl UserStore {
    pub(crate) fn auth_database(&self) -> DBConnection {
        self.db_connection.clone()
    }

    pub fn new(db_connection: DBConnection) -> Self {
        Self { db_connection }
    }

    pub async fn ping(&self) -> Result<(), sqlx::Error> {
        self.db_connection.ping().await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    pub async fn register_user(
        &self,
        nostr_pubkey: String,
        user: RegisterPayload,
    ) -> Result<User, Error> {
        let user = sqlx::query_as::<_, User>(
            "INSERT INTO user (
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                lightning_address,
                created_at,
                updated_at
            ) VALUES (?, ?, ?, ?, ?, ?)
            RETURNING nostr_pubkey, encrypted_bitcoin_private_key, network, username, password_hash, encrypted_nsec, lightning_address, created_at, updated_at",
        )
        .bind(nostr_pubkey)
        .bind(user.encrypted_bitcoin_private_key)
        .bind(user.network)
        .bind(user.lightning_address)
        .bind(now)
        .bind(now)
        .fetch_one(&mut *conn)
        .await?;
        Ok(user)
    }

    pub async fn login(&self, pubkey: String) -> Result<User, Error> {
        let user = sqlx::query_as::<_, User>(
            "SELECT
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                username,
                password_hash,
                encrypted_nsec,
                lightning_address,
                created_at,
                updated_at
            FROM user
            WHERE nostr_pubkey = ?",
        )
        .bind(&pubkey)
        .fetch_optional(self.db_connection.read())
        .await?;

        user.ok_or_else(|| Error::NotFound(format!("User not found with pubkey: {}", pubkey)))
    }

    pub async fn update_user(
        &self,
        nostr_pubkey: &str,
        user: RegisterPayload,
    ) -> Result<User, Error> {
        self.update_user_owned(nostr_pubkey.to_string(), user).await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn update_user_owned(
        &self,
        nostr_pubkey: String,
        user: RegisterPayload,
    ) -> Result<User, Error> {
        let updated = sqlx::query_as::<_, User>(
            "UPDATE user
             SET encrypted_bitcoin_private_key = ?,
                 network = ?,
                 updated_at = ?
             WHERE nostr_pubkey = ?
             RETURNING nostr_pubkey, encrypted_bitcoin_private_key, network, username, password_hash, encrypted_nsec, lightning_address, created_at, updated_at",
        )
        .bind(user.encrypted_bitcoin_private_key)
        .bind(user.network)
        .bind(now)
        .bind(&nostr_pubkey)
        .fetch_optional(&mut *conn)
        .await?;
        updated
            .ok_or_else(|| Error::NotFound(format!("User not found with pubkey: {}", nostr_pubkey)))
    }

    pub async fn delete_user(&self, nostr_pubkey: &str) -> Result<(), Error> {
        self.delete_user_owned(nostr_pubkey.to_string()).await
    }

    #[sole_writer::write(db = self.db_connection, conn)]
    async fn delete_user_owned(&self, nostr_pubkey: String) -> Result<(), Error> {
        let result = sqlx::query("DELETE FROM user WHERE nostr_pubkey = ?")
            .bind(&nostr_pubkey)
            .execute(&mut *conn)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::NotFound(format!(
                "User not found with pubkey: {}",
                nostr_pubkey
            )));
        }
        Ok(())
    }

    pub async fn get_all_users(&self) -> Result<Vec<User>, Error> {
        let users = sqlx::query_as::<_, User>(
            r#"SELECT
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                username,
                password_hash,
                encrypted_nsec,
                lightning_address,
                created_at,
                updated_at
            FROM user
            ORDER BY created_at DESC"#,
        )
        .fetch_all(self.db_connection.read())
        .await?;

        Ok(users)
    }

    pub async fn get_user_count(&self) -> Result<i64, Error> {
        let result: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user")
            .fetch_one(self.db_connection.read())
            .await?;

        Ok(result)
    }

    /// Accounts created at or after `since`. The sign-up proof of work grows harder with it.
    pub async fn count_signups_since(&self, since: OffsetDateTime) -> Result<u64, Error> {
        // julianday reads both the RFC 3339 timestamps rows are written with and SQLite's own.
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user WHERE julianday(created_at) >= julianday(?)",
        )
        .bind(since)
        .fetch_one(self.db_connection.read())
        .await?;
        Ok(u64::try_from(count).unwrap_or_default())
    }

    pub async fn get_username_by_pubkey(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<String>, Error> {
        let username: Option<String> =
            sqlx::query_scalar("SELECT username FROM user WHERE nostr_pubkey = ?")
                .bind(nostr_pubkey)
                .fetch_optional(self.db_connection.read())
                .await?
                .flatten();

        Ok(username)
    }

    /// The name the player shows on leaderboards, if they chose one.
    pub async fn get_display_name_by_pubkey(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<String>, Error> {
        let name: Option<String> =
            sqlx::query_scalar("SELECT display_name FROM user WHERE nostr_pubkey = ?")
                .bind(nostr_pubkey)
                .fetch_optional(self.db_connection.read())
                .await?
                .flatten();
        Ok(name)
    }

    /// Whether another account already shows `display_name`, ignoring case.
    /// Whether another account is already known by `name`, as either its leaderboard name or
    /// its username.
    ///
    /// Both columns feed the one name players see (`lookup_player_names`,
    /// `Leaderboards::player_names`), so they are one uniqueness domain. Checking only
    /// `display_name` would let an account take another's username as its leaderboard name and
    /// appear as them, and would then hold that name against its owner, since the leaderboard
    /// name index is unique. The comparison is case-insensitive in both columns, so `Alice`
    /// cannot stand in for `alice`.
    pub async fn display_name_taken(
        &self,
        display_name: &str,
        nostr_pubkey: &str,
    ) -> Result<bool, Error> {
        let taken: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user
             WHERE (display_name = ? COLLATE NOCASE OR username = ? COLLATE NOCASE)
               AND nostr_pubkey != ?)",
        )
        .bind(display_name)
        .bind(display_name)
        .bind(nostr_pubkey)
        .fetch_one(self.db_connection.read())
        .await?;
        Ok(taken == 1)
    }

    /// Sets or, with `None`, clears the name the player shows on leaderboards.
    pub async fn update_display_name(
        &self,
        nostr_pubkey: &str,
        display_name: Option<String>,
    ) -> Result<(), Error> {
        self.update_display_name_owned(nostr_pubkey.to_string(), display_name)
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn update_display_name_owned(
        &self,
        nostr_pubkey: String,
        display_name: Option<String>,
    ) -> Result<(), Error> {
        if let Some(ref name) = display_name {
            let taken: i64 = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM user
                 WHERE (display_name = ? COLLATE NOCASE OR username = ? COLLATE NOCASE)
                   AND nostr_pubkey != ?)",
            )
            .bind(name)
            .bind(name)
            .bind(&nostr_pubkey)
            .fetch_one(&mut *conn)
            .await?;
            if taken == 1 {
                return Err(Error::BadRequest(
                    "Another player already uses that name".to_string(),
                ));
            }
        }
        let updated = sqlx::query(
            "UPDATE user
            SET display_name = ?,
                updated_at = ?
            WHERE nostr_pubkey = ?",
        )
        .bind(display_name)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(Error::NotFound("User not found".to_string()));
        }
        Ok(())
    }

    /// The avatar shown after the player's name, if they picked one.
    pub async fn get_avatar_by_pubkey(&self, nostr_pubkey: &str) -> Result<Option<String>, Error> {
        let avatar: Option<String> =
            sqlx::query_scalar("SELECT avatar FROM user WHERE nostr_pubkey = ?")
                .bind(nostr_pubkey)
                .fetch_optional(self.db_connection.read())
                .await?
                .flatten();
        Ok(avatar)
    }

    /// Sets or, with `None`, clears the avatar shown after the player's name.
    pub async fn update_avatar(
        &self,
        nostr_pubkey: &str,
        avatar: Option<String>,
    ) -> Result<(), Error> {
        self.update_avatar_owned(nostr_pubkey.to_string(), avatar)
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn update_avatar_owned(
        &self,
        nostr_pubkey: String,
        avatar: Option<String>,
    ) -> Result<(), Error> {
        let updated = sqlx::query(
            "UPDATE user
            SET avatar = ?,
                updated_at = ?
            WHERE nostr_pubkey = ?",
        )
        .bind(avatar)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(Error::NotFound("User not found".to_string()));
        }
        Ok(())
    }

    pub async fn get_recovery_kit_downloaded_at(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<i64>, Error> {
        let downloaded_at: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT recovery_kit_downloaded_at FROM user WHERE nostr_pubkey = ?",
        )
        .bind(nostr_pubkey)
        .fetch_optional(self.db_connection.read())
        .await?;
        Ok(downloaded_at.flatten())
    }

    pub async fn record_recovery_kit_downloaded(
        &self,
        nostr_pubkey: &str,
        downloaded_at: i64,
    ) -> Result<(), Error> {
        self.record_recovery_kit_downloaded_owned(nostr_pubkey.to_string(), downloaded_at)
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn record_recovery_kit_downloaded_owned(
        &self,
        nostr_pubkey: String,
        downloaded_at: i64,
    ) -> Result<(), Error> {
        sqlx::query(
            "UPDATE user
            SET recovery_kit_downloaded_at = MAX(COALESCE(recovery_kit_downloaded_at, 0), ?),
                updated_at = ?
            WHERE nostr_pubkey = ?",
        )
        .bind(downloaded_at)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    pub async fn add_passkey_copy(
        &self,
        nostr_pubkey: &str,
        copy: &StoredPasskeyCopy,
    ) -> Result<Vec<StoredPasskeyCopy>, Error> {
        self.add_passkey_copy_owned(nostr_pubkey.to_string(), copy.clone())
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn add_passkey_copy_owned(
        &self,
        nostr_pubkey: String,
        copy: StoredPasskeyCopy,
    ) -> Result<Vec<StoredPasskeyCopy>, Error> {
        let user_exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM user WHERE nostr_pubkey = ?)")
                .bind(&nostr_pubkey)
                .fetch_one(&mut *conn)
                .await?;
        if user_exists == 0 {
            return Err(Error::NotFound("User not found".to_string()));
        }
        let credential_exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user_passkeys WHERE nostr_pubkey = ? AND credential_id = ?)",
        )
        .bind(&nostr_pubkey)
        .bind(&copy.credential_id)
        .fetch_one(&mut *conn)
        .await?;
        if credential_exists == 0 {
            let count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM user_passkeys WHERE nostr_pubkey = ?")
                    .bind(&nostr_pubkey)
                    .fetch_one(&mut *conn)
                    .await?;
            if count >= MAX_PASSKEY_COPIES_PER_USER {
                return Err(Error::BadRequest(format!(
                    "Account may store at most {MAX_PASSKEY_COPIES_PER_USER} passkeys"
                )));
            }
        }
        let sealed_json = serde_json::to_string(&copy)?;
        sqlx::query(
            "INSERT INTO user_passkeys (nostr_pubkey, credential_id, sealed_nsec, label, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(nostr_pubkey, credential_id) DO UPDATE SET
                sealed_nsec = excluded.sealed_nsec,
                label = excluded.label",
        )
        .bind(&nostr_pubkey)
        .bind(&copy.credential_id)
        .bind(&sealed_json)
        .bind(&copy.label)
        .bind(now.unix_timestamp())
        .execute(&mut *conn)
        .await?;

        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT sealed_nsec FROM user_passkeys
             WHERE nostr_pubkey = ?
             ORDER BY created_at ASC, credential_id ASC",
        )
        .bind(&nostr_pubkey)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|raw| serde_json::from_str::<StoredPasskeyCopy>(&raw).map_err(Error::from))
            .collect()
    }

    pub async fn get_passkey_copies(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Vec<StoredPasskeyCopy>, Error> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT sealed_nsec FROM user_passkeys
             WHERE nostr_pubkey = ?
             ORDER BY created_at ASC, credential_id ASC",
        )
        .bind(nostr_pubkey)
        .fetch_all(self.db_connection.read())
        .await?;
        rows.into_iter()
            .map(|raw| serde_json::from_str::<StoredPasskeyCopy>(&raw).map_err(Error::from))
            .collect()
    }

    pub async fn has_passkey(&self, nostr_pubkey: &str) -> Result<bool, Error> {
        let exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM user_passkeys WHERE nostr_pubkey = ?)")
                .bind(nostr_pubkey)
                .fetch_one(self.db_connection.read())
                .await?;
        Ok(exists == 1)
    }

    pub async fn get_recovery_key_saved_at(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<i64>, Error> {
        let saved_at: Option<Option<i64>> =
            sqlx::query_scalar("SELECT recovery_key_saved_at FROM user WHERE nostr_pubkey = ?")
                .bind(nostr_pubkey)
                .fetch_optional(self.db_connection.read())
                .await?;
        Ok(saved_at.flatten())
    }

    pub async fn mark_recovery_key_saved(
        &self,
        nostr_pubkey: &str,
        saved_at: i64,
    ) -> Result<(), Error> {
        self.mark_recovery_key_saved_owned(nostr_pubkey.to_string(), saved_at)
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn mark_recovery_key_saved_owned(
        &self,
        nostr_pubkey: String,
        saved_at: i64,
    ) -> Result<(), Error> {
        let updated = sqlx::query(
            "UPDATE user
             SET recovery_key_saved_at = COALESCE(recovery_key_saved_at, ?),
                 updated_at = ?
             WHERE nostr_pubkey = ?",
        )
        .bind(saved_at)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(Error::NotFound("User not found".to_string()));
        }
        Ok(())
    }

    pub async fn user_exists(&self, nostr_pubkey: &str) -> Result<bool, Error> {
        let result: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM user WHERE nostr_pubkey = ?)")
                .bind(nostr_pubkey)
                .fetch_one(self.db_connection.read())
                .await?;

        Ok(result == 1)
    }

    pub async fn get_users_by_network(&self, network: &str) -> Result<Vec<User>, Error> {
        let users = sqlx::query_as::<_, User>(
            r#"SELECT
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                username,
                password_hash,
                encrypted_nsec,
                lightning_address,
                created_at,
                updated_at
            FROM user
            WHERE network = ?1
            ORDER BY created_at DESC"#,
        )
        .bind(network)
        .fetch_all(self.db_connection.read())
        .await?;

        Ok(users)
    }

    pub async fn get_recent_users(&self, limit: i64) -> Result<Vec<User>, Error> {
        let users = sqlx::query_as::<_, User>(
            r#"SELECT
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                username,
                password_hash,
                encrypted_nsec,
                lightning_address,
                created_at,
                updated_at
            FROM user
            ORDER BY created_at DESC
            LIMIT ?1"#,
        )
        .bind(limit)
        .fetch_all(self.db_connection.read())
        .await?;

        Ok(users)
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    pub async fn register_username_user(&self, user: NewUsernameUser) -> Result<User, Error> {
        let NewUsernameUser {
            nostr_pubkey,
            username,
            password_hash,
            encrypted_nsec,
            encrypted_bitcoin_private_key,
            network,
            lightning_address,
        } = user;

        let taken: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user
             WHERE (username = ? COLLATE NOCASE OR display_name = ? COLLATE NOCASE)
               AND nostr_pubkey != ?)",
        )
        .bind(&username)
        .bind(&username)
        .bind(&nostr_pubkey)
        .fetch_one(&mut *conn)
        .await?;
        if taken == 1 {
            return Err(Error::BadRequest("Username is already taken".to_string()));
        }

        let user = sqlx::query_as::<_, User>(
            "INSERT INTO user (
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                username,
                password_hash,
                encrypted_nsec,
                lightning_address,
                created_at,
                updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            RETURNING nostr_pubkey, encrypted_bitcoin_private_key, network, username, password_hash, encrypted_nsec, lightning_address, created_at, updated_at",
        )
        .bind(nostr_pubkey)
        .bind(encrypted_bitcoin_private_key)
        .bind(network)
        .bind(username)
        .bind(password_hash)
        .bind(encrypted_nsec)
        .bind(lightning_address)
        .bind(now)
        .bind(now)
        .fetch_one(&mut *conn)
        .await?;

        Ok(user)
    }

    pub async fn get_user_by_username(&self, username: &str) -> Result<User, Error> {
        let user = sqlx::query_as::<_, User>(
            "SELECT
                nostr_pubkey,
                encrypted_bitcoin_private_key,
                network,
                username,
                password_hash,
                encrypted_nsec,
                lightning_address,
                created_at,
                updated_at
            FROM user
            WHERE username = ? COLLATE NOCASE",
        )
        .bind(username)
        .fetch_optional(self.db_connection.read())
        .await?;

        user.ok_or_else(|| Error::NotFound(format!("User not found with username: {}", username)))
    }

    pub async fn username_exists(&self, username: &str) -> Result<bool, Error> {
        let result: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user WHERE username = ? COLLATE NOCASE)",
        )
        .bind(username)
        .fetch_one(self.db_connection.read())
        .await?;

        Ok(result == 1)
    }

    /// The name this account is known by, its leaderboard name else its username, and the
    /// avatar shown after it. Each is `None` when the account has none, and both for an npub
    /// with no account.
    ///
    /// All three columns in one statement, rather than a lookup each: with no leaderboard name
    /// set, which is every account until a player picks one, asking separately costs more round
    /// trips for the same answer. The SQL stays a literal, so there is no dynamic statement to
    /// audit; a caller resolving many keys calls this once per key, bounded by
    /// `MAX_NAME_LOOKUPS`.
    pub async fn name_and_avatar_by_pubkey(
        &self,
        nostr_pubkey: &str,
    ) -> Result<(Option<String>, Option<String>), Error> {
        let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT display_name, username, avatar FROM user WHERE nostr_pubkey = ?",
        )
        .bind(nostr_pubkey)
        .fetch_optional(self.db_connection.read())
        .await?;
        Ok(match row {
            Some((display_name, username, avatar)) => (display_name.or(username), avatar),
            None => (None, None),
        })
    }

    /// Whether another account already shows as `username` through its leaderboard name. The
    /// mirror of [`Self::display_name_taken`]: one name, one uniqueness domain, so a sign-up
    /// cannot take a name another player is already known by.
    pub async fn display_name_held(
        &self,
        username: &str,
        nostr_pubkey: &str,
    ) -> Result<bool, Error> {
        let held: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user
             WHERE (display_name = ? COLLATE NOCASE OR username = ? COLLATE NOCASE)
               AND nostr_pubkey != ?)",
        )
        .bind(username)
        .bind(username)
        .bind(nostr_pubkey)
        .fetch_one(self.db_connection.read())
        .await?;

        Ok(held == 1)
    }

    pub async fn update_password(
        &self,
        nostr_pubkey: &str,
        new_password_hash: String,
        new_encrypted_nsec: String,
    ) -> Result<(), Error> {
        self.update_password_owned(
            nostr_pubkey.to_string(),
            new_password_hash,
            new_encrypted_nsec,
        )
        .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn update_password_owned(
        &self,
        nostr_pubkey: String,
        new_password_hash: String,
        new_encrypted_nsec: String,
    ) -> Result<(), Error> {
        let rows_affected = sqlx::query(
            "UPDATE user
             SET password_hash = ?,
                 encrypted_nsec = ?,
                 updated_at = ?
             WHERE nostr_pubkey = ?",
        )
        .bind(new_password_hash)
        .bind(new_encrypted_nsec)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?
        .rows_affected();

        if rows_affected == 0 {
            return Err(Error::NotFound(format!(
                "User not found with pubkey: {}",
                nostr_pubkey
            )));
        }

        Ok(())
    }

    pub async fn update_lightning_address(
        &self,
        nostr_pubkey: &str,
        lightning_address: String,
    ) -> Result<(), Error> {
        self.update_lightning_address_owned(nostr_pubkey.to_string(), lightning_address)
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn update_lightning_address_owned(
        &self,
        nostr_pubkey: String,
        lightning_address: String,
    ) -> Result<(), Error> {
        let updated = sqlx::query(
            "UPDATE user
            SET lightning_address = ?,
                updated_at = ?
            WHERE nostr_pubkey = ?",
        )
        .bind(lightning_address)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(Error::NotFound("User not found".to_string()));
        }
        Ok(())
    }

    pub async fn get_pubkey_by_username(&self, username: &str) -> Result<String, Error> {
        let pubkey: Option<String> =
            sqlx::query_scalar("SELECT nostr_pubkey FROM user WHERE username = ? COLLATE NOCASE")
                .bind(username)
                .fetch_optional(self.db_connection.read())
                .await?;

        pubkey.ok_or_else(|| Error::NotFound(format!("User not found with username: {}", username)))
    }

    pub async fn update_username(&self, nostr_pubkey: &str, username: String) -> Result<(), Error> {
        self.update_username_owned(nostr_pubkey.to_string(), username)
            .await
    }

    #[sole_writer::write(db = self.db_connection, conn, now)]
    async fn update_username_owned(
        &self,
        nostr_pubkey: String,
        username: String,
    ) -> Result<(), Error> {
        let taken: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM user
             WHERE (username = ? COLLATE NOCASE OR display_name = ? COLLATE NOCASE)
               AND nostr_pubkey != ?)",
        )
        .bind(&username)
        .bind(&username)
        .bind(&nostr_pubkey)
        .fetch_one(&mut *conn)
        .await?;
        if taken == 1 {
            return Err(Error::BadRequest("Username is already taken".to_string()));
        }
        let rows_affected = sqlx::query(
            "UPDATE user
             SET username = ?,
                 updated_at = ?
             WHERE nostr_pubkey = ?",
        )
        .bind(username)
        .bind(now)
        .bind(&nostr_pubkey)
        .execute(&mut *conn)
        .await?
        .rows_affected();

        if rows_affected == 0 {
            return Err(Error::NotFound(format!(
                "User not found with pubkey: {}",
                nostr_pubkey
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::infra::db::{DatabasePoolConfig, DatabaseType};

    async fn create_store() -> (TempDir, UserStore) {
        let dir = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            dir.path().to_str().unwrap(),
            "users",
            DatabasePoolConfig::testing(),
            DatabaseType::Users,
        )
        .await
        .unwrap();
        (dir, UserStore::new(db))
    }

    #[tokio::test]
    async fn test_user_registration_and_login() {
        let (_dir, store) = create_store().await;

        let register_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "encrypted_key_123".to_string(),
            network: "testnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };

        let user = store
            .register_user("test_pubkey".to_string(), register_payload.clone())
            .await
            .unwrap();

        assert_eq!(user.nostr_pubkey, "test_pubkey");
        assert_eq!(user.encrypted_bitcoin_private_key, "encrypted_key_123");
        assert_eq!(user.network, "testnet");

        let logged_in_user = store.login("test_pubkey".to_string()).await.unwrap();
        assert_eq!(logged_in_user.nostr_pubkey, user.nostr_pubkey);
        assert_eq!(
            logged_in_user.encrypted_bitcoin_private_key,
            user.encrypted_bitcoin_private_key
        );

        let result = store.login("non_existent".to_string()).await;
        assert!(matches!(result, Err(Error::NotFound(_))));
    }

    #[tokio::test]
    async fn test_user_exists() {
        let (_dir, store) = create_store().await;

        let register_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "encrypted_key_123".to_string(),
            network: "testnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };

        assert!(!store.user_exists("test_pubkey").await.unwrap());

        store
            .register_user("test_pubkey".to_string(), register_payload)
            .await
            .unwrap();

        assert!(store.user_exists("test_pubkey").await.unwrap());
    }

    #[tokio::test]
    async fn test_user_update() {
        let (_dir, store) = create_store().await;

        let register_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "encrypted_key_123".to_string(),
            network: "testnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };

        store
            .register_user("test_pubkey".to_string(), register_payload)
            .await
            .unwrap();

        let update_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "new_encrypted_key_456".to_string(),
            network: "mainnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };

        let updated_user = store
            .update_user("test_pubkey", update_payload)
            .await
            .unwrap();
        assert_eq!(
            updated_user.encrypted_bitcoin_private_key,
            "new_encrypted_key_456"
        );
        assert_eq!(updated_user.network, "mainnet");
    }

    #[tokio::test]
    async fn test_get_all_users() {
        let (_dir, store) = create_store().await;

        for i in 0..3 {
            let payload = RegisterPayload {
                encrypted_bitcoin_private_key: format!("key_{}", i),
                network: "testnet".to_string(),
                lightning_address: "tester@mock-wallet.dev".to_string(),
                display_name: None,
            };
            store
                .register_user(format!("pubkey_{}", i), payload)
                .await
                .unwrap();
        }

        let users = store.get_all_users().await.unwrap();
        assert_eq!(users.len(), 3);

        let count = store.get_user_count().await.unwrap();
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn test_get_users_by_network() {
        let (_dir, store) = create_store().await;

        let testnet_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "testnet_key".to_string(),
            network: "testnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };
        let mainnet_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "mainnet_key".to_string(),
            network: "mainnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };

        store
            .register_user("testnet_user".to_string(), testnet_payload)
            .await
            .unwrap();
        store
            .register_user("mainnet_user".to_string(), mainnet_payload)
            .await
            .unwrap();

        let testnet_users = store.get_users_by_network("testnet").await.unwrap();
        let mainnet_users = store.get_users_by_network("mainnet").await.unwrap();

        assert_eq!(testnet_users.len(), 1);
        assert_eq!(mainnet_users.len(), 1);
        assert_eq!(testnet_users[0].network, "testnet");
        assert_eq!(mainnet_users[0].network, "mainnet");
    }

    #[tokio::test]
    async fn test_get_recent_users() {
        let (_dir, store) = create_store().await;

        for i in 0..5 {
            let payload = RegisterPayload {
                encrypted_bitcoin_private_key: format!("key_{}", i),
                network: "testnet".to_string(),
                lightning_address: "tester@mock-wallet.dev".to_string(),
                display_name: None,
            };
            store
                .register_user(format!("pubkey_{}", i), payload)
                .await
                .unwrap();
        }

        let recent_users = store.get_recent_users(3).await.unwrap();
        assert_eq!(recent_users.len(), 3);
    }

    #[tokio::test]
    async fn signups_are_counted_from_a_time_on() {
        let (_dir, store) = create_store().await;
        for i in 0..3 {
            let payload = RegisterPayload {
                encrypted_bitcoin_private_key: format!("key_{}", i),
                network: "testnet".to_string(),
                lightning_address: "tester@mock-wallet.dev".to_string(),
                display_name: None,
            };
            store
                .register_user(format!("pubkey_{}", i), payload)
                .await
                .unwrap();
        }
        let now = OffsetDateTime::now_utc();
        store
            .db_connection
            .execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query("UPDATE user SET created_at = ? WHERE nostr_pubkey = 'pubkey_0'")
                        .bind(now - time::Duration::hours(2))
                        .execute(&mut *conn)
                        .await?;
                    // A row stamped by SQLite's own CURRENT_TIMESTAMP counts too.
                    sqlx::query(
                        "INSERT INTO user (nostr_pubkey, encrypted_bitcoin_private_key, network)
                         VALUES ('sqlite_default', 'key_default', 'testnet')",
                    )
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();

        let hour_ago = now - time::Duration::hours(1);
        assert_eq!(store.count_signups_since(hour_ago).await.unwrap(), 3);
        assert_eq!(
            store
                .count_signups_since(now - time::Duration::hours(3))
                .await
                .unwrap(),
            4
        );
        assert_eq!(
            store
                .count_signups_since(now + time::Duration::minutes(1))
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn test_delete_user() {
        let (_dir, store) = create_store().await;

        let register_payload = RegisterPayload {
            encrypted_bitcoin_private_key: "encrypted_key_123".to_string(),
            network: "testnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };

        store
            .register_user("test_pubkey".to_string(), register_payload)
            .await
            .unwrap();

        assert!(store.user_exists("test_pubkey").await.unwrap());

        store.delete_user("test_pubkey").await.unwrap();

        assert!(!store.user_exists("test_pubkey").await.unwrap());
        let result = store.login("test_pubkey".to_string()).await;
        assert!(matches!(result, Err(Error::NotFound(_))));
    }

    #[tokio::test]
    async fn test_ping() {
        let (_dir, store) = create_store().await;

        store.ping().await.unwrap();
    }

    #[tokio::test]
    async fn chat_reads_a_players_name_and_avatar_together() {
        let (_dir, store) = create_store().await;
        let payload = RegisterPayload {
            encrypted_bitcoin_private_key: "encrypted_key_123".to_string(),
            network: "testnet".to_string(),
            lightning_address: "tester@mock-wallet.dev".to_string(),
            display_name: None,
        };
        store
            .register_user("npub_named".to_string(), payload)
            .await
            .unwrap();
        store
            .update_display_name("npub_named", Some("Lake Effect".into()))
            .await
            .unwrap();
        let named = || store.name_and_avatar_by_pubkey("npub_named");

        assert_eq!(named().await.unwrap(), (Some("Lake Effect".into()), None));
        store
            .update_avatar("npub_named", Some("ccef-cc-snow".into()))
            .await
            .unwrap();
        assert_eq!(
            named().await.unwrap(),
            (Some("Lake Effect".into()), Some("ccef-cc-snow".into()))
        );
        assert_eq!(
            store
                .name_and_avatar_by_pubkey("npub_unknown")
                .await
                .unwrap(),
            (None, None)
        );
    }
}
