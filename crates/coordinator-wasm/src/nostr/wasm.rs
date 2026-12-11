use super::{core::NostrClientCore, stretch, LoginKeys, NostrError, SignerType};
use ::nostr::{JsonUtil, ToBech32};
use serde::Serialize;
use wasm_bindgen::prelude::*;
use zeroize::{Zeroize, Zeroizing};

#[wasm_bindgen]
#[derive(Default)]
pub struct NostrClientWrapper {
    inner: NostrClientCore,
}

#[wasm_bindgen]
impl NostrClientWrapper {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn core(&self) -> &NostrClientCore {
        &self.inner
    }

    #[wasm_bindgen(js_name = "isSignerReady")]
    pub fn is_signer_ready(&self) -> bool {
        self.inner.signer.is_some()
    }

    /// Use the NIP-07 extension, a recovery `nsec`, or (with neither) a new key.
    pub fn initialize(
        &mut self,
        signer_type: SignerType,
        private_key: Option<String>,
    ) -> Result<(), JsValue> {
        Ok(self
            .inner
            .initialize(signer_type, private_key.map(Zeroizing::new))?)
    }

    /// Unlock the password-sealed key returned by username login.
    #[wasm_bindgen(js_name = "unlockWithLogin")]
    pub fn unlock_with_login(
        &mut self,
        login: &LoginCredentials,
        sealed_key: &str,
    ) -> Result<(), JsValue> {
        Ok(self.inner.unlock(&login.inner, sealed_key)?)
    }

    /// Seal the local key for password login.
    #[wasm_bindgen(js_name = "sealForLogin")]
    pub fn seal_for_login(&self, login: &LoginCredentials) -> Result<String, JsValue> {
        Ok(self.inner.seal(&login.inner)?)
    }

    /// The local key as `nsec`, for the one-time recovery-key display.
    #[wasm_bindgen(js_name = "recoveryKey")]
    pub fn recovery_key(&self) -> Result<String, JsValue> {
        Ok(self.inner.nsec()?.to_string())
    }

    #[wasm_bindgen(js_name = "getPublicKey")]
    pub async fn get_public_key(&self) -> Result<String, JsValue> {
        let public_key = self.inner.public_key().await?;
        Ok(public_key
            .to_bech32()
            .unwrap_or_else(|never| match never {}))
    }

    /// The signer's public key as 64 hex digits, the form relay filters and signed
    /// events carry. `getPublicKey` returns the `npub` that pages show.
    #[wasm_bindgen(js_name = "getPublicKeyHex")]
    pub async fn get_public_key_hex(&self) -> Result<String, JsValue> {
        Ok(self.inner.public_key().await?.to_hex())
    }

    /// NIP-98 header. Pass the exact request body string (or null) that will be sent.
    #[wasm_bindgen(js_name = "getAuthHeader")]
    pub async fn get_auth_header(
        &self,
        url: &str,
        method: &str,
        body: Option<String>,
    ) -> Result<String, JsValue> {
        Ok(self
            .inner
            .auth_header(method, url, body.as_deref().map(str::as_bytes))
            .await?)
    }

    /// Signed event JSON answering a password-reset challenge.
    #[wasm_bindgen(js_name = "signChallenge")]
    pub async fn sign_challenge(&self, challenge: &str) -> Result<String, JsValue> {
        Ok(self.inner.sign_challenge(challenge).await?.as_json())
    }

    /// Signed event JSON for one watch-party chat message in `room`. The page
    /// publishes it to the chat relay; this client opens no connection.
    #[wasm_bindgen(js_name = "signChatMessage")]
    pub async fn sign_chat_message(&self, room: &str, message: &str) -> Result<String, JsValue> {
        Ok(self
            .inner
            .chat_message_event(room, message)
            .await?
            .as_json())
    }

    /// Signed event JSON that signs the player in to another app (the Satchel wallet) by a
    /// form POST to its handoff `url`, suggesting `name` as the username of a new account.
    #[wasm_bindgen(js_name = "signHandoff")]
    pub async fn sign_handoff(&self, url: &str, name: Option<String>) -> Result<String, JsValue> {
        Ok(self
            .inner
            .handoff_event(url, name.as_deref())
            .await?
            .as_json())
    }
}

/// Keys derived from a username and password; the vault key never leaves WASM.
#[wasm_bindgen]
pub struct LoginCredentials {
    inner: LoginKeys,
}

#[wasm_bindgen]
impl LoginCredentials {
    /// Slow on purpose (scrypt, ~1-2 s), and blocks the thread it runs on.
    /// Pages stretch the password in a worker and call `fromStretched`.
    pub fn derive(username: &str, password: &str) -> Result<LoginCredentials, JsValue> {
        let inner = LoginKeys::derive(username, password).map_err(NostrError::from)?;
        Ok(Self { inner })
    }

    /// The credentials from `stretchLoginPassword`'s 32 bytes, which are
    /// zeroed in place: the caller's array holds nothing afterwards.
    #[wasm_bindgen(js_name = "fromStretched")]
    pub fn from_stretched(stretched: &mut [u8]) -> Result<LoginCredentials, JsValue> {
        let mut bytes = Zeroizing::new([0u8; 32]);
        let result = if stretched.len() == 32 {
            bytes.copy_from_slice(stretched);
            Ok(Self {
                inner: LoginKeys::from_stretched(&*bytes),
            })
        } else {
            Err(JsValue::from_str("stretched login key must be 32 bytes"))
        };
        stretched.zeroize();
        result
    }

    /// Credential sent to the server in place of the password.
    #[wasm_bindgen(getter, js_name = "authKey")]
    pub fn auth_key(&self) -> String {
        self.inner.auth_key_hex()
    }
}

/// One watch-party chat message from the relay's event JSON, as
/// `{ id, pubkey, npub, created_at, content }`. It throws when the signature,
/// the kind or the room does not hold, so the page never shows a message the
/// named player did not sign, and never shows one from another room.
#[wasm_bindgen(js_name = "readChatMessage")]
pub fn read_chat_message(json: &str, room: &str) -> Result<JsValue, JsValue> {
    let message = super::read_chat_message(json, room)?;
    // JSON-compatible, so `created_at` arrives as a number and not a BigInt.
    message
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

/// The name in a kind 0 profile event for `pubkey`, or null when the profile
/// carries none. It throws when the event's signature, kind or author does not
/// hold, so a relay cannot name a Nostr-extension sign-up after somebody else.
#[wasm_bindgen(js_name = "readProfileName")]
pub fn read_profile_name(json: &str, pubkey: &str) -> Result<Option<String>, JsValue> {
    Ok(super::read_profile_name(json, pubkey)?)
}

/// The `wss://` relays in a signed NIP-65 relay list (kind 10002) for `pubkey`.
#[wasm_bindgen(js_name = "readNip65Relays")]
pub fn read_nip65_relays(json: &str, pubkey: &str) -> Result<JsValue, JsValue> {
    let relays = super::read_nip65_relays(json, pubkey)?;
    relays
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

/// The chat message kind, so the page's relay subscription asks for the kind
/// `readChatMessage` accepts and the two cannot drift apart.
#[wasm_bindgen(js_name = "chatMessageKind")]
pub fn chat_message_kind() -> u16 {
    super::CHAT_MESSAGE_KIND
}

/// Longest chat message the watch party sends, in characters, so the page counts
/// down to the same limit the signer enforces.
#[wasm_bindgen(js_name = "maxChatMessageChars")]
pub fn max_chat_message_chars() -> usize {
    super::MAX_CHAT_MESSAGE_CHARS
}

/// scrypt(password) salted with the username, for `LoginCredentials.fromStretched`.
/// The log-in worker runs this so the page stays responsive; its output
/// unlocks the account as the password does, so zero it once passed on.
#[wasm_bindgen(js_name = "stretchLoginPassword")]
pub fn stretch_login_password(username: &str, password: &str) -> Result<Vec<u8>, JsValue> {
    let stretched = stretch(username, password).map_err(NostrError::from)?;
    Ok(stretched.to_vec())
}

/// Check backup passphrase strength (minimum length, common-password list, forbidden terms).
/// Returns `null` when acceptable or an error message string when weak.
#[wasm_bindgen(js_name = "checkBackupPassphrase")]
pub fn check_backup_passphrase(passphrase: &str, username: Option<String>) -> Option<String> {
    let mut terms: Vec<&str> = Vec::new();
    if let Some(ref u) = username {
        if !u.trim().is_empty() {
            terms.push(u.as_str());
        }
    }
    coordinator_recover::drive_backup::validate_passphrase(passphrase, &terms).err()
}

/// Stretch a backup passphrase under `salt` and explicit scrypt parameters.
/// Called by the log-in Web Worker so the page stays responsive while keeping `nsec` out of the
/// worker.
#[wasm_bindgen(js_name = "stretchDrivePassphrase")]
pub fn stretch_drive_passphrase(
    passphrase: &str,
    salt: &[u8],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<Vec<u8>, JsValue> {
    let stretched =
        coordinator_recover::drive_backup::stretch_passphrase(passphrase, salt, log_n, r, p)
            .map_err(|e| JsValue::from_str(&e))?;
    Ok(stretched.to_vec())
}

/// Seal a recovery key (`nsec`) with an already-stretched 32-byte key from `stretchDrivePassphrase`.
#[wasm_bindgen(js_name = "sealDriveBackupWithKey")]
#[allow(clippy::too_many_arguments)]
pub fn seal_drive_backup_with_key(
    nsec: &str,
    stretched_key: &[u8],
    salt: &[u8],
    nonce: &[u8],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<String, JsValue> {
    use zeroize::Zeroizing;
    let key: Zeroizing<[u8; 32]> = Zeroizing::new(
        stretched_key
            .try_into()
            .map_err(|_| JsValue::from_str("stretched key must be 32 bytes"))?,
    );
    let salt_arr: [u8; 32] = salt
        .try_into()
        .map_err(|_| JsValue::from_str("salt must be 32 bytes"))?;
    let nonce_arr: [u8; 24] = nonce
        .try_into()
        .map_err(|_| JsValue::from_str("nonce must be 24 bytes"))?;
    let file = coordinator_recover::drive_backup::seal_with_stretched_key(
        nsec, &key, salt_arr, nonce_arr, log_n, r, p,
    )
    .map_err(|e| JsValue::from_str(&e))?;
    serde_json::to_string_pretty(&file).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Seal a recovery key (`nsec`) with a backup passphrase under a fresh random salt and nonce
/// for visible Google Drive storage (`5day4cast recovery key (encrypted).json`).
#[wasm_bindgen(js_name = "sealDriveBackup")]
pub fn seal_drive_backup(
    nsec: &str,
    passphrase: &str,
    username: Option<String>,
) -> Result<String, JsValue> {
    use rand::RngCore;
    let mut salt = [0u8; 32];
    let mut nonce = [0u8; 24];
    rand::rng().fill_bytes(&mut salt);
    rand::rng().fill_bytes(&mut nonce);
    let mut terms: Vec<&str> = Vec::new();
    if let Some(ref u) = username {
        if !u.trim().is_empty() {
            terms.push(u.as_str());
        }
    }
    let file = coordinator_recover::drive_backup::seal(nsec, passphrase, &terms, salt, nonce)
        .map_err(|e| JsValue::from_str(&e))?;
    serde_json::to_string_pretty(&file).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Build a salted local verifier JSON string from an already-stretched 32-byte key.
#[wasm_bindgen(js_name = "makePassphraseVerifierWithKey")]
pub fn make_passphrase_verifier_with_key(
    stretched_key: &[u8],
    salt: &[u8],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<String, JsValue> {
    use zeroize::Zeroizing;
    let key: Zeroizing<[u8; 32]> = Zeroizing::new(
        stretched_key
            .try_into()
            .map_err(|_| JsValue::from_str("stretched key must be 32 bytes"))?,
    );
    let salt_arr: [u8; 32] = salt
        .try_into()
        .map_err(|_| JsValue::from_str("salt must be 32 bytes"))?;
    let verifier = coordinator_recover::drive_backup::make_verifier_from_stretched(
        &key, salt_arr, log_n, r, p,
    );
    serde_json::to_string(&verifier).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Build a salted local verifier JSON string for periodic backup passphrase reminders.
#[wasm_bindgen(js_name = "makePassphraseVerifier")]
pub fn make_passphrase_verifier(passphrase: &str) -> Result<String, JsValue> {
    use rand::RngCore;
    let mut salt = [0u8; 32];
    rand::rng().fill_bytes(&mut salt);
    let verifier = coordinator_recover::drive_backup::make_verifier(
        passphrase,
        salt,
        coordinator_recover::drive_backup::VERIFIER_LOG_N,
        coordinator_recover::drive_backup::VERIFIER_R,
        coordinator_recover::drive_backup::VERIFIER_P,
    )
    .map_err(|e| JsValue::from_str(&e))?;
    serde_json::to_string(&verifier).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Verify an already-stretched 32-byte key against a locally stored verifier JSON string.
#[wasm_bindgen(js_name = "verifyPassphraseVerifierWithKey")]
pub fn verify_passphrase_verifier_with_key(
    stretched_key: &[u8],
    verifier_json: &str,
) -> Result<bool, JsValue> {
    use zeroize::Zeroizing;
    let key: Zeroizing<[u8; 32]> = Zeroizing::new(
        stretched_key
            .try_into()
            .map_err(|_| JsValue::from_str("stretched key must be 32 bytes"))?,
    );
    let verifier: coordinator_recover::drive_backup::PassphraseVerifier =
        serde_json::from_str(verifier_json).map_err(|e| JsValue::from_str(&e.to_string()))?;
    coordinator_recover::drive_backup::check_verifier_from_stretched(&key, &verifier)
        .map_err(|e| JsValue::from_str(&e))
}

/// Verify a passphrase against a locally stored verifier JSON string.
#[wasm_bindgen(js_name = "verifyPassphraseVerifier")]
pub fn verify_passphrase_verifier(passphrase: &str, verifier_json: &str) -> Result<bool, JsValue> {
    let verifier: coordinator_recover::drive_backup::PassphraseVerifier =
        serde_json::from_str(verifier_json).map_err(|e| JsValue::from_str(&e.to_string()))?;
    coordinator_recover::drive_backup::check_verifier(passphrase, &verifier)
        .map_err(|e| JsValue::from_str(&e))
}

/// Deterministic 32-byte salt passed to WebAuthn `extensions.prf.eval.first`.
#[wasm_bindgen(js_name = "passkeyPrfSalt")]
pub fn passkey_prf_salt() -> Vec<u8> {
    coordinator_recover::passkey::passkey_prf_salt().to_vec()
}

/// Seal `nsec` with a 32-byte WebAuthn PRF output and fresh random 24-byte nonce.
/// Returns a JSON-encoded `PasskeySealedCopy`.
#[wasm_bindgen(js_name = "sealPasskeyNsec")]
pub fn seal_passkey_nsec(
    nsec: &str,
    prf_output: &mut [u8],
    credential_id: &str,
    label: Option<String>,
) -> Result<String, JsValue> {
    use rand::RngCore;
    let mut prf = Zeroizing::new([0u8; 32]);
    let res = if prf_output.len() == 32 {
        prf.copy_from_slice(prf_output);
        Ok(())
    } else {
        Err(JsValue::from_str("PRF output must be 32 bytes"))
    };
    prf_output.zeroize();
    res?;
    let mut nonce = [0u8; 24];
    rand::rng().fill_bytes(&mut nonce);
    let copy =
        coordinator_recover::passkey::seal_nsec_with_prf(nsec, &prf, credential_id, &nonce, label)
            .map_err(|e| JsValue::from_str(&e))?;
    serde_json::to_string(&copy).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Unseal a JSON-encoded `PasskeySealedCopy` with a 32-byte WebAuthn PRF output.
/// Returns the `nsec` string and zeroes the caller's PRF buffer.
#[wasm_bindgen(js_name = "unsealPasskeyNsec")]
pub fn unseal_passkey_nsec(copy_json: &str, prf_output: &mut [u8]) -> Result<String, JsValue> {
    let mut prf = Zeroizing::new([0u8; 32]);
    let res = if prf_output.len() == 32 {
        prf.copy_from_slice(prf_output);
        Ok(())
    } else {
        Err(JsValue::from_str("PRF output must be 32 bytes"))
    };
    prf_output.zeroize();
    res?;
    let copy: coordinator_recover::passkey::PasskeySealedCopy =
        serde_json::from_str(copy_json).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let nsec = coordinator_recover::passkey::unseal_nsec_with_prf(&copy, &prf)
        .map_err(|e| JsValue::from_str(&e))?;
    Ok(nsec.to_string())
}
