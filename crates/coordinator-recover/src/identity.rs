//! The player's Nostr identity: it finds the records (the blind tag) and decrypts them, either
//! with a local secret key, a synchronous NIP-44 decryption callback, or cached plaintexts
//! decrypted externally (such as by a browser NIP-07 extension's `window.nostr.nip44.decrypt`).

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::nostr_min::{nip44, PublicKey, SecretKey};
use crate::{Error, Result};

const BLIND_DOMAIN: &[u8] = b"coordinator-recovery/v1";

type DecryptCallback =
    Box<dyn Fn(&PublicKey, &str) -> std::result::Result<String, String> + Send + Sync>;

enum KeyMaterial {
    Secret(SecretKey),
    Callback(DecryptCallback),
    External,
}

/// The player's Nostr identity. Neither `Clone` nor `Debug`, so secret material is never printed.
pub struct Identity {
    pubkey: PublicKey,
    material: KeyMaterial,
    decrypted: BTreeMap<(PublicKey, String), Zeroizing<String>>,
}

impl Identity {
    /// From an `nsec1…` or hex secret key.
    pub fn from_nsec(nsec: &str) -> Result<Self> {
        let secret = SecretKey::parse(nsec.trim()).map_err(|_| Error::Nsec)?;
        let pubkey = secret.public_key();
        Ok(Self {
            pubkey,
            material: KeyMaterial::Secret(secret),
            decrypted: BTreeMap::new(),
        })
    }

    /// From a public key and a NIP-44 decryption callback `(sender, ciphertext) -> plaintext`.
    pub fn with_decryptor(
        pubkey: PublicKey,
        decryptor: impl Fn(&PublicKey, &str) -> std::result::Result<String, String>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            pubkey,
            material: KeyMaterial::Callback(Box::new(decryptor)),
            decrypted: BTreeMap::new(),
        }
    }

    /// From a public key alone; the host supplies NIP-44 plaintexts via [`Self::provide_decrypted`]
    /// (for example from an asynchronous browser NIP-07 extension's `window.nostr.nip44.decrypt`).
    pub fn from_pubkey(pubkey: PublicKey) -> Self {
        Self {
            pubkey,
            material: KeyMaterial::External,
            decrypted: BTreeMap::new(),
        }
    }

    pub fn pubkey(&self) -> PublicKey {
        self.pubkey
    }

    pub fn needs_external_decrypt(&self) -> bool {
        matches!(self.material, KeyMaterial::External)
    }

    pub fn has_decrypted(&self, sender: &PublicKey, ciphertext: &str) -> bool {
        self.decrypted
            .contains_key(&(*sender, ciphertext.to_owned()))
    }

    pub fn provide_decrypted(&mut self, sender: PublicKey, ciphertext: String, plaintext: String) {
        self.decrypted
            .insert((sender, ciphertext), Zeroizing::new(plaintext));
    }

    /// The tag the coordinator puts on this player's records, so relays can serve them without
    /// learning whose they are: `sha256("coordinator-recovery/v1" || coordinator || user)`.
    pub fn blind_tag(&self, coordinator: &PublicKey) -> String {
        blind_tag(coordinator, &self.pubkey)
    }

    /// Decrypt NIP-44 `payload` sent to this player by `sender`.
    pub fn decrypt(
        &self,
        sender: &PublicKey,
        payload: &str,
        what: &'static str,
    ) -> Result<Zeroizing<String>> {
        if let Some(cached) = self.decrypted.get(&(*sender, payload.to_owned())) {
            return Ok(Zeroizing::new((**cached).clone()));
        }
        match &self.material {
            KeyMaterial::Secret(secret) => nip44::decrypt(secret, sender, payload)
                .map(Zeroizing::new)
                .map_err(|_| Error::Decrypt(what)),
            KeyMaterial::Callback(cb) => cb(sender, payload)
                .map(Zeroizing::new)
                .map_err(|_| Error::Decrypt(what)),
            KeyMaterial::External => Err(Error::Decrypt(what)),
        }
    }

    /// Decrypt NIP-44 `payload` this player encrypted to themselves, as the wallet backup is.
    pub fn decrypt_own(&self, payload: &str, what: &'static str) -> Result<Zeroizing<String>> {
        self.decrypt(&self.pubkey, payload, what)
    }
}

/// See [`Identity::blind_tag`].
pub fn blind_tag(coordinator: &PublicKey, user: &PublicKey) -> String {
    let mut hasher = Sha256::new();
    hasher.update(BLIND_DOMAIN);
    hasher.update(coordinator.to_bytes());
    hasher.update(user.to_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blind_tag_hashes_domain_coordinator_and_user() {
        let coordinator = SecretKey::parse(&"02".repeat(32)).unwrap().public_key();
        let user = Identity::from_nsec(&"01".repeat(32)).unwrap();
        let mut preimage = BLIND_DOMAIN.to_vec();
        preimage.extend_from_slice(&coordinator.to_bytes());
        preimage.extend_from_slice(&user.pubkey().to_bytes());
        assert_eq!(
            user.blind_tag(&coordinator),
            hex::encode(Sha256::digest(&preimage))
        );
        // Another coordinator gives the same player another tag.
        let other = SecretKey::parse(&"03".repeat(32)).unwrap().public_key();
        assert_ne!(user.blind_tag(&coordinator), user.blind_tag(&other));
    }

    /// The shared spec's vector: coordinator secret key 1, player secret key 2.
    #[test]
    fn blind_tag_matches_the_spec_vector() {
        let coordinator = SecretKey::parse(&format!("{:064x}", 1))
            .unwrap()
            .public_key();
        let player = Identity::from_nsec(&format!("{:064x}", 2)).unwrap();
        assert_eq!(
            coordinator.to_hex(),
            "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
        );
        assert_eq!(
            player.pubkey().to_hex(),
            "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5"
        );
        assert_eq!(
            player.blind_tag(&coordinator),
            "f5b81b1079306318eceb3a9a65e9e0144bd0757b1f3304e1b5d5d549328b1bc9"
        );
    }

    #[test]
    fn rejects_a_bad_nsec() {
        assert!(Identity::from_nsec("nsec1notakey").is_err());
        assert!(Identity::from_nsec("").is_err());
    }

    #[test]
    fn identity_with_decryptor_callback_and_external_cache() {
        let sender = SecretKey::parse(&"02".repeat(32)).unwrap().public_key();
        let user_pk = SecretKey::parse(&"01".repeat(32)).unwrap().public_key();
        let cb_id = Identity::with_decryptor(user_pk, move |from, ct| {
            if *from == sender && ct == "cipher-1" {
                Ok("plain-1".into())
            } else {
                Err("bad".into())
            }
        });
        assert_eq!(
            &*cb_id.decrypt(&sender, "cipher-1", "test").unwrap(),
            "plain-1"
        );
        assert!(cb_id.decrypt(&sender, "other", "test").is_err());

        let mut ext = Identity::from_pubkey(user_pk);
        assert!(ext.needs_external_decrypt());
        assert!(ext.decrypt(&sender, "cipher-2", "test").is_err());
        ext.provide_decrypted(sender, "cipher-2".into(), "plain-2".into());
        assert_eq!(
            &*ext.decrypt(&sender, "cipher-2", "test").unwrap(),
            "plain-2"
        );
    }
}
