//! NIP-65 relay list discovery (kind 10002) and ordered relay merging (FCAST-23).
//!
//! When a player has only their `nsec` and their recovery records live on a relay they chose,
//! recovery learns where to look in a fixed order:
//! 1. Built-in relays
//! 2. Relays named in the recovery file (`relays` + `player_relays`)
//! 3. The player's signed NIP-65 relay list (kind `10002`) read from a few index relays
//! 4. Relays the player typed (`--relays` or the page's relay input)

use std::collections::HashSet;

use serde::Serialize;
use serde_json::{json, Value};

use crate::nostr_min::{is_valid_wss_relay_url, Event, PublicKey};

/// NIP-65 Relay List Metadata event kind.
pub const KIND_RELAY_LIST: u16 = 10_002;

/// Well-known index relays queried for a player's NIP-65 kind `10002` relay list.
pub const DEFAULT_INDEX_RELAYS: [&str; 4] = [
    "wss://purplepag.es",
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
];

/// Maximum number of relays accepted from a single NIP-65 event so a bloated list cannot stall
/// recovery.
const MAX_NIP65_RELAYS: usize = 20;

/// Where a recovery relay URL came from, in priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelaySource {
    BuiltIn,
    RecoveryFile,
    Nip65,
    User,
}

/// One deduplicated relay URL along with where recovery learned about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredRelay {
    pub url: String,
    pub source: RelaySource,
}

/// Result of verifying and parsing NIP-65 kind `10002` events for a player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Nip65Result {
    pub relays: Vec<String>,
    pub found_list: bool,
    pub created_at: Option<u64>,
}

/// NIP-01 filter asking index relays for `author`'s NIP-65 relay list (kind `10002`).
pub fn relay_list_filter(author: &PublicKey) -> Value {
    json!({
        "authors": [author.to_hex()],
        "kinds": [KIND_RELAY_LIST],
        "limit": 10,
    })
}

/// Normalize a relay URL for deduplication (trim whitespace and trailing slashes).
pub fn normalize_relay_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

fn is_allowed_relay_url(url: &str, allow_loopback_ws: bool) -> bool {
    if is_valid_wss_relay_url(url) {
        return true;
    }
    if allow_loopback_ws {
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("ws://127.0.0.1:")
            || lower.starts_with("ws://localhost:")
            || lower.starts_with("ws://[::1]:")
        {
            return true;
        }
    }
    false
}

/// Extract verified `wss://` relay URLs from `expected_author`'s newest valid NIP-65 event.
pub fn extract_relays(events: &[Event], expected_author: &PublicKey) -> Nip65Result {
    extract_relays_with_policy(events, expected_author, false)
}

/// Like [`extract_relays`], optionally allowing loopback `ws://` URLs for local tests.
pub fn extract_relays_with_policy(
    events: &[Event],
    expected_author: &PublicKey,
    allow_loopback_ws: bool,
) -> Nip65Result {
    let mut newest: Option<&Event> = None;
    for ev in events {
        if ev.kind != KIND_RELAY_LIST {
            continue;
        }
        if ev.pubkey != *expected_author {
            continue;
        }
        if ev.verify().is_err() {
            continue;
        }
        let is_newer = match newest {
            None => true,
            Some(prev) => (ev.created_at, ev.id.as_str()) > (prev.created_at, prev.id.as_str()),
        };
        if is_newer {
            newest = Some(ev);
        }
    }

    let Some(ev) = newest else {
        return Nip65Result {
            relays: Vec::new(),
            found_list: false,
            created_at: None,
        };
    };

    let mut seen = HashSet::new();
    let mut relays = Vec::new();
    for tag in &ev.tags {
        if tag.first().map(String::as_str) != Some("r") {
            continue;
        }
        let Some(raw) = tag.get(1) else {
            continue;
        };
        let normalized = normalize_relay_url(raw);
        if !is_allowed_relay_url(&normalized, allow_loopback_ws) {
            continue;
        }
        if seen.insert(normalized.clone()) {
            relays.push(normalized);
            if relays.len() >= MAX_NIP65_RELAYS {
                break;
            }
        }
    }

    Nip65Result {
        relays,
        found_list: true,
        created_at: Some(ev.created_at),
    }
}

/// Combine relays in FCAST-23 discovery order: built-in -> recovery file -> NIP-65 -> user-typed,
/// deduplicating by normalized URL while preserving first-seen order.
pub fn merge_relays_in_order(
    built_in: &[String],
    recovery_file: &[String],
    nip65: &[String],
    user: &[String],
) -> Vec<DiscoveredRelay> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let groups = [
        (RelaySource::BuiltIn, built_in),
        (RelaySource::RecoveryFile, recovery_file),
        (RelaySource::Nip65, nip65),
        (RelaySource::User, user),
    ];
    for (source, list) in groups {
        for raw in list {
            let url = normalize_relay_url(raw);
            if url.is_empty() {
                continue;
            }
            if seen.insert(url.clone()) {
                out.push(DiscoveredRelay { url, source });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nostr_min::SecretKey;
    use bitcoin::hashes::{sha256, Hash};
    use bitcoin::key::{Keypair, Secp256k1};
    use bitcoin::secp256k1::Message;

    fn sign_event(sk_hex: &str, kind: u16, created_at: u64, tags: Vec<Vec<String>>) -> Event {
        let sk = SecretKey::parse(sk_hex).unwrap();
        let pk = sk.public_key();
        let secp = Secp256k1::new();
        let sk_bytes = hex::decode(sk_hex).unwrap();
        let kp = Keypair::from_seckey_slice(&secp, &sk_bytes).unwrap();
        let content = String::new();
        let preimage =
            serde_json::to_string(&json!([0, pk.to_hex(), created_at, kind, tags, content]))
                .unwrap();
        let digest = sha256::Hash::hash(preimage.as_bytes());
        let sig = secp.sign_schnorr_no_aux_rand(&Message::from_digest(digest.to_byte_array()), &kp);
        Event {
            id: hex::encode(digest.to_byte_array()),
            pubkey: pk,
            created_at,
            kind,
            tags,
            content,
            sig: hex::encode(sig.serialize()),
        }
    }

    #[test]
    fn picks_newest_verified_nip65_and_ignores_forged_or_foreign_events() {
        let alice_sk = "11".repeat(32);
        let bob_sk = "22".repeat(32);
        let alice_pk = SecretKey::parse(&alice_sk).unwrap().public_key();

        let older = sign_event(
            &alice_sk,
            KIND_RELAY_LIST,
            1000,
            vec![vec!["r".into(), "wss://old.example".into()]],
        );
        let newest = sign_event(
            &alice_sk,
            KIND_RELAY_LIST,
            2000,
            vec![
                vec!["r".into(), "wss://alice.example/".into(), "write".into()],
                vec!["r".into(), "wss://alice-read.example".into(), "read".into()],
                vec!["r".into(), "ws://insecure.example".into()],
                vec!["r".into(), "wss://alice.example".into()],
            ],
        );
        let mut forged = sign_event(
            &alice_sk,
            KIND_RELAY_LIST,
            9999,
            vec![vec!["r".into(), "wss://evil.example".into()]],
        );
        forged.sig = "00".repeat(64);
        let foreign = sign_event(
            &bob_sk,
            KIND_RELAY_LIST,
            9999,
            vec![vec!["r".into(), "wss://bob.example".into()]],
        );

        let res = extract_relays(&[older, forged, foreign, newest], &alice_pk);
        assert!(res.found_list);
        assert_eq!(res.created_at, Some(2000));
        assert_eq!(
            res.relays,
            vec![
                "wss://alice.example".to_string(),
                "wss://alice-read.example".to_string()
            ]
        );
    }

    #[test]
    fn merges_relays_in_exact_fcast23_order() {
        let merged = merge_relays_in_order(
            &["wss://5day4cast.com/relay/".into()],
            &[
                "wss://kit.example".into(),
                "wss://5day4cast.com/relay".into(),
            ],
            &["wss://nip65.example".into(), "wss://kit.example".into()],
            &["wss://typed.example".into(), "wss://nip65.example/".into()],
        );
        assert_eq!(
            merged,
            vec![
                DiscoveredRelay {
                    url: "wss://5day4cast.com/relay".into(),
                    source: RelaySource::BuiltIn
                },
                DiscoveredRelay {
                    url: "wss://kit.example".into(),
                    source: RelaySource::RecoveryFile
                },
                DiscoveredRelay {
                    url: "wss://nip65.example".into(),
                    source: RelaySource::Nip65
                },
                DiscoveredRelay {
                    url: "wss://typed.example".into(),
                    source: RelaySource::User
                },
            ]
        );
    }
}
