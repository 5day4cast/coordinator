//! WebAuthn PRF-sealed recovery key (`nsec`) for passkey sign-up, login, and recovery (FCAST-26).
//!
//! Format v1:
//! - Passkey PRF evaluation uses the fixed 32-byte input `sha256("5day4cast-passkey-prf-v1")`
//!   so sign-up, login, and stateless recovery on `5day4cast.com/recover` all ask the passkey
//!   for the same 32-byte PRF output without server participation.
//! - Key derivation: `HKDF-SHA256(salt = "5day4cast-passkey-seal-v1", ikm = prf_output,
//!   info = "v1:<credential_id>:<npub>") -> 32-byte XChaCha20-Poly1305 key`.
//! - Fresh random 24-byte XChaCha20-Poly1305 nonce per sealed copy.
//! - AAD binds format version, `credential_id`, and `npub`.
//! - Multiple passkeys for one account each hold their own `PasskeySealedCopy` of the same `nsec`.
//! - Published as a `<blind>:key` recovery record (`PasskeyKeyRecord`) in plain JSON (not NIP-44,
//!   because the `nsec` is needed before NIP-44 can be read) and included in v2 recovery files.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bech32::{Bech32, Hrp};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::nostr_min::{PublicKey, SecretKey};

pub const PASSKEY_SEAL_VERSION: u8 = 1;
pub const PASSKEY_CIPHER: &str = "xchacha20poly1305";
const PRF_SALT_DOMAIN: &[u8] = b"5day4cast-passkey-prf-v1";
const HKDF_SALT_DOMAIN: &[u8] = b"5day4cast-passkey-seal-v1";

/// One passkey's sealed copy of the player's `nsec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeySealedCopy {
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

/// Plain-JSON recovery record published at `<blind>:key` (kind 30078) and embedded in v2 recovery
/// files so a passkey on `5day4cast.com/recover` can unseal `nsec` before reading NIP-44 records.
///
/// Privacy-preserving v1 records omit `user_pubkey`, `copies[*].npub`, and `copies[*].label` so
/// public relays cannot correlate `<blind>:key` back to a player's Nostr identity; the recovery
/// client supplies `user` from WebAuthn `userHandle` and binds it via `<blind>:key` + AEAD AAD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyKeyRecord {
    pub v: u8,
    #[serde(rename = "type")]
    pub record_type: String,
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_pubkey: Option<String>,
    pub copies: Vec<PasskeySealedCopy>,
}

/// The deterministic 32-byte WebAuthn PRF `eval.first` salt.
pub fn passkey_prf_salt() -> [u8; 32] {
    let digest = Sha256::digest(PRF_SALT_DOMAIN);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Hex encoding of [`passkey_prf_salt`] for the JSON/WASM interface.
pub fn passkey_prf_salt_hex() -> String {
    hex::encode(passkey_prf_salt())
}

/// The `d` tag of a player's `<blind>:key` passkey recovery record.
pub fn passkey_key_d_tag(coordinator: &PublicKey, user: &PublicKey) -> String {
    format!("{}:key", crate::identity::blind_tag(coordinator, user))
}

/// Find the newest verified `<blind>:key` event among `events`, verify its signature and author,
/// and unseal the matching passkey copy using the 32-byte hex `prf_output_hex`.
pub fn unseal_from_events(
    events: &[crate::nostr_min::Event],
    coordinator: Option<&PublicKey>,
    user: &PublicKey,
    credential_id: &str,
    prf_output_hex: &str,
) -> Result<Zeroizing<String>, String> {
    let prf_bytes = Zeroizing::new(
        hex::decode(prf_output_hex.trim())
            .map_err(|_| "Invalid passkey PRF output hex.".to_string())?,
    );
    if prf_bytes.len() != 32 {
        return Err("Passkey PRF output must be 32 bytes.".into());
    }
    let mut prf = Zeroizing::new([0u8; 32]);
    prf.copy_from_slice(&prf_bytes);

    let mut newest: Option<(u64, PasskeyKeyRecord)> = None;
    for ev in events {
        if ev.kind != crate::spec::KIND_APP_DATA {
            continue;
        }
        if let Some(coord) = coordinator {
            if ev.pubkey != *coord {
                continue;
            }
        }
        let expected_d = passkey_key_d_tag(&ev.pubkey, user);
        let d_tag = ev.tags.iter().find_map(|tag| {
            (tag.first().map(String::as_str) == Some("d"))
                .then(|| tag.get(1).map(String::as_str))
                .flatten()
        });
        if d_tag != Some(expected_d.as_str()) {
            continue;
        }
        if ev.verify().is_err() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<PasskeyKeyRecord>(&ev.content) else {
            continue;
        };
        if let Some(ref record_pubkey) = record.user_pubkey {
            if record_pubkey != &user.to_hex() {
                continue;
            }
        }
        let ts = ev.created_at;
        if newest.as_ref().is_none_or(|(best, _)| ts >= *best) {
            newest = Some((ts, record));
        }
    }

    let (_, record) = newest.ok_or_else(|| {
        "No verified passkey backup record (<blind>:key) was found on the relays or in the recovery file."
            .to_string()
    })?;
    let expected_npub = encode_npub(user);
    let nsec = unseal_from_key_record_for_npub(&record, Some(&expected_npub), credential_id, &prf)?;
    let sk = SecretKey::parse(&nsec).map_err(|_| "Unsealed key is invalid.".to_string())?;
    if sk.public_key() != *user {
        return Err("Unsealed recovery key does not match the passkey's public key.".into());
    }
    Ok(nsec)
}

fn encode_npub(pk: &PublicKey) -> String {
    let hrp = Hrp::parse("npub").expect("valid hrp");
    bech32::encode::<Bech32>(hrp, &pk.to_bytes()).expect("valid npub bech32")
}

fn encode_nsec(sk: &SecretKey) -> Zeroizing<String> {
    let hrp = Hrp::parse("nsec").expect("valid hrp");
    Zeroizing::new(bech32::encode::<Bech32>(hrp, sk.secret_bytes()).expect("valid nsec bech32"))
}

fn aad_bytes(v: u8, credential_id: &str, npub: &str) -> Vec<u8> {
    format!("5day4cast-passkey-seal:v{v}:{credential_id}:{npub}").into_bytes()
}

fn derive_aead_key(
    prf_output: &[u8; 32],
    credential_id: &str,
    npub: &str,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let hkdf = Hkdf::<Sha256>::new(Some(HKDF_SALT_DOMAIN), prf_output);
    let info = format!("v{PASSKEY_SEAL_VERSION}:{credential_id}:{npub}");
    let mut key = Zeroizing::new([0u8; 32]);
    hkdf.expand(info.as_bytes(), key.as_mut())
        .map_err(|_| "HKDF expansion failed".to_string())?;
    Ok(key)
}

/// Seal `nsec` using a 32-byte WebAuthn PRF output, credential ID, and fresh 24-byte nonce.
pub fn seal_nsec_with_prf(
    nsec: &str,
    prf_output: &[u8; 32],
    credential_id: &str,
    nonce: &[u8; 24],
    label: Option<String>,
) -> Result<PasskeySealedCopy, String> {
    let credential_id = credential_id.trim();
    if credential_id.is_empty() || credential_id.len() > 512 {
        return Err("Invalid passkey credential ID.".into());
    }
    let sk =
        SecretKey::parse(nsec.trim()).map_err(|_| "Invalid recovery key (nsec).".to_string())?;
    let npub = encode_npub(&sk.public_key());
    let key = derive_aead_key(prf_output, credential_id, &npub)?;
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let aad = aad_bytes(PASSKEY_SEAL_VERSION, credential_id, &npub);
    let plaintext = Zeroizing::new(*sk.secret_bytes());
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: plaintext.as_ref(),
                aad: &aad,
            },
        )
        .map_err(|_| "Failed to seal recovery key for passkey.".to_string())?;
    Ok(PasskeySealedCopy {
        v: PASSKEY_SEAL_VERSION,
        credential_id: credential_id.to_string(),
        npub,
        cipher: PASSKEY_CIPHER.to_string(),
        nonce: BASE64.encode(nonce),
        ciphertext: BASE64.encode(ciphertext),
        label: label.and_then(|s| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        }),
    })
}

/// Unseal one `PasskeySealedCopy` using the 32-byte WebAuthn PRF output.
pub fn unseal_nsec_with_prf(
    copy: &PasskeySealedCopy,
    prf_output: &[u8; 32],
) -> Result<Zeroizing<String>, String> {
    unseal_nsec_with_prf_for_npub(copy, None, prf_output)
}

/// Like [`unseal_nsec_with_prf`], falling back to `fallback_npub` when the relay-published copy
/// omits plaintext `npub` for privacy.
pub fn unseal_nsec_with_prf_for_npub(
    copy: &PasskeySealedCopy,
    fallback_npub: Option<&str>,
    prf_output: &[u8; 32],
) -> Result<Zeroizing<String>, String> {
    if copy.v != PASSKEY_SEAL_VERSION {
        return Err(format!("Unsupported passkey backup version v{}.", copy.v));
    }
    if copy.cipher != PASSKEY_CIPHER {
        return Err(format!("Unsupported passkey cipher {}.", copy.cipher));
    }
    if copy.credential_id.trim().is_empty() {
        return Err("Passkey backup is missing credential_id.".into());
    }
    let npub = if !copy.npub.trim().is_empty() {
        copy.npub.trim()
    } else {
        fallback_npub
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Passkey backup is missing account npub.".to_string())?
    };
    let nonce_bytes = BASE64
        .decode(copy.nonce.trim())
        .map_err(|_| "Passkey backup nonce is invalid base64.".to_string())?;
    if nonce_bytes.len() != 24 {
        return Err("Passkey backup nonce must be 24 bytes.".into());
    }
    let ciphertext = BASE64
        .decode(copy.ciphertext.trim())
        .map_err(|_| "Passkey backup ciphertext is invalid base64.".to_string())?;
    let key = derive_aead_key(prf_output, copy.credential_id.trim(), npub)?;
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let aad = aad_bytes(copy.v, copy.credential_id.trim(), npub);
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                "Could not unseal recovery key with this passkey (wrong passkey or corrupted backup)."
                    .to_string()
            })?,
    );
    if plaintext.len() != 32 {
        return Err("Unsealed passkey payload has unexpected length.".into());
    }
    let sk_hex = Zeroizing::new(hex::encode(&*plaintext));
    let sk = SecretKey::parse(&sk_hex)
        .map_err(|_| "Unsealed bytes are not a valid Nostr secret key.".to_string())?;
    let derived_npub = encode_npub(&sk.public_key());
    if derived_npub != npub {
        return Err("Unsealed recovery key does not match passkey account npub.".into());
    }
    Ok(encode_nsec(&sk))
}

/// Unseal `nsec` from a `<blind>:key` `PasskeyKeyRecord`, matching `credential_id` when given.
pub fn unseal_from_key_record(
    record: &PasskeyKeyRecord,
    credential_id: &str,
    prf_output: &[u8; 32],
) -> Result<Zeroizing<String>, String> {
    unseal_from_key_record_for_npub(record, None, credential_id, prf_output)
}

/// Like [`unseal_from_key_record`], supplying `fallback_npub` when copies omit plaintext `npub`.
pub fn unseal_from_key_record_for_npub(
    record: &PasskeyKeyRecord,
    fallback_npub: Option<&str>,
    credential_id: &str,
    prf_output: &[u8; 32],
) -> Result<Zeroizing<String>, String> {
    if record.v != PASSKEY_SEAL_VERSION || record.record_type != "key" {
        return Err(format!(
            "Unsupported passkey key record type={} v{}.",
            record.record_type, record.v
        ));
    }
    let cred = credential_id.trim();
    if !cred.is_empty() {
        if let Some(copy) = record.copies.iter().find(|c| c.credential_id == cred) {
            return unseal_nsec_with_prf_for_npub(copy, fallback_npub, prf_output);
        }
        return Err("No passkey backup copy matches this passkey credential.".into());
    }
    for copy in &record.copies {
        if let Ok(nsec) = unseal_nsec_with_prf_for_npub(copy, fallback_npub, prf_output) {
            return Ok(nsec);
        }
    }
    Err("Could not unseal any passkey copy with this passkey.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_nsec() -> String {
        let sk = SecretKey::parse(&"42".repeat(32)).unwrap();
        encode_nsec(&sk).to_string()
    }

    #[test]
    fn seal_and_unseal_roundtrip_and_multiple_passkeys_share_one_nsec() {
        let nsec = sample_nsec();
        let prf1 = [0x11; 32];
        let prf2 = [0x22; 32];
        let copy1 = seal_nsec_with_prf(
            &nsec,
            &prf1,
            "cred-laptop",
            &[0xaa; 24],
            Some("Laptop".into()),
        )
        .unwrap();
        let copy2 = seal_nsec_with_prf(
            &nsec,
            &prf2,
            "cred-phone",
            &[0xbb; 24],
            Some("Phone".into()),
        )
        .unwrap();
        assert_eq!(copy1.npub, copy2.npub);
        assert_ne!(copy1.ciphertext, copy2.ciphertext);

        assert_eq!(unseal_nsec_with_prf(&copy1, &prf1).unwrap().as_str(), nsec);
        assert_eq!(unseal_nsec_with_prf(&copy2, &prf2).unwrap().as_str(), nsec);
        // Wrong PRF output fails cleanly.
        assert!(unseal_nsec_with_prf(&copy1, &prf2).is_err());

        // Tampering with credential_id breaks AAD.
        let mut tampered = copy1.clone();
        tampered.credential_id = "cred-other".into();
        assert!(unseal_nsec_with_prf(&tampered, &prf1).is_err());

        // Key record holds both copies and unseals by credential_id, both with legacy
        // plaintext user_pubkey/npub and with privacy-stripped public relay copies.
        let sk = SecretKey::parse(&nsec).unwrap();
        let npub = encode_npub(&sk.public_key());
        let record = PasskeyKeyRecord {
            v: 1,
            record_type: "key".into(),
            network: "signet".into(),
            user_pubkey: Some(sk.public_key().to_hex()),
            copies: vec![copy1.clone(), copy2.clone()],
        };
        assert_eq!(
            unseal_from_key_record(&record, "cred-phone", &prf2)
                .unwrap()
                .as_str(),
            nsec
        );
        assert!(unseal_from_key_record(&record, "cred-missing", &prf2).is_err());

        let stripped_copy = PasskeySealedCopy {
            npub: String::new(),
            label: None,
            ..copy2
        };
        let stripped_record = PasskeyKeyRecord {
            v: 1,
            record_type: "key".into(),
            network: "signet".into(),
            user_pubkey: None,
            copies: vec![stripped_copy],
        };
        let json = serde_json::to_string(&stripped_record).unwrap();
        assert!(!json.contains("user_pubkey"));
        assert!(!json.contains(&npub));
        assert_eq!(
            unseal_from_key_record_for_npub(&stripped_record, Some(&npub), "cred-phone", &prf2)
                .unwrap()
                .as_str(),
            nsec
        );
    }

    #[test]
    fn prf_salt_is_deterministic_32_bytes() {
        let s1 = passkey_prf_salt();
        let s2 = passkey_prf_salt();
        assert_eq!(s1, s2);
        assert_ne!(s1, [0u8; 32]);
    }
}
