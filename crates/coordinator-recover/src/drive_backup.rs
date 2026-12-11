//! Passphrase-sealed recovery key backups for Google Drive (`5day4cast recovery key (encrypted).json`).
//!
//! Format v1:
//! - Fresh random 32-byte salt and 24-byte XChaCha20-Poly1305 nonce on every seal.
//! - Key derivation: `scrypt(passphrase, salt, log_n=20, r=2, p=1)` (N=2^20, 256 MiB memory,
//!   RFC 7914 compliant and 2x the memory & work of password login while staying well within
//!   WebAssembly memory limits).
//! - AEAD: `XChaCha20-Poly1305` encrypting the 32-byte Nostr secret key with AAD binding format
//!   version, `npub`, and KDF parameters.
//! - File carries `npub` and a human-readable note, and never carries a username.

use std::collections::HashSet;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bech32::{Bech32, Hrp};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use scrypt::{scrypt, Params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::nostr_min::{PublicKey, SecretKey};

pub const DRIVE_BACKUP_FILENAME: &str = "5day4cast recovery key (encrypted).json";
pub const DRIVE_BACKUP_VERSION: u8 = 1;
pub const DEFAULT_LOG_N: u8 = 20;
pub const DEFAULT_R: u32 = 2;
pub const DEFAULT_P: u32 = 1;
pub const VERIFIER_LOG_N: u8 = 17;
pub const VERIFIER_R: u32 = 8;
pub const VERIFIER_P: u32 = 1;
pub const MIN_PASSPHRASE_LEN: usize = 12;
pub const DRIVE_BACKUP_NOTE: &str = "Encrypted 5day4cast recovery key (nsec). Open with your backup passphrase at https://5day4cast.com/recover or with 5day4cast-recovery.html.";

const MAX_UNSEAL_MEMORY_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB upper bound against hostile files
const MAX_UNSEAL_P: u32 = 16;

/// Common passwords and weak patterns refused even with trailing digits or symbols.
const COMMON_PASSWORDS: &[&str] = &[
    "password",
    "passphrase",
    "123456789012",
    "1234567890",
    "123456789",
    "12345678",
    "qwertyuiop",
    "qwerty123456",
    "qwertyuiopas",
    "letmein",
    "welcome",
    "admin",
    "administrator",
    "iloveyou",
    "monkey",
    "dragon",
    "baseball",
    "football",
    "shadow",
    "master",
    "sunshine",
    "princess",
    "trustno1",
    "superman",
    "batman",
    "pokemon",
    "starwars",
    "charlie",
    "ashley",
    "bailey",
    "passw0rd",
    "p@ssword",
    "p@ssw0rd",
    "changeme",
    "correcthorsebatterystaple",
    "correct horse battery staple",
    "bitcoin",
    "satoshi",
    "nakamoto",
    "lightning",
    "nostr",
    "weather",
    "forecast",
    "5day4cast",
    "fivedayforecast",
    "recovery",
    "recoverykey",
    "backup",
    "secret",
    "secretkey",
    "mysecret",
    "mypassword",
    "mybackup",
    "google",
    "googledrive",
    "abcdef",
    "abcdefgh",
    "abcdefghijkl",
    "asdfghjkl",
    "zxcvbnm",
    "111111111111",
    "000000000000",
    "999999999999",
    "aaaaaaaaaaaa",
    "testpassword",
    "password123",
    "password1234",
    "welcome123",
    "letmein123",
    "qwerty123",
    "abc123456789",
    "iloveyou123",
    "admin123456",
    "football123",
    "baseball123",
    "princess123",
    "dragon123456",
    "sunshine123",
    "master123456",
    "hello1234567",
    "freedom12345",
    "whatever1234",
    "remember1234",
    "computer1234",
    "internet1234",
    "november1234",
    "december1234",
    "january12345",
    "february1234",
    "september123",
    "october12345",
];

/// Visible JSON file written to the player's Google Drive. Never contains a username.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveBackupFile {
    pub v: u8,
    pub kdf: String,
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
    pub salt: String,
    pub cipher: String,
    pub nonce: String,
    pub ciphertext: String,
    pub npub: String,
    pub note: String,
}

/// Local salted verifier stored in the browser for periodic passphrase reminders (no nsec).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassphraseVerifier {
    pub v: u8,
    pub log_n: u8,
    pub r: u32,
    pub p: u32,
    pub salt: String,
    pub hash: String,
}

/// Check that a backup passphrase is strong enough to guard the recovery key behind Google login.
pub fn validate_passphrase(passphrase: &str, forbidden_terms: &[&str]) -> Result<(), String> {
    let trimmed = passphrase.trim();
    if trimmed.chars().count() < MIN_PASSPHRASE_LEN {
        return Err(format!(
            "Backup passphrase must be at least {MIN_PASSPHRASE_LEN} characters long."
        ));
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err("Backup passphrase cannot be only numbers.".into());
    }
    let distinct: HashSet<char> = trimmed.to_lowercase().chars().collect();
    if distinct.len() < 5 {
        return Err(
            "Backup passphrase is too repetitive; use a mix of words or characters.".into(),
        );
    }
    let lower = trimmed.to_lowercase();
    let stripped: String = lower
        .trim_end_matches(|c: char| {
            c.is_ascii_digit() || c.is_ascii_punctuation() || c.is_whitespace()
        })
        .to_owned();
    let compact: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let compact_stripped: String = stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();

    for &common in COMMON_PASSWORDS {
        let common_compact: String = common
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        if lower == common
            || stripped == common
            || compact == common_compact
            || compact_stripped == common_compact
        {
            return Err(
                "This backup passphrase is too common; choose a unique multi-word passphrase."
                    .into(),
            );
        }
    }

    for term in forbidden_terms {
        let clean = term.trim().to_lowercase();
        if clean.len() >= 3 && lower.contains(&clean) {
            return Err("Backup passphrase should not contain your username or site name.".into());
        }
    }

    Ok(())
}

pub fn encode_npub(pk: &PublicKey) -> String {
    let hrp = Hrp::parse_unchecked("npub");
    bech32::encode::<Bech32>(hrp, &pk.to_bytes()).expect("valid npub bech32")
}

pub fn encode_nsec(sk: &SecretKey) -> Zeroizing<String> {
    let hrp = Hrp::parse_unchecked("nsec");
    Zeroizing::new(bech32::encode::<Bech32>(hrp, sk.secret_bytes()).expect("valid nsec bech32"))
}

fn backup_aad(v: u8, npub: &str, log_n: u8, r: u32, p: u32) -> Vec<u8> {
    format!("5day4cast/drive-backup/v{v}|{npub}|scrypt:{log_n}:{r}:{p}").into_bytes()
}

fn derive_key(
    passphrase: &str,
    salt: &[u8],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<Zeroizing<[u8; 32]>, String> {
    if log_n == 0 || log_n > 21 || r == 0 || p == 0 || p > MAX_UNSEAL_P {
        return Err("unsupported scrypt parameters".into());
    }
    let mem_bytes = 128u64
        .checked_mul(u64::from(r))
        .and_then(|v| v.checked_shl(u32::from(log_n)))
        .ok_or_else(|| "scrypt memory parameters overflow".to_owned())?;
    if mem_bytes > MAX_UNSEAL_MEMORY_BYTES {
        return Err("scrypt memory cost exceeds safety limit".into());
    }
    let params = Params::new(log_n, r, p, 32).map_err(|e| format!("invalid scrypt params: {e}"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    scrypt(passphrase.as_bytes(), salt, &params, &mut key[..])
        .map_err(|e| format!("scrypt derivation failed: {e}"))?;
    Ok(key)
}

/// Seal `nsec` with `passphrase` using the production scrypt cost (`N=2^20, r=1, p=4`) and fresh
/// random `salt` + `nonce`.
pub fn seal(
    nsec: &str,
    passphrase: &str,
    forbidden_terms: &[&str],
    salt: [u8; 32],
    nonce: [u8; 24],
) -> Result<DriveBackupFile, String> {
    seal_with_params(
        nsec,
        passphrase,
        forbidden_terms,
        salt,
        nonce,
        DEFAULT_LOG_N,
        DEFAULT_R,
        DEFAULT_P,
    )
}

/// Stretch `passphrase` with `scrypt` under `salt` and the requested parameters.
/// Exposed so browsers can run the expensive KDF inside a dedicated Web Worker while keeping
/// the Nostr secret key strictly inside main-thread WASM.
pub fn stretch_passphrase(
    passphrase: &str,
    salt: &[u8],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<Zeroizing<[u8; 32]>, String> {
    derive_key(passphrase, salt, log_n, r, p)
}

/// Seal `nsec` with an already-stretched 32-byte key (produced by [`stretch_passphrase`]).
pub fn seal_with_stretched_key(
    nsec: &str,
    stretched_key: &[u8; 32],
    salt: [u8; 32],
    nonce: [u8; 24],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<DriveBackupFile, String> {
    let sk = SecretKey::parse(nsec.trim()).map_err(|_| "invalid recovery key (nsec)".to_owned())?;
    let npub = encode_npub(&sk.public_key());
    let aad = backup_aad(DRIVE_BACKUP_VERSION, &npub, log_n, r, p);
    let plaintext = Zeroizing::new(*sk.secret_bytes());
    let cipher = XChaCha20Poly1305::new(stretched_key.into());
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &plaintext[..],
                aad: &aad,
            },
        )
        .map_err(|_| "failed to encrypt recovery key backup".to_owned())?;
    Ok(DriveBackupFile {
        v: DRIVE_BACKUP_VERSION,
        kdf: "scrypt".into(),
        log_n,
        r,
        p,
        salt: BASE64.encode(salt),
        cipher: "xchacha20poly1305".into(),
        nonce: BASE64.encode(nonce),
        ciphertext: BASE64.encode(ct),
        npub,
        note: DRIVE_BACKUP_NOTE.into(),
    })
}

/// Seal `nsec` with explicit scrypt parameters (used with lower `log_n` in fast tests).
#[allow(clippy::too_many_arguments)]
pub fn seal_with_params(
    nsec: &str,
    passphrase: &str,
    forbidden_terms: &[&str],
    salt: [u8; 32],
    nonce: [u8; 24],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<DriveBackupFile, String> {
    validate_passphrase(passphrase, forbidden_terms)?;
    let key = derive_key(passphrase, &salt, log_n, r, p)?;
    seal_with_stretched_key(nsec, &key, salt, nonce, log_n, r, p)
}

/// Unseal a [`DriveBackupFile`] with `passphrase` and return the `nsec1...` recovery key.
pub fn unseal(file: &DriveBackupFile, passphrase: &str) -> Result<Zeroizing<String>, String> {
    if file.v != DRIVE_BACKUP_VERSION {
        return Err(format!("unsupported backup format version {}", file.v));
    }
    if file.kdf != "scrypt" {
        return Err(format!("unsupported backup KDF `{}`", file.kdf));
    }
    if file.cipher != "xchacha20poly1305" {
        return Err(format!("unsupported backup cipher `{}`", file.cipher));
    }
    let salt = BASE64
        .decode(file.salt.trim())
        .map_err(|_| "invalid backup salt".to_owned())?;
    if salt.len() < 16 {
        return Err("backup salt is too short".into());
    }
    let nonce = BASE64
        .decode(file.nonce.trim())
        .map_err(|_| "invalid backup nonce".to_owned())?;
    if nonce.len() != 24 {
        return Err("invalid backup nonce length".into());
    }
    let ct = BASE64
        .decode(file.ciphertext.trim())
        .map_err(|_| "invalid backup ciphertext".to_owned())?;
    let key = derive_key(passphrase, &salt, file.log_n, file.r, file.p)?;
    let aad = backup_aad(file.v, &file.npub, file.log_n, file.r, file.p);
    let cipher = XChaCha20Poly1305::new((&*key).into());
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &ct,
                    aad: &aad,
                },
            )
            .map_err(|_| "wrong backup passphrase or corrupted backup file".to_owned())?,
    );
    if plaintext.len() != 32 {
        return Err("corrupted recovery key payload".into());
    }
    let sk = SecretKey::parse(&hex::encode(&*plaintext))
        .map_err(|_| "decrypted key is not a valid secp256k1 secret key".to_owned())?;
    let derived_npub = encode_npub(&sk.public_key());
    if derived_npub != file.npub {
        return Err("decrypted key does not match the backup file's npub".into());
    }
    Ok(encode_nsec(&sk))
}

/// Parse a JSON backup string into a [`DriveBackupFile`].
pub fn parse_json(text: &str) -> Result<DriveBackupFile, String> {
    serde_json::from_str(text).map_err(|e| format!("invalid encrypted backup JSON: {e}"))
}

/// Build a local [`PassphraseVerifier`] from an already-stretched 32-byte key.
pub fn make_verifier_from_stretched(
    stretched_key: &[u8; 32],
    salt: [u8; 32],
    log_n: u8,
    r: u32,
    p: u32,
) -> PassphraseVerifier {
    let mut hasher = Sha256::new();
    hasher.update(b"5day4cast/drive-backup-verifier/v1");
    hasher.update(stretched_key);
    let digest = hasher.finalize();
    PassphraseVerifier {
        v: DRIVE_BACKUP_VERSION,
        log_n,
        r,
        p,
        salt: BASE64.encode(salt),
        hash: hex::encode(digest),
    }
}

/// Build a salted local verifier for periodic passphrase reminders (does not store key or passphrase).
pub fn make_verifier(
    passphrase: &str,
    salt: [u8; 32],
    log_n: u8,
    r: u32,
    p: u32,
) -> Result<PassphraseVerifier, String> {
    let key = derive_key(passphrase, &salt, log_n, r, p)?;
    Ok(make_verifier_from_stretched(&key, salt, log_n, r, p))
}

/// Check an already-stretched 32-byte key against a local [`PassphraseVerifier`] in constant time.
pub fn check_verifier_from_stretched(
    stretched_key: &[u8; 32],
    verifier: &PassphraseVerifier,
) -> Result<bool, String> {
    if verifier.v != DRIVE_BACKUP_VERSION {
        return Err("unsupported verifier version".into());
    }
    let expected =
        hex::decode(verifier.hash.trim()).map_err(|_| "invalid verifier hash".to_owned())?;
    let mut hasher = Sha256::new();
    hasher.update(b"5day4cast/drive-backup-verifier/v1");
    hasher.update(stretched_key);
    let actual = hasher.finalize();
    Ok(actual.as_slice().ct_eq(expected.as_slice()).into())
}

/// Check `passphrase` against a local [`PassphraseVerifier`] in constant time.
pub fn check_verifier(passphrase: &str, verifier: &PassphraseVerifier) -> Result<bool, String> {
    if verifier.v != DRIVE_BACKUP_VERSION {
        return Err("unsupported verifier version".into());
    }
    let salt = BASE64
        .decode(verifier.salt.trim())
        .map_err(|_| "invalid verifier salt".to_owned())?;
    let key = derive_key(passphrase, &salt, verifier.log_n, verifier.r, verifier.p)?;
    check_verifier_from_stretched(&key, verifier)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SECRET_HEX: &str =
        "000000000000000000000000000000000000000000000000000000000000000b";
    const GOOD_PASS: &str = "amber-harbor-compass-742";

    #[test]
    fn refuses_weak_common_and_username_passphrases() {
        for weak in [
            "short123",
            "123456789012",
            "aaaaaaaaaaaa",
            "password12345!",
            "CorrectHorseBatteryStaple",
            "bitcoin2026!",
            "qwertyuiop123",
        ] {
            assert!(
                validate_passphrase(weak, &["alice"]).is_err(),
                "expected weak passphrase `{weak}` to be rejected"
            );
        }
        assert!(validate_passphrase("alice-winter-harbor", &["alice"]).is_err());
        assert!(validate_passphrase(GOOD_PASS, &["alice"]).is_ok());
    }

    #[test]
    fn seal_unseal_roundtrip_and_random_salts_produce_distinct_backups() {
        let sk = SecretKey::parse(TEST_SECRET_HEX).unwrap();
        let expected_nsec = encode_nsec(&sk);

        let b1 = seal_with_params(
            &expected_nsec,
            GOOD_PASS,
            &[],
            [1u8; 32],
            [2u8; 24],
            10,
            1,
            1,
        )
        .unwrap();
        let b2 = seal_with_params(
            &expected_nsec,
            GOOD_PASS,
            &[],
            [3u8; 32],
            [4u8; 24],
            10,
            1,
            1,
        )
        .unwrap();

        assert_ne!(b1.salt, b2.salt);
        assert_ne!(b1.nonce, b2.nonce);
        assert_ne!(b1.ciphertext, b2.ciphertext);
        assert_eq!(b1.npub, b2.npub);
        assert!(b1.npub.starts_with("npub1"));

        let json = serde_json::to_string(&b1).unwrap();
        assert!(!json.contains("username"));
        assert!(!json.contains(TEST_SECRET_HEX));
        assert!(!json.contains(&*expected_nsec));
        assert!(json.contains("5day4cast.com/recover"));

        assert_eq!(&*unseal(&b1, GOOD_PASS).unwrap(), &*expected_nsec);
        assert_eq!(&*unseal(&b2, GOOD_PASS).unwrap(), &*expected_nsec);
        assert!(unseal(&b1, "wrong-passphrase-that-is-long").is_err());

        // Tampering with npub fails AEAD verification.
        let mut tampered = b1.clone();
        tampered.npub = "npub1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqz6p6h2".into();
        assert!(unseal(&tampered, GOOD_PASS).is_err());
    }

    #[test]
    fn local_passphrase_verifier_checks_passphrase_without_key() {
        let v = make_verifier(GOOD_PASS, [9u8; 32], 10, 1, 1).unwrap();
        assert!(check_verifier(GOOD_PASS, &v).unwrap());
        assert!(!check_verifier("different-passphrase-999", &v).unwrap());
    }

    #[test]
    fn production_scrypt_params_are_valid_rfc7914() {
        // Validate production backup and verifier parameters explicitly so invalid
        // RFC 7914 combinations (e.g. log_n >= 16 * r) are caught immediately.
        Params::new(DEFAULT_LOG_N, DEFAULT_R, DEFAULT_P, 32).expect("valid default scrypt params");
        Params::new(VERIFIER_LOG_N, VERIFIER_R, VERIFIER_P, 32)
            .expect("valid verifier scrypt params");
    }
}
