//! Reading events from Nostr relays: one `REQ` per relay, every stored event up to `EOSE`.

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

/// Every event matching `filters` on any of `relays`, without duplicates, and the relays that
/// failed. Signatures are not checked here; the caller checks what it uses.
pub async fn fetch(relays: &[String], filters: &[Value]) -> (Vec<Event>, Vec<String>) {
    let results = join_all(relays.iter().map(|relay| async move {
        let fetched = tokio::time::timeout(RELAY_TIMEOUT, fetch_one(relay, filters)).await;
        match fetched {
            Ok(result) => result.map_err(|e| format!("{relay}: {e}")),
            Err(_) => Err(format!("{relay}: timed out")),
        }
    }))
    .await;
    let mut events: Vec<Event> = Vec::new();
    let mut failures = Vec::new();
    for result in results {
        match result {
            Ok(found) => {
                for event in found {
                    if !events.iter().any(|known| known.id == event.id) {
                        events.push(event);
                    }
                }
            }
            Err(e) => failures.push(e),
        }
    }
    (events, failures)
}

async fn fetch_one(relay: &str, filters: &[Value]) -> Result<Vec<Event>, String> {
    let mut socket = WebSocket::connect(relay).await?;
    let subscription = format!("recover-{}", hex::encode(rand::random::<[u8; 6]>()));
    let mut request = vec![json!("REQ"), json!(subscription)];
    request.extend(filters.iter().cloned());
    socket.send_text(&Value::Array(request).to_string()).await?;
    let mut events = Vec::new();
    while let Some(text) = socket.next_text().await? {
        let Ok(Value::Array(message)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match message.as_slice() {
            [kind, id, event] if kind == "EVENT" && *id == subscription => {
                if let Ok(event) = serde_json::from_value::<Event>(event.clone()) {
                    events.push(event);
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
}
