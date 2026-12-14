use std::sync::Arc;

use super::{NewUsernameUser, User, UserStore};
use crate::domain::Error;
use coordinator_core::RegisterPayload;

pub struct UserInfo {
    user_store: Arc<UserStore>,
}

impl UserInfo {
    pub(crate) fn auth_database(&self) -> crate::infra::db::DBConnection {
        self.user_store.auth_database()
    }

    pub async fn ping(&self) -> Result<(), Error> {
        self.user_store.ping().await.map_err(Error::from)
    }

    pub fn new(user_store: UserStore) -> Self {
        Self {
            user_store: Arc::new(user_store),
        }
    }

    pub async fn register(&self, pubkey: String, payload: RegisterPayload) -> Result<User, Error> {
        self.user_store.register_user(pubkey, payload).await
    }

    pub async fn login(&self, pubkey: String) -> Result<User, Error> {
        self.user_store.login(pubkey).await
    }

    /// Accounts created at or after `since`.
    pub async fn count_signups_since(&self, since: time::OffsetDateTime) -> Result<u64, Error> {
        self.user_store.count_signups_since(since).await
    }

    pub async fn register_username_user(&self, user: NewUsernameUser) -> Result<User, Error> {
        self.user_store.register_username_user(user).await
    }

    pub async fn update_lightning_address(
        &self,
        nostr_pubkey: &str,
        lightning_address: String,
    ) -> Result<(), Error> {
        self.user_store
            .update_lightning_address(nostr_pubkey, lightning_address)
            .await
    }

    pub async fn get_username_by_pubkey(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<String>, Error> {
        self.user_store.get_username_by_pubkey(nostr_pubkey).await
    }

    pub async fn get_display_name_by_pubkey(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<String>, Error> {
        self.user_store
            .get_display_name_by_pubkey(nostr_pubkey)
            .await
    }

    /// Sets the player's leaderboard name, or clears it with `None`. A name another account is
    /// already known by is refused, whether that account holds it as a leaderboard name or as
    /// its username: both are the one name players see.
    pub async fn set_display_name(
        &self,
        nostr_pubkey: &str,
        display_name: Option<String>,
    ) -> Result<(), Error> {
        if let Some(name) = &display_name {
            if self
                .user_store
                .display_name_taken(name, nostr_pubkey)
                .await?
            {
                return Err(Error::BadRequest(
                    "Another player already uses that name".to_string(),
                ));
            }
        }
        self.user_store
            .update_display_name(nostr_pubkey, display_name)
            .await
    }

    pub async fn get_avatar_by_pubkey(&self, nostr_pubkey: &str) -> Result<Option<String>, Error> {
        self.user_store.get_avatar_by_pubkey(nostr_pubkey).await
    }

    /// Sets the avatar shown after the player's name, or clears it with `None`. The caller
    /// checks it is one of `templates::assets::AVATARS`.
    pub async fn set_avatar(
        &self,
        nostr_pubkey: &str,
        avatar: Option<String>,
    ) -> Result<(), Error> {
        self.user_store.update_avatar(nostr_pubkey, avatar).await
    }

    pub async fn get_recovery_kit_downloaded_at(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Option<i64>, Error> {
        self.user_store
            .get_recovery_kit_downloaded_at(nostr_pubkey)
            .await
    }

    pub async fn record_recovery_kit_downloaded(
        &self,
        nostr_pubkey: &str,
        downloaded_at: i64,
    ) -> Result<(), Error> {
        self.user_store
            .record_recovery_kit_downloaded(nostr_pubkey, downloaded_at)
            .await
    }

    pub async fn add_passkey_copy(
        &self,
        nostr_pubkey: &str,
        copy: &crate::domain::users::StoredPasskeyCopy,
    ) -> Result<Vec<crate::domain::users::StoredPasskeyCopy>, Error> {
        self.user_store.add_passkey_copy(nostr_pubkey, copy).await
    }

    pub async fn get_passkey_copies(
        &self,
        nostr_pubkey: &str,
    ) -> Result<Vec<crate::domain::users::StoredPasskeyCopy>, Error> {
        self.user_store.get_passkey_copies(nostr_pubkey).await
    }

    pub async fn has_passkey(&self, nostr_pubkey: &str) -> Result<bool, Error> {
        self.user_store.has_passkey(nostr_pubkey).await
    }

    pub async fn is_recovery_key_saved(&self, nostr_pubkey: &str) -> Result<bool, Error> {
        Ok(self
            .user_store
            .get_recovery_key_saved_at(nostr_pubkey)
            .await?
            .is_some())
    }

    pub async fn mark_recovery_key_saved(
        &self,
        nostr_pubkey: &str,
        saved_at: i64,
    ) -> Result<(), Error> {
        self.user_store
            .mark_recovery_key_saved(nostr_pubkey, saved_at)
            .await
    }

    /// Passkey accounts complete sign-up in one tap, but must save their recovery key one way
    /// before their first paid entry (FCAST-26).
    pub async fn requires_recovery_key_save(&self, nostr_pubkey: &str) -> Result<bool, Error> {
        let (has_pk, saved_at) = tokio::join!(
            self.user_store.has_passkey(nostr_pubkey),
            self.user_store.get_recovery_key_saved_at(nostr_pubkey),
        );
        Ok(has_pk? && saved_at?.is_none())
    }

    pub async fn get_user_by_username(&self, username: &str) -> Result<User, Error> {
        self.user_store.get_user_by_username(username).await
    }

    pub async fn username_exists(&self, username: &str) -> Result<bool, Error> {
        self.user_store.username_exists(username).await
    }

    /// The name this account is known by, its leaderboard name else its username, and its
    /// avatar. Each is `None` when the account has none, and both for an npub with no account.
    pub async fn name_and_avatar_by_pubkey(
        &self,
        nostr_pubkey: &str,
    ) -> Result<(Option<String>, Option<String>), Error> {
        self.user_store
            .name_and_avatar_by_pubkey(nostr_pubkey)
            .await
    }

    /// Whether another account already shows as `username` through its leaderboard name. A
    /// username and a leaderboard name are one name to players, so a sign-up may not take one
    /// another account is already known by.
    pub async fn display_name_held(
        &self,
        username: &str,
        nostr_pubkey: &str,
    ) -> Result<bool, Error> {
        self.user_store
            .display_name_held(username, nostr_pubkey)
            .await
    }

    pub async fn update_password(
        &self,
        nostr_pubkey: &str,
        new_password_hash: String,
        new_encrypted_nsec: String,
    ) -> Result<(), Error> {
        self.user_store
            .update_password(nostr_pubkey, new_password_hash, new_encrypted_nsec)
            .await
    }

    pub async fn get_pubkey_by_username(&self, username: &str) -> Result<String, Error> {
        self.user_store.get_pubkey_by_username(username).await
    }

    pub async fn update_username(&self, nostr_pubkey: &str, username: String) -> Result<(), Error> {
        self.user_store
            .update_username(nostr_pubkey, username)
            .await
    }
}
