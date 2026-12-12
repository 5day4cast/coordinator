//! Minimal Nostr primitives for recovery: NIP-01 events, NIP-19 `nsec`/`npub`, and NIP-44 v2
//! decryption.
//!
//! Built directly on `bitcoin::secp256k1`, `bech32`, `sha2`, `hmac`, `hkdf`, and `chacha20` so
//! `coordinator-recover` and `coordinator-recover-wasm` do not pull in `wasm-bindgen`, `js-sys`,
//! or `web-sys` on `wasm32`.

use std::fmt;

use base64::Engine;
use bitcoin::secp256k1::{
    ecdh, schnorr, Keypair, Message, Parity, PublicKey as SecpPublicKey, Secp256k1,
    SecretKey as SecpSecretKey, XOnlyPublicKey,
};
use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

/// A 32-byte x-only Nostr public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicKey(XOnlyPublicKey);

impl PublicKey {
    /// Parse a 64-char hex x-only key or a NIP-19 `npub1...` bech32 string.
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let trimmed = input.trim();
        let bytes = if trimmed.starts_with("npub1") || trimmed.starts_with("NPUB1") {
            decode_bech32_32(trimmed, "npub")?
        } else {
            decode_hex_32(trimmed)?
        };
        let xonly = XOnlyPublicKey::from_slice(&bytes).map_err(|_| "invalid public key")?;
        Ok(Self(xonly))
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self, &'static str> {
        let xonly = XOnlyPublicKey::from_slice(bytes).map_err(|_| "invalid public key")?;
        Ok(Self(xonly))
    }

    pub fn to_bytes(self) -> [u8; 32] {
        self.0.serialize()
    }

    pub fn to_hex(self) -> String {
        hex::encode(self.0.serialize())
    }

    pub(crate) fn xonly(self) -> XOnlyPublicKey {
        self.0
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for PublicKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for PublicKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        // NIP-01 events serialize pubkey as 64-char hex.
        let bytes = decode_hex_32(&s).map_err(serde::de::Error::custom)?;
        Self::from_slice(&bytes).map_err(serde::de::Error::custom)
    }
}

/// A 32-byte Nostr secret key. Zeroized on drop; neither `Clone` nor `Debug`.
pub struct SecretKey {
    bytes: Zeroizing<[u8; 32]>,
    pubkey: PublicKey,
}

impl SecretKey {
    /// Parse a 64-char hex secret key or a NIP-19 `nsec1...` bech32 string.
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let trimmed = input.trim();
        let mut raw = if trimmed.starts_with("nsec1") || trimmed.starts_with("NSEC1") {
            decode_bech32_32(trimmed, "nsec")?
        } else {
            decode_hex_32(trimmed)?
        };
        let sk = SecpSecretKey::from_slice(&raw).map_err(|_| {
            raw.zeroize();
            "invalid secret key"
        })?;
        let secp = Secp256k1::signing_only();
        let (xonly, _) = Keypair::from_secret_key(&secp, &sk).x_only_public_key();
        let bytes = Zeroizing::new(raw);
        raw.zeroize();
        Ok(Self {
            bytes,
            pubkey: PublicKey(xonly),
        })
    }

    pub fn public_key(&self) -> PublicKey {
        self.pubkey
    }

    pub(crate) fn secret_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    fn as_secp(&self) -> Result<SecpSecretKey, &'static str> {
        SecpSecretKey::from_slice(&*self.bytes).map_err(|_| "invalid secret key")
    }
}

/// A NIP-01 Nostr event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub pubkey: PublicKey,
    pub created_at: u64,
    pub kind: u16,
    pub tags: Vec<Vec<String>>,
    pub content: String,
    pub sig: String,
}

impl Event {
    /// Verify the event's `id` digest and BIP-340 Schnorr signature against `pubkey`.
    pub fn verify(&self) -> Result<(), &'static str> {
        let id_bytes = decode_hex_32(&self.id)?;
        let sig_bytes = decode_hex_64(&self.sig)?;
        let sig = schnorr::Signature::from_slice(&sig_bytes).map_err(|_| "invalid signature")?;

        let canonical = serde_json::to_string(&(
            0u8,
            self.pubkey.to_hex(),
            self.created_at,
            self.kind,
            &self.tags,
            &self.content,
        ))
        .map_err(|_| "cannot serialize event")?;
        let digest: [u8; 32] = Sha256::digest(canonical.as_bytes()).into();
        if digest != id_bytes {
            return Err("event id mismatch");
        }
        let msg = Message::from_digest(digest);
        static SECP_VERIFY: std::sync::OnceLock<Secp256k1<bitcoin::secp256k1::VerifyOnly>> =
            std::sync::OnceLock::new();
        SECP_VERIFY
            .get_or_init(Secp256k1::verification_only)
            .verify_schnorr(&sig, &msg, &self.pubkey.xonly())
            .map_err(|_| "invalid event signature")
    }
}

/// Check that `url` is a syntactically valid `wss://` relay URL.
pub fn is_valid_wss_relay_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("wss://") else {
        return false;
    };
    if rest.is_empty() || rest.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    // Reject empty host (e.g. `wss://:443`).
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, _)) = after_bracket.split_once(']') else {
            return false;
        };
        ipv6
    } else {
        authority.split(':').next().unwrap_or("")
    };
    !host.is_empty()
}

/// NIP-44 v2 decryption.
pub mod nip44 {
    use super::*;

    const MIN_BASE64_LEN: usize = 132;
    const MAX_BASE64_LEN: usize = 87_472;
    const MIN_RAW_LEN: usize = 99;
    const MAX_RAW_LEN: usize = 65_603;
    const MIN_PLAINTEXT_LEN: usize = 1;
    const MAX_PLAINTEXT_LEN: usize = 65_535;

    type HmacSha256 = Hmac<Sha256>;

    /// Decrypt a NIP-44 v2 `payload` sent by `sender` to `recipient`.
    pub fn decrypt(
        recipient: &SecretKey,
        sender: &PublicKey,
        payload: &str,
    ) -> Result<String, &'static str> {
        if payload.is_empty() || payload.starts_with('#') {
            return Err("unsupported nip44 version");
        }
        if !(MIN_BASE64_LEN..=MAX_BASE64_LEN).contains(&payload.len()) {
            return Err("invalid nip44 payload length");
        }
        let raw = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|_| "invalid nip44 base64")?;
        if !(MIN_RAW_LEN..=MAX_RAW_LEN).contains(&raw.len()) {
            return Err("invalid nip44 decoded length");
        }
        if raw[0] != 2 {
            return Err("unsupported nip44 version");
        }
        let nonce = &raw[1..33];
        let ciphertext = &raw[33..raw.len() - 32];
        let mac = &raw[raw.len() - 32..];

        // 1. Conversation key = HKDF-Extract(salt="nip44-v2", ikm=ECDH_x(sk, pk)).
        let sk = recipient.as_secp()?;
        let pk = SecpPublicKey::from_x_only_public_key(sender.xonly(), Parity::Even);
        let mut shared = Zeroizing::new(ecdh::shared_secret_point(&pk, &sk));
        let (prk, _) = Hkdf::<Sha256>::extract(Some(b"nip44-v2"), &shared[..32]);
        shared.zeroize();
        let prk_bytes: [u8; 32] = prk.into();
        let conversation_key = Zeroizing::new(prk_bytes);

        // 2. Message keys = HKDF-Expand(conversation_key, nonce, 76).
        let hkdf = Hkdf::<Sha256>::from_prk(conversation_key.as_slice())
            .map_err(|_| "invalid nip44 conversation key")?;
        let mut message_keys = Zeroizing::new([0u8; 76]);
        hkdf.expand(nonce, &mut *message_keys)
            .map_err(|_| "nip44 key expansion failed")?;
        let chacha_key = &message_keys[0..32];
        let chacha_nonce = &message_keys[32..44];
        let hmac_key = &message_keys[44..76];

        // 3. Verify HMAC-SHA256(hmac_key, nonce || ciphertext) in constant time.
        let mut verifier = HmacSha256::new_from_slice(hmac_key).map_err(|_| "invalid hmac key")?;
        verifier.update(nonce);
        verifier.update(ciphertext);
        let computed = verifier.finalize().into_bytes();
        if computed.as_slice().ct_eq(mac).unwrap_u8() != 1 {
            return Err("invalid nip44 mac");
        }

        // 4. Decrypt ChaCha20 and unpad.
        let mut padded = Zeroizing::new(ciphertext.to_vec());
        let mut cipher = ChaCha20::new(chacha_key.into(), chacha_nonce.into());
        cipher.apply_keystream(&mut padded);

        if padded.len() < 2 {
            return Err("invalid nip44 padding");
        }
        let unpadded_len = u16::from_be_bytes([padded[0], padded[1]]) as usize;
        if !(MIN_PLAINTEXT_LEN..=MAX_PLAINTEXT_LEN).contains(&unpadded_len) {
            return Err("invalid nip44 unpadded length");
        }
        let expected_padded_len = calc_padded_len(unpadded_len);
        if padded.len() != 2 + expected_padded_len || 2 + unpadded_len > padded.len() {
            return Err("invalid nip44 padding");
        }
        String::from_utf8(padded[2..2 + unpadded_len].to_vec()).map_err(|_| "invalid nip44 utf-8")
    }

    fn calc_padded_len(unpadded_len: usize) -> usize {
        if unpadded_len <= 32 {
            return 32;
        }
        let next_power = 1usize << (usize::BITS - (unpadded_len - 1).leading_zeros());
        let chunk = if next_power <= 256 {
            32
        } else {
            next_power / 8
        };
        chunk * (((unpadded_len - 1) / chunk) + 1)
    }
}

fn decode_hex_32(input: &str) -> Result<[u8; 32], &'static str> {
    if input.len() != 64 {
        return Err("expected 64-character hex");
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(input, &mut out).map_err(|_| "invalid hex")?;
    Ok(out)
}

fn decode_hex_64(input: &str) -> Result<[u8; 64], &'static str> {
    if input.len() != 128 {
        return Err("expected 128-character hex");
    }
    let mut out = [0u8; 64];
    hex::decode_to_slice(input, &mut out).map_err(|_| "invalid hex")?;
    Ok(out)
}

fn decode_bech32_32(input: &str, expected_hrp: &str) -> Result<[u8; 32], &'static str> {
    let (hrp, data) = bech32::decode(input).map_err(|_| "invalid bech32")?;
    if !hrp.as_str().eq_ignore_ascii_case(expected_hrp) {
        return Err("unexpected bech32 prefix");
    }
    if data.len() != 32 {
        return Err("invalid bech32 key length");
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&data);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_bech32_keys() {
        let sk = SecretKey::parse(&format!("{:064x}", 1)).unwrap();
        assert_eq!(
            sk.public_key().to_hex(),
            "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
        );
        // Same key encoded with the nostr crate as nsec/npub.
        let n_keys = nostr::Keys::parse(&format!("{:064x}", 1)).unwrap();
        let nsec = nostr::ToBech32::to_bech32(n_keys.secret_key()).unwrap();
        let npub = nostr::ToBech32::to_bech32(&n_keys.public_key()).unwrap();
        let parsed_sk = SecretKey::parse(&nsec).unwrap();
        let parsed_pk = PublicKey::parse(&npub).unwrap();
        assert_eq!(parsed_sk.public_key(), parsed_pk);
        assert!(PublicKey::parse(&nsec).is_err());
        assert!(SecretKey::parse(&npub).is_err());
    }

    #[test]
    fn verifies_nip01_events_and_rejects_tampering() {
        let keys = nostr::Keys::generate();
        let signed = nostr::EventBuilder::new(nostr::Kind::Custom(30078), "hello \"world\"\nline2")
            .tags([nostr::Tag::identifier("test-d")])
            .sign_with_keys(&keys)
            .unwrap();
        let json = serde_json::to_string(&signed).unwrap();
        let mut event: Event = serde_json::from_str(&json).unwrap();
        event.verify().unwrap();

        event.content.push('!');
        assert!(event.verify().is_err());
    }

    #[test]
    fn decrypts_nip44_v2_from_nostr_crate_and_rejects_bad_mac() {
        let alice = nostr::Keys::generate();
        let bob = nostr::Keys::generate();
        for msg in ["a", "hello world", &"x".repeat(400), &"y".repeat(20_000)] {
            let ct = nostr::nips::nip44::encrypt(
                alice.secret_key(),
                &bob.public_key(),
                msg,
                nostr::nips::nip44::Version::V2,
            )
            .unwrap();
            let bob_sk = SecretKey::parse(&bob.secret_key().to_secret_hex()).unwrap();
            let alice_pk = PublicKey::parse(&alice.public_key().to_hex()).unwrap();
            assert_eq!(nip44::decrypt(&bob_sk, &alice_pk, &ct).unwrap(), msg);

            // Corrupt last byte of MAC.
            let mut raw = base64::engine::general_purpose::STANDARD
                .decode(&ct)
                .unwrap();
            let last = raw.len() - 1;
            raw[last] ^= 0x01;
            let tampered = base64::engine::general_purpose::STANDARD.encode(&raw);
            assert!(nip44::decrypt(&bob_sk, &alice_pk, &tampered).is_err());
        }
    }

    #[test]
    fn validates_wss_relay_urls() {
        assert!(is_valid_wss_relay_url("wss://5day4cast.com/relay"));
        assert!(is_valid_wss_relay_url("wss://relay.example.org:8443/path"));
        assert!(!is_valid_wss_relay_url("ws://relay.example.org"));
        assert!(!is_valid_wss_relay_url("https://relay.example.org"));
        assert!(!is_valid_wss_relay_url("wss://"));
        assert!(!is_valid_wss_relay_url("wss://bad host/relay"));
    }
}
