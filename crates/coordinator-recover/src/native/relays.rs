//! Reading events from Nostr relays: one `REQ` per relay, every stored event up to `EOSE`.

use std::collections::HashSet;
use std::time::Duration;

use crate::nostr_min::Event;
use crate::spec;
use futures::future::join_all;
use serde::Serialize;
use serde_json::{json, Value};

use super::ws::WebSocket;

/// Relays tried when neither the recovery file nor `--relays` names any.
pub const DEFAULT_RELAYS: [&str; 4] = [
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.primal.net",
    "wss://relay.nostr.band",
];

const RELAY_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_EVENTS_PER_RELAY: usize = 256;
const MAX_BYTES_PER_RELAY: usize = 16 * 1024 * 1024;

/// Per-relay summary returned by [`fetch_detailed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelayQueryReport {
    pub relay: String,
    pub events_found: usize,
    pub error: Option<String>,
}

/// Every event matching `filters` on any of `relays`, without duplicates, and per-relay outcomes.
/// Signatures are not checked here; the caller checks what it uses.
pub async fn fetch_detailed(
    relays: &[String],
    filters: &[Value],
) -> (Vec<Event>, Vec<RelayQueryReport>) {
    let results = join_all(relays.iter().map(|relay| async move {
        let fetched = tokio::time::timeout(RELAY_TIMEOUT, fetch_one(relay, filters)).await;
        match fetched {
            Ok(Ok(found)) => (relay.clone(), Ok(found)),
            Ok(Err(e)) => (relay.clone(), Err(e)),
            Err(_) => (relay.clone(), Err("timed out".into())),
        }
    }))
    .await;
    let mut events: Vec<Event> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut reports = Vec::with_capacity(results.len());
    for (relay, result) in results {
        match result {
            Ok(found) => {
                let events_found = found.len();
                for event in found {
                    if seen.insert((event.id.clone(), event.sig.clone())) {
                        events.push(event);
                    }
                }
                reports.push(RelayQueryReport {
                    relay,
                    events_found,
                    error: None,
                });
            }
            Err(e) => reports.push(RelayQueryReport {
                relay,
                events_found: 0,
                error: Some(e),
            }),
        }
    }
    (events, reports)
}

/// Every event matching `filters` on any of `relays`, without duplicates, and the relays that
/// failed. Signatures are not checked here; the caller checks what it uses.
pub async fn fetch(relays: &[String], filters: &[Value]) -> (Vec<Event>, Vec<String>) {
    let (events, reports) = fetch_detailed(relays, filters).await;
    let failures = reports
        .into_iter()
        .filter_map(|r| r.error.map(|e| format!("{}: {e}", r.relay)))
        .collect();
    (events, failures)
}

/// Discover a player's NIP-65 relays (kind `10002`) from `index_relays`, verifying event
/// signatures and author before trusting any returned URL.
pub async fn discover_nip65_relays(
    author: &crate::nostr_min::PublicKey,
    index_relays: &[String],
    allow_loopback_ws: bool,
) -> (crate::nip65::Nip65Result, Vec<RelayQueryReport>) {
    if index_relays.is_empty() {
        return (
            crate::nip65::Nip65Result {
                relays: Vec::new(),
                found_list: false,
                created_at: None,
            },
            Vec::new(),
        );
    }
    let filter = crate::nip65::relay_list_filter(author);
    let (events, reports) = fetch_detailed(index_relays, &[filter]).await;
    let parsed = crate::nip65::extract_relays_with_policy(&events, author, allow_loopback_ws);
    (parsed, reports)
}

async fn fetch_one(relay: &str, filters: &[Value]) -> Result<Vec<Event>, String> {
    let mut socket = WebSocket::connect(relay).await?;
    let subscription = format!("recover-{}", hex::encode(rand::random::<[u8; 6]>()));
    let mut request = vec![json!("REQ"), json!(subscription)];
    request.extend(filters.iter().cloned());
    socket.send_text(&Value::Array(request).to_string()).await?;
    let mut events = Vec::new();
    let mut total_bytes = 0usize;
    while let Some(text) = socket.next_text().await? {
        total_bytes = total_bytes.saturating_add(text.len());
        if total_bytes > MAX_BYTES_PER_RELAY {
            break;
        }
        let Ok(Value::Array(message)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match message.as_slice() {
            [kind, id, event] if kind == "EVENT" && *id == subscription => {
                if let Ok(event) = serde_json::from_value::<Event>(event.clone()) {
                    events.push(event);
                    if events.len() >= MAX_EVENTS_PER_RELAY {
                        break;
                    }
                }
            }
            [kind, id, ..] if kind == "EOSE" && *id == subscription => break,
            [kind, id, reason, ..] if kind == "CLOSED" && *id == subscription => {
                return Err(format!("closed the subscription: {reason}"));
            }
            _ => {}
        }
    }
    let _ = socket
        .send_text(&json!(["CLOSE", subscription]).to_string())
        .await;
    socket.close().await;
    Ok(events)
}

/// One event a relay refused during [`publish`], with the relay's reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefusedEvent {
    pub id: String,
    pub d_tag: Option<String>,
    pub reason: String,
}

/// Per-relay summary returned by [`publish`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelayPublishReport {
    pub relay: String,
    pub accepted: usize,
    pub refused: Vec<RefusedEvent>,
    pub error: Option<String>,
}

/// Publish `events` to each relay in `relays` via NIP-01 `["EVENT", ...]` and record per relay
/// what it accepted and what it refused (with the relay's reason).
pub async fn publish(relays: &[String], events: &[Event]) -> Vec<RelayPublishReport> {
    join_all(relays.iter().map(|relay| async move {
        match tokio::time::timeout(RELAY_TIMEOUT, publish_one(relay, events)).await {
            Ok(Ok(report)) => report,
            Ok(Err(err)) => RelayPublishReport {
                relay: relay.clone(),
                accepted: 0,
                refused: Vec::new(),
                error: Some(err),
            },
            Err(_) => RelayPublishReport {
                relay: relay.clone(),
                accepted: 0,
                refused: Vec::new(),
                error: Some("timed out".into()),
            },
        }
    }))
    .await
}

async fn publish_one(relay: &str, events: &[Event]) -> Result<RelayPublishReport, String> {
    let mut socket = WebSocket::connect(relay).await?;
    let mut accepted = 0usize;
    let mut refused = Vec::new();
    for event in events {
        let d_tag = spec::tag(event, "d").map(str::to_owned);
        let msg = json!(["EVENT", event]).to_string();
        socket.send_text(&msg).await?;
        let mut got_ok = false;
        while let Some(text) = socket.next_text().await? {
            let Ok(Value::Array(frame)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            match frame.as_slice() {
                [kind, id, ok, reason, ..] if kind == "OK" && id.as_str() == Some(&event.id) => {
                    got_ok = true;
                    if ok.as_bool() == Some(true) {
                        accepted += 1;
                    } else {
                        refused.push(RefusedEvent {
                            id: event.id.clone(),
                            d_tag: d_tag.clone(),
                            reason: reason.as_str().unwrap_or("refused").to_owned(),
                        });
                    }
                    break;
                }
                [kind, id, ok] if kind == "OK" && id.as_str() == Some(&event.id) => {
                    got_ok = true;
                    if ok.as_bool() == Some(true) {
                        accepted += 1;
                    } else {
                        refused.push(RefusedEvent {
                            id: event.id.clone(),
                            d_tag: d_tag.clone(),
                            reason: "refused".to_owned(),
                        });
                    }
                    break;
                }
                _ => {}
            }
        }
        if !got_ok {
            refused.push(RefusedEvent {
                id: event.id.clone(),
                d_tag,
                reason: "relay closed connection before OK".to_owned(),
            });
            break;
        }
    }
    socket.close().await;
    Ok(RelayPublishReport {
        relay: relay.to_owned(),
        accepted,
        refused,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use bitcoin::hashes::{sha1, Hash};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_ws_frame<S: AsyncReadExt + Unpin>(stream: &mut S) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.ok()?;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let mut len = (hdr[1] & 0x7f) as usize;
        if len == 126 {
            let mut b = [0u8; 2];
            stream.read_exact(&mut b).await.ok()?;
            len = u16::from_be_bytes(b) as usize;
        } else if len == 127 {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).await.ok()?;
            len = u64::from_be_bytes(b) as usize;
        }
        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).await.ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Some((opcode, payload))
    }

    async fn write_ws_text<S: AsyncWriteExt + Unpin>(stream: &mut S, text: &str) {
        let bytes = text.as_bytes();
        let mut frame = Vec::with_capacity(bytes.len() + 10);
        frame.push(0x81);
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else if bytes.len() <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        let _ = stream.write_all(&frame).await;
    }

    async fn spawn_mock_relay(reject_kind_tag: Option<String>) -> (String, Arc<Mutex<Vec<Event>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let store: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
        let store_bg = store.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let store = store_bg.clone();
                let reject = reject_kind_tag.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let key = req
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_owned())
                        })
                        .unwrap_or_default();
                    let accept_input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                    let accept =
                        BASE64.encode(sha1::Hash::hash(accept_input.as_bytes()).as_byte_array());
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Some((opcode, payload)) = read_ws_frame(&mut stream).await {
                        if opcode == 0x8 {
                            break;
                        }
                        if opcode != 0x1 {
                            continue;
                        }
                        let Ok(Value::Array(msg)) = serde_json::from_slice::<Value>(&payload)
                        else {
                            continue;
                        };
                        match msg.as_slice() {
                            [cmd, ev_val] if cmd == "EVENT" => {
                                let Ok(ev) = serde_json::from_value::<Event>(ev_val.clone()) else {
                                    continue;
                                };
                                let refused_reason = reject.as_ref().and_then(|needle| {
                                    spec::tag(&ev, "d")
                                        .filter(|d| d.contains(needle))
                                        .map(|_| "blocked: event too large".to_owned())
                                });
                                if let Some(reason) = refused_reason {
                                    write_ws_text(
                                        &mut stream,
                                        &json!(["OK", ev.id, false, reason]).to_string(),
                                    )
                                    .await;
                                } else {
                                    let id = ev.id.clone();
                                    store.lock().unwrap().push(ev);
                                    write_ws_text(
                                        &mut stream,
                                        &json!(["OK", id, true, ""]).to_string(),
                                    )
                                    .await;
                                }
                            }
                            [cmd, sub_id, ..] if cmd == "REQ" => {
                                let filters = &msg[2..];
                                let matching: Vec<Event> = {
                                    let guard = store.lock().unwrap();
                                    guard
                                        .iter()
                                        .filter(|ev| {
                                            filters.iter().any(|f| {
                                                if let Some(kinds) = f["kinds"].as_array() {
                                                    if !kinds.iter().any(|k| {
                                                        k.as_u64() == Some(u64::from(ev.kind))
                                                    }) {
                                                        return false;
                                                    }
                                                }
                                                if let Some(authors) = f["authors"].as_array() {
                                                    let pk = ev.pubkey.to_hex();
                                                    if !authors
                                                        .iter()
                                                        .any(|a| a.as_str() == Some(pk.as_str()))
                                                    {
                                                        return false;
                                                    }
                                                }
                                                if let Some(bs) = f["#b"].as_array() {
                                                    let b = spec::tag(ev, "b");
                                                    if !bs.iter().any(|v| v.as_str() == b) {
                                                        return false;
                                                    }
                                                }
                                                if let Some(cs) = f["#c"].as_array() {
                                                    let c = spec::tag(ev, "c");
                                                    if !cs.iter().any(|v| v.as_str() == c) {
                                                        return false;
                                                    }
                                                }
                                                true
                                            })
                                        })
                                        .cloned()
                                        .collect()
                                };
                                for ev in matching {
                                    write_ws_text(
                                        &mut stream,
                                        &json!(["EVENT", sub_id, ev]).to_string(),
                                    )
                                    .await;
                                }
                                write_ws_text(&mut stream, &json!(["EOSE", sub_id]).to_string())
                                    .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        (format!("ws://127.0.0.1:{}", addr.port()), store)
    }

    #[tokio::test]
    async fn mirrored_v2_kit_records_are_enough_for_inspect_against_only_the_target_relay() {
        let kit_json = include_str!("../../tests/fixtures/v2/kit.json");
        let kit = crate::spec::Kit::parse(kit_json).unwrap();
        let events = crate::session::kit_mirror_events(&kit).unwrap();
        assert!(!events.is_empty());

        let (good_relay, _good_store) = spawn_mock_relay(None).await;
        let (picky_relay, _picky_store) = spawn_mock_relay(Some("competition:".into())).await;

        let reports = publish(&[good_relay.clone(), picky_relay.clone()], &events).await;
        assert_eq!(reports[0].accepted, events.len());
        assert!(reports[0].refused.is_empty());
        assert!(reports[0].error.is_none());

        assert!(
            !reports[1].refused.is_empty(),
            "picky relay should refuse competition event with reason"
        );
        assert!(reports[1]
            .refused
            .iter()
            .all(|r| r.reason == "blocked: event too large"));

        // Now recover from scratch against ONLY `good_relay` (no kit file, no original relay).
        let bundle: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/v1/events.json")).unwrap();
        let identity =
            crate::Identity::from_nsec(bundle["player_secret_hex"].as_str().unwrap()).unwrap();
        let mut session = crate::Session::new(identity, bitcoin::Network::Signet);
        session.set_coordinator(kit.coordinator().unwrap());

        let (player_events, failures) = fetch(
            std::slice::from_ref(&good_relay),
            &[session.player_filter().unwrap()],
        )
        .await;
        assert!(failures.is_empty());
        session.add_events(player_events);
        session.load().unwrap();
        if let Some(filter) = session.competition_filter() {
            let (comp_events, failures) = fetch(&[good_relay], &[filter]).await;
            assert!(failures.is_empty());
            session.add_events(comp_events);
            session.load().unwrap();
        }
        assert!(session.entries().count() >= 1);
        assert!(session.warnings.is_empty(), "{:?}", session.warnings);
    }

    #[tokio::test]
    async fn recovers_with_nsec_alone_via_nip65_when_records_exist_only_on_players_own_relay() {
        use bitcoin::hashes::{sha256, Hash};
        use bitcoin::key::{Keypair, Secp256k1};
        use bitcoin::secp256k1::Message;

        let kit_json = include_str!("../../tests/fixtures/v2/kit.json");
        let kit = crate::spec::Kit::parse(kit_json).unwrap();
        let events = crate::session::kit_mirror_events(&kit).unwrap();

        let bundle: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/v1/events.json")).unwrap();
        let secret_hex = bundle["player_secret_hex"].as_str().unwrap();
        let identity = crate::Identity::from_nsec(secret_hex).unwrap();
        let player_pk = identity.pubkey();

        // 1. Built-in relay has ZERO records for the player.
        let (built_in_relay, _built_in_store) = spawn_mock_relay(None).await;
        // 2. Player's own relay holds ALL recovery records.
        let (own_relay, _own_store) = spawn_mock_relay(None).await;
        let pub_reports = publish(std::slice::from_ref(&own_relay), &events).await;
        assert_eq!(pub_reports[0].accepted, events.len());

        // 3. Index relay holds the player's signed NIP-65 kind 10002 list pointing to `own_relay`,
        //    plus a forged kind 10002 event pointing to a bogus relay.
        let (index_relay, index_store) = spawn_mock_relay(None).await;
        let sk_bytes = hex::decode(secret_hex).unwrap();
        let secp = Secp256k1::new();
        let kp = Keypair::from_seckey_slice(&secp, &sk_bytes).unwrap();
        let tags = vec![vec!["r".to_string(), own_relay.clone()]];
        let created_at = 1_750_000_500u64;
        let preimage = serde_json::to_string(&json!([
            0,
            player_pk.to_hex(),
            created_at,
            crate::nip65::KIND_RELAY_LIST,
            tags,
            ""
        ]))
        .unwrap();
        let digest = sha256::Hash::hash(preimage.as_bytes());
        let sig = secp.sign_schnorr_no_aux_rand(&Message::from_digest(digest.to_byte_array()), &kp);
        let valid_nip65 = Event {
            id: hex::encode(digest.to_byte_array()),
            pubkey: player_pk,
            created_at,
            kind: crate::nip65::KIND_RELAY_LIST,
            tags,
            content: String::new(),
            sig: hex::encode(sig.serialize()),
        };
        let mut forged_nip65 = valid_nip65.clone();
        forged_nip65.id = "ff".repeat(32);
        forged_nip65.created_at += 100;
        forged_nip65.tags = vec![vec!["r".into(), "ws://127.0.0.1:1".into()]];
        forged_nip65.sig = "00".repeat(64);
        {
            let mut guard = index_store.lock().unwrap();
            guard.push(forged_nip65);
            guard.push(valid_nip65);
        }

        // 4. Discover relays in FCAST-23 order using ONLY the player's nsec + built-in + index relays.
        let (nip65, idx_reports) =
            discover_nip65_relays(&player_pk, std::slice::from_ref(&index_relay), true).await;
        assert!(nip65.found_list);
        assert_eq!(nip65.relays, vec![own_relay.clone()]);
        assert_eq!(idx_reports.len(), 1);
        assert!(idx_reports[0].error.is_none());

        let ordered = crate::nip65::merge_relays_in_order(
            std::slice::from_ref(&built_in_relay),
            &[],
            &nip65.relays,
            &[],
        );
        assert_eq!(ordered[0].url, built_in_relay);
        assert_eq!(ordered[1].url, own_relay);
        assert_eq!(ordered[1].source, crate::nip65::RelaySource::Nip65);
        let relay_urls: Vec<String> = ordered.into_iter().map(|r| r.url).collect();

        let mut session = crate::Session::new(identity, bitcoin::Network::Signet);
        let coord = kit.coordinator().unwrap();
        let warnings = crate::native::find_player(
            &mut session,
            &relay_urls,
            &[(coord, Some(bitcoin::Network::Signet))],
        )
        .await
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let load_warnings = crate::native::load(&mut session, &relay_urls)
            .await
            .unwrap();
        assert!(load_warnings.is_empty(), "{load_warnings:?}");
        assert!(session.entries().count() >= 1);
        assert!(session.warnings.is_empty(), "{:?}", session.warnings);
    }
}
