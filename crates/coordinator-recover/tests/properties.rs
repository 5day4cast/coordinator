//! Property tests for recovery kits, `newest_by_d`, and `assemble_parts`.

use coordinator_recover::nostr_min::{Event, PublicKey};
use coordinator_recover::spec::{assemble_parts, newest_by_d, Kit, KIND_APP_DATA};
use coordinator_recover::Error;
use proptest::prelude::*;
use serde_json::{json, Value};

fn sign_event(keys: &nostr::Keys, d_tag: &str, content: &str, created_at: u64) -> Event {
    let signed = nostr::EventBuilder::new(nostr::Kind::Custom(KIND_APP_DATA), content)
        .tags([nostr::Tag::identifier(d_tag)])
        .custom_created_at(nostr::Timestamp::from(created_at))
        .sign_with_keys(keys)
        .unwrap();
    serde_json::from_str(&serde_json::to_string(&signed).unwrap()).unwrap()
}

proptest! {
    #[test]
    fn kit_parse_enforces_kind_and_supported_version(
        kind in "[a-z0-9-]{1,32}",
        v in 0u32..10,
        network in "[a-z]{0,12}",
    ) {
        let doc = json!({
            "type": kind,
            "v": v,
            "network": network,
            "coordinator_pubkey": "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            "user_pubkey": "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
            "relays": ["wss://relay.example"],
        })
        .to_string();
        let parsed = Kit::parse(&doc);
        let should_accept = kind == "coordinator-recovery-kit" && (v == 1 || v == 2);
        prop_assert_eq!(parsed.is_ok(), should_accept);
        if let Ok(kit) = parsed {
            prop_assert_eq!(kit.v, v);
            prop_assert_eq!(kit.network, network);
        }
    }

    #[test]
    fn newest_by_d_is_author_scoped_newest_wins_and_idempotent(
        timestamps in prop::collection::vec(1u64..10_000, 1..=8),
        attacker_ts in 1u64..20_000,
    ) {
        let coord = nostr::Keys::generate();
        let attacker = nostr::Keys::generate();
        let coord_pk = PublicKey::parse(&coord.public_key().to_hex()).unwrap();

        let mut events: Vec<Event> = timestamps
            .iter()
            .enumerate()
            .map(|(i, &ts)| sign_event(&coord, "d-same", &format!("v{i}-{ts}"), ts))
            .collect();
        events.push(sign_event(&attacker, "d-same", "attacker", attacker_ts));

        let max_coord_ts = *timestamps.iter().max().unwrap();
        let first = newest_by_d(&events, &coord_pk);
        prop_assert_eq!(first.len(), 1);
        prop_assert_eq!(first["d-same"].pubkey, coord_pk);
        prop_assert_eq!(first["d-same"].created_at, max_coord_ts);

        // Idempotency: feeding outputs back yields the exact same map.
        let again = newest_by_d(&first.values().cloned().collect::<Vec<_>>(), &coord_pk);
        prop_assert_eq!(first, again);
    }

    #[test]
    fn assemble_parts_roundtrips_and_is_order_invariant(
        chunks in prop::collection::vec("[a-zA-Z0-9+/=]{1,16}", 1..=16),
        perm_seed in any::<u64>(),
        one_based in any::<bool>(),
    ) {
        let total = chunks.len() as u64;
        let expected_data: String = chunks.iter().cloned().collect();
        let base = u64::from(one_based);
        let mut parts: Vec<Value> = chunks
            .iter()
            .enumerate()
            .map(|(i, data)| {
                json!({
                    "type": "competition_part",
                    "part": base + i as u64,
                    "parts": total,
                    "data": data,
                })
            })
            .collect();
        let manifest = json!({
            "encoding": "gzip+base64",
            "parts": total,
        });

        // Deterministic permutation via Fisher-Yates using perm_seed.
        let mut state = perm_seed;
        for i in (1..parts.len()).rev() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = (state as usize) % (i + 1);
            parts.swap(i, j);
        }

        let joined = assemble_parts(parts.clone(), Some(&manifest)).unwrap();
        prop_assert_eq!(joined["encoding"].as_str(), Some("gzip+base64"));
        prop_assert_eq!(joined["data"].as_str(), Some(expected_data.as_str()));

        // Dropping any part fails with NotYet when total >= 2.
        if parts.len() >= 2 {
            parts.pop();
            let err = assemble_parts(parts, Some(&manifest)).unwrap_err();
            prop_assert!(matches!(err, Error::NotYet(_)));
        }
    }
}
