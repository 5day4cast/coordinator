//! Publishing events to a Nostr relay: a WebSocket client for NIP-01's `EVENT` and `OK` only.
//!
//! The coordinator only ever sends events and reads the relay's answers, so it does not need
//! a relay pool, subscriptions or a local event database.

use anyhow::{anyhow, bail};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use nostr::Url;
use rustls::{pki_types::ServerName, ClientConfig, RootCertStore};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::TlsConnector;

/// Maximum number of player-chosen recovery relays per account.
pub const MAX_PLAYER_RELAYS: usize = 3;
/// Maximum byte length of a player-chosen relay URL.
const MAX_PLAYER_RELAY_URL_LEN: usize = 256;
/// Maximum concurrent outbound connections across all player-chosen relays.
const MAX_TOTAL_PLAYER_RELAY_CONNS: usize = 8;
/// Maximum concurrent outbound connections to any single player-chosen relay.
const MAX_CONNS_PER_PLAYER_RELAY: usize = 2;

static PLAYER_RELAY_GLOBAL_SEM: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_TOTAL_PLAYER_RELAY_CONNS)));
static PLAYER_RELAY_PER_HOST_SEMS: LazyLock<
    std::sync::Mutex<HashMap<String, Weak<tokio::sync::Semaphore>>>,
> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Canonical host:port key for per-relay connection limiting so distinct paths or query strings
/// on the same relay share one concurrency budget instead of leaking unbounded map entries.
fn relay_host_key(relay_url: &str) -> String {
    if let Ok(url) = Url::parse(relay_url) {
        if let Some(host) = url.host_str() {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            let port = url.port_or_known_default().unwrap_or(443);
            return format!("{host}:{port}");
        }
    }
    relay_url.to_ascii_lowercase()
}

fn per_relay_semaphore(relay_url: &str) -> Arc<tokio::sync::Semaphore> {
    let key = relay_host_key(relay_url);
    let mut map = PLAYER_RELAY_PER_HOST_SEMS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if map.len() >= 128 {
        map.retain(|_, weak| weak.strong_count() > 0);
    }
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONNS_PER_PLAYER_RELAY));
    map.insert(key, Arc::downgrade(&sem));
    sem
}

/// Validate and normalize a player-chosen recovery relay URL.
///
/// Enforces `wss://` only, no credentials or fragments, no local/private IP literals or
/// `.local`/`.localhost` names, and none of the coordinator's own hosts.
pub fn validate_player_relay_url(raw: &str, own_hosts: &[String]) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Relay URL cannot be empty".into());
    }
    if trimmed.len() > MAX_PLAYER_RELAY_URL_LEN {
        return Err(format!(
            "Relay URL is too long (maximum {MAX_PLAYER_RELAY_URL_LEN} characters)"
        ));
    }
    let url = Url::parse(trimmed).map_err(|_| format!("Invalid relay URL: {trimmed}"))?;
    if url.scheme() != "wss" {
        return Err(format!(
            "Only wss:// relay URLs are allowed (got {}://)",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Relay URL cannot include credentials".into());
    }
    if url.fragment().is_some() {
        return Err("Relay URL cannot include a #fragment".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Relay URL must include a host".to_string())?;
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lower.is_empty()
        || host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
    {
        return Err(format!("Relay host {host} is not a public host"));
    }
    if let Ok(ip) = host_lower
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        if !coordinator_infra::lnurl::is_public(ip) {
            return Err(format!("Relay address {host} is not a public IP address"));
        }
    }
    if is_own_host(&host_lower, own_hosts) {
        return Err(format!("Relay host {host} cannot be this site's own host"));
    }
    let mut normalized = format!("wss://{host_lower}");
    if let Some(port) = url.port() {
        if port != 443 {
            normalized.push_str(&format!(":{port}"));
        }
    }
    let path = url.path();
    if path != "/" || url.query().is_some() {
        normalized.push_str(path);
    }
    if let Some(query) = url.query() {
        normalized.push('?');
        normalized.push_str(query);
    }
    Ok(normalized)
}

fn is_own_host(host_lower: &str, own_hosts: &[String]) -> bool {
    own_hosts.iter().any(|own| {
        let own = own.trim().trim_end_matches('.').to_ascii_lowercase();
        !own.is_empty() && own == host_lower
    })
}

async fn resolve_public_addrs(
    host: &str,
    port: u16,
    own_hosts: &[String],
    wait: Duration,
) -> Result<Vec<SocketAddr>, anyhow::Error> {
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    if is_own_host(&host_lower, own_hosts) {
        bail!("relay host {host} is not allowed");
    }
    let addrs: Vec<SocketAddr> = tokio::time::timeout(wait, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| anyhow!("DNS lookup timed out for {host}"))?
        .map_err(|e| anyhow!("DNS lookup failed for {host}: {e}"))?
        .collect();
    if addrs.is_empty()
        || addrs
            .iter()
            .any(|a| !coordinator_infra::lnurl::is_public(a.ip()))
    {
        bail!("relay host {host} does not resolve to a public address");
    }
    Ok(addrs)
}

/// Largest relay message read. Answers to `EVENT` are short.
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_HANDSHAKE_BYTES: usize = 16 * 1024;

const OPCODE_CONTINUATION: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

static TLS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    Arc::new(config)
});

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// The relay's answer to each event, by event id: accepted, or its reason for refusing.
pub type RelayAnswers = HashMap<String, Result<(), String>>;

/// Send `events` (`(id, event JSON)` pairs) to the relay at `url` and wait for its `OK` to each,
/// for at most `wait` in all.
pub async fn publish(
    url: &str,
    events: &[(String, String)],
    wait: Duration,
) -> Result<RelayAnswers, anyhow::Error> {
    tokio::time::timeout(wait, async {
        let mut connection = Connection::open(url).await?;
        for (_, event) in events {
            connection
                .send(OPCODE_TEXT, format!(r#"["EVENT",{event}]"#).as_bytes())
                .await?;
        }
        let mut answers = RelayAnswers::new();
        while answers.len() < events.len() {
            let message = connection.next_text().await?;
            if let Some((id, answer)) = parse_ok(&message) {
                if events.iter().any(|(event_id, _)| *event_id == id) {
                    answers.insert(id, answer);
                }
            }
        }
        connection.close().await;
        Ok(answers)
    })
    .await
    .map_err(|_| anyhow!("no answer within {}s", wait.as_secs()))?
}

/// Publish a batch of events to a player-chosen `wss://` relay with SSRF protection (DNS
/// resolution + refusal of private/loopback/link-local/CGNAT/own hosts, connecting directly to
/// the resolved address) and per-relay + global connection caps.
pub async fn publish_to_player_relay(
    url: &str,
    events: &[(String, String)],
    wait: Duration,
    own_hosts: &[String],
) -> Result<RelayAnswers, anyhow::Error> {
    let normalized = validate_player_relay_url(url, own_hosts).map_err(anyhow::Error::msg)?;
    let relay_sem = per_relay_semaphore(&normalized);
    tokio::time::timeout(wait, async {
        // Acquire the per-relay permit BEFORE the global permit so queued requests to a single
        // slow relay cannot hold and starve global capacity for other relays.
        let _relay_permit = relay_sem
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("per-relay connection limiter closed"))?;
        let _global_permit = PLAYER_RELAY_GLOBAL_SEM
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("player relay connection limiter closed"))?;
        let mut connection = Connection::open_checked(&normalized, own_hosts, wait).await?;
        for (_, event) in events {
            connection
                .send(OPCODE_TEXT, format!(r#"["EVENT",{event}]"#).as_bytes())
                .await?;
        }
        let mut answers = RelayAnswers::new();
        while answers.len() < events.len() {
            let message = connection.next_text().await?;
            if let Some((id, answer)) = parse_ok(&message) {
                if events.iter().any(|(event_id, _)| *event_id == id) {
                    answers.insert(id, answer);
                }
            }
        }
        connection.close().await;
        Ok(answers)
    })
    .await
    .map_err(|_| anyhow!("no answer within {}s", wait.as_secs()))?
}

/// Publish a single event to a player-chosen `wss://` relay (resolving and checking public IP
/// addresses first) and read it back via `REQ` to verify the relay stores and serves it.
pub async fn publish_and_read_back(
    url: &str,
    event_id: &str,
    event_json: &str,
    wait: Duration,
    own_hosts: &[String],
) -> Result<(), String> {
    let normalized = validate_player_relay_url(url, own_hosts)?;
    let relay_sem = per_relay_semaphore(&normalized);
    tokio::time::timeout(wait, async {
        // Acquire the per-relay permit BEFORE the global permit so queued requests to a single
        // slow relay cannot hold and starve global capacity for other relays.
        let _relay_permit = relay_sem
            .acquire_owned()
            .await
            .map_err(|_| "per-relay connection limiter closed".to_string())?;
        let _global_permit = PLAYER_RELAY_GLOBAL_SEM
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "player relay connection limiter closed".to_string())?;
        let connection = Connection::open_checked(&normalized, own_hosts, wait)
            .await
            .map_err(|e| e.to_string())?;
        publish_and_read_back_conn(connection, event_id, event_json).await
    })
    .await
    .map_err(|_| format!("relay did not answer within {}s", wait.as_secs()))?
}

async fn publish_and_read_back_conn(
    mut connection: Connection,
    event_id: &str,
    event_json: &str,
) -> Result<(), String> {
    connection
        .send(OPCODE_TEXT, format!(r#"["EVENT",{event_json}]"#).as_bytes())
        .await
        .map_err(|e| format!("could not send event: {e}"))?;

    loop {
        let message = connection
            .next_text()
            .await
            .map_err(|e| format!("no OK from relay: {e}"))?;
        if let Some((id, answer)) = parse_ok(&message) {
            if id == event_id {
                if let Err(reason) = answer {
                    connection.close().await;
                    let msg = if reason.trim().is_empty() {
                        "relay refused the event".to_string()
                    } else {
                        reason
                    };
                    return Err(msg);
                }
                break;
            }
        }
    }

    let sub_id = "test-readback";
    let req = serde_json::json!(["REQ", sub_id, { "ids": [event_id], "limit": 1 }]).to_string();
    connection
        .send(OPCODE_TEXT, req.as_bytes())
        .await
        .map_err(|e| format!("could not read back event: {e}"))?;

    let mut found = false;
    loop {
        let message = connection
            .next_text()
            .await
            .map_err(|e| format!("relay closed before read-back completed: {e}"))?;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&message) else {
            continue;
        };
        let Some(fields) = value.as_array() else {
            continue;
        };
        match fields.first().and_then(|v| v.as_str()) {
            Some("EVENT") if fields.get(1).and_then(|v| v.as_str()) == Some(sub_id) => {
                if fields
                    .get(2)
                    .and_then(|ev| ev.get("id"))
                    .and_then(|v| v.as_str())
                    == Some(event_id)
                {
                    found = true;
                    break;
                }
            }
            Some("EOSE") | Some("CLOSED")
                if fields.get(1).and_then(|v| v.as_str()) == Some(sub_id) =>
            {
                break;
            }
            _ => {}
        }
    }

    let _ = connection
        .send(
            OPCODE_TEXT,
            serde_json::json!(["CLOSE", sub_id]).to_string().as_bytes(),
        )
        .await;
    connection.close().await;

    if found {
        Ok(())
    } else {
        Err("relay accepted the event but did not return it when read back".into())
    }
}

/// `["OK", <id>, <accepted>, <message>]`.
fn parse_ok(message: &str) -> Option<(String, Result<(), String>)> {
    let value: serde_json::Value = serde_json::from_str(message).ok()?;
    let fields = value.as_array()?;
    if fields.first()?.as_str()? != "OK" {
        return None;
    }
    let id = fields.get(1)?.as_str()?.to_owned();
    let accepted = fields.get(2)?.as_bool()?;
    let reason = fields
        .get(3)
        .and_then(|reason| reason.as_str())
        .unwrap_or_default();
    Some((
        id,
        if accepted {
            Ok(())
        } else {
            Err(reason.to_owned())
        },
    ))
}

struct Connection {
    stream: Box<dyn Stream>,
    /// Bytes read and not yet parsed.
    buffer: Vec<u8>,
}

impl Connection {
    async fn open(url: &str) -> Result<Self, anyhow::Error> {
        let url = Url::parse(url)?;
        let secure = match url.scheme() {
            "wss" => true,
            "ws" => false,
            scheme => bail!("relays are ws:// or wss://, not {scheme}://"),
        };
        let host = url
            .host_str()
            .ok_or_else(|| anyhow!("relay URL has no host"))?
            .to_owned();
        let default_port = if secure { 443 } else { 80 };
        let port = url.port().unwrap_or(default_port);
        let tcp = TcpStream::connect((host.as_str(), port)).await?;
        Self::finish_open(tcp, &url, host, port, secure).await
    }

    async fn open_checked(
        url: &str,
        own_hosts: &[String],
        wait: Duration,
    ) -> Result<Self, anyhow::Error> {
        let url = Url::parse(url)?;
        if url.scheme() != "wss" {
            bail!("player relays must use wss://");
        }
        let host = url
            .host_str()
            .ok_or_else(|| anyhow!("relay URL has no host"))?
            .to_owned();
        let port = url.port().unwrap_or(443);
        let addrs = resolve_public_addrs(&host, port, own_hosts, wait).await?;
        let mut last_err = None;
        let mut tcp = None;
        for addr in addrs {
            match TcpStream::connect(addr).await {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            anyhow!(
                "could not connect to {host}: {}",
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no reachable address".into())
            )
        })?;
        Self::finish_open(tcp, &url, host, port, true).await
    }

    async fn finish_open(
        tcp: TcpStream,
        url: &Url,
        host: String,
        port: u16,
        secure: bool,
    ) -> Result<Self, anyhow::Error> {
        tcp.set_nodelay(true)?;
        let stream: Box<dyn Stream> = if secure {
            let name = ServerName::try_from(host.clone())
                .map_err(|_| anyhow!("relay host {host} is not a valid TLS name"))?;
            Box::new(TlsConnector::from(TLS.clone()).connect(name, tcp).await?)
        } else {
            Box::new(tcp)
        };
        let mut connection = Self {
            stream,
            buffer: Vec::new(),
        };
        let mut target = url.path().to_owned();
        if let Some(query) = url.query() {
            target.push('?');
            target.push_str(query);
        }
        let default_port = if secure { 443 } else { 80 };
        let host_header = if port == default_port {
            host
        } else {
            format!("{host}:{port}")
        };
        connection.handshake(&target, &host_header).await?;
        Ok(connection)
    }

    async fn handshake(&mut self, target: &str, host: &str) -> Result<(), anyhow::Error> {
        let key = BASE64.encode(rand::random::<[u8; 16]>());
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        self.stream.write_all(request.as_bytes()).await?;
        self.stream.flush().await?;
        let end = loop {
            if let Some(end) = self
                .buffer
                .windows(4)
                .position(|bytes| bytes == b"\r\n\r\n")
            {
                break end;
            }
            if self.buffer.len() > MAX_HANDSHAKE_BYTES {
                bail!("relay sent no WebSocket handshake");
            }
            self.fill().await?;
        };
        let head = String::from_utf8_lossy(&self.buffer[..end]).into_owned();
        self.buffer.drain(..end + 4);
        let status = head.lines().next().unwrap_or_default();
        if status.split_whitespace().nth(1) != Some("101") {
            bail!("relay refused the WebSocket upgrade: {status}");
        }
        Ok(())
    }

    async fn fill(&mut self) -> Result<(), anyhow::Error> {
        let mut chunk = [0u8; 8192];
        let read = self.stream.read(&mut chunk).await?;
        if read == 0 {
            bail!("relay closed the connection");
        }
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(())
    }

    async fn fill_to(&mut self, len: usize) -> Result<(), anyhow::Error> {
        while self.buffer.len() < len {
            self.fill().await?;
        }
        Ok(())
    }

    /// Send one frame. A client masks every frame it sends.
    async fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<(), anyhow::Error> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        match payload.len() {
            len if len < 126 => frame.push(0x80 | len as u8),
            len if len <= usize::from(u16::MAX) => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        let mask: [u8; 4] = rand::random();
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// One frame: whether it is final, its opcode and its unmasked payload.
    async fn read_frame(&mut self) -> Result<(bool, u8, Vec<u8>), anyhow::Error> {
        self.fill_to(2).await?;
        let fin = self.buffer[0] & 0x80 != 0;
        let opcode = self.buffer[0] & 0x0f;
        let masked = self.buffer[1] & 0x80 != 0;
        let (len, mut offset) = match self.buffer[1] & 0x7f {
            126 => {
                self.fill_to(4).await?;
                (
                    u64::from(u16::from_be_bytes([self.buffer[2], self.buffer[3]])),
                    4,
                )
            }
            127 => {
                self.fill_to(10).await?;
                let bytes: [u8; 8] = self.buffer[2..10].try_into()?;
                (u64::from_be_bytes(bytes), 10)
            }
            len => (u64::from(len), 2),
        };
        if len > MAX_MESSAGE_BYTES as u64 {
            bail!("relay message of {len} bytes is too large");
        }
        let mask = if masked {
            self.fill_to(offset + 4).await?;
            let mask: [u8; 4] = self.buffer[offset..offset + 4].try_into()?;
            offset += 4;
            Some(mask)
        } else {
            None
        };
        let end = offset + len as usize;
        self.fill_to(end).await?;
        let mut payload = self.buffer[offset..end].to_vec();
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        self.buffer.drain(..end);
        Ok((fin, opcode, payload))
    }

    /// The next text message, answering pings on the way and skipping binary messages.
    async fn next_text(&mut self) -> Result<String, anyhow::Error> {
        let mut message = Vec::new();
        let mut in_binary = false;
        loop {
            let (fin, opcode, payload) = self.read_frame().await?;
            match opcode {
                OPCODE_TEXT | OPCODE_CONTINUATION if !in_binary => {
                    message.extend_from_slice(&payload);
                    if message.len() > MAX_MESSAGE_BYTES {
                        bail!("relay message is too large");
                    }
                    if fin {
                        return Ok(String::from_utf8(message)?);
                    }
                }
                OPCODE_BINARY | OPCODE_CONTINUATION => in_binary = !fin,
                OPCODE_CLOSE => bail!("relay closed the connection"),
                OPCODE_PING => self.send(OPCODE_PONG, &payload).await?,
                _ => {}
            }
        }
    }

    async fn close(mut self) {
        let _ = self.send(OPCODE_CLOSE, &1000u16.to_be_bytes()).await;
        let _ = self.stream.shutdown().await;
    }
}

#[cfg(test)]
pub(super) mod test_relay {
    //! A relay on a local port that answers every event it is sent.

    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::net::TcpListener;

    /// How the test relay answers an event.
    pub type Answer = Arc<dyn Fn(&serde_json::Value) -> Option<(bool, String)> + Send + Sync>;

    /// Serve connections until the test ends; returns the relay's `ws://` URL. `answer` decides
    /// each event's `OK`, or no answer at all.
    pub async fn spawn(answer: Answer) -> String {
        spawn_switchable(answer, Arc::new(AtomicBool::new(true))).await
    }

    /// As [`spawn`], but while `up` is false every connection is closed at once, as an
    /// unreachable relay's would fail.
    pub async fn spawn_switchable(answer: Answer, up: Arc<AtomicBool>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                if !up.load(Ordering::SeqCst) {
                    drop(socket);
                    continue;
                }
                let answer = answer.clone();
                tokio::spawn(async move {
                    let _ = serve(socket, answer).await;
                });
            }
        });
        url
    }

    async fn serve(mut socket: TcpStream, answer: Answer) -> Result<(), anyhow::Error> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            if socket.read(&mut byte).await? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        socket
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
            .await?;
        let mut connection = Connection {
            stream: Box::new(socket),
            buffer: Vec::new(),
        };
        loop {
            let (_, opcode, payload) = connection.read_frame().await?;
            if opcode == OPCODE_CLOSE {
                return Ok(());
            }
            let message: serde_json::Value = serde_json::from_slice(&payload)?;
            let event = &message[1];
            if let Some((accepted, reason)) = answer(event) {
                let id = event["id"].as_str().unwrap_or_default();
                let reply = serde_json::json!(["OK", id, accepted, reason]).to_string();
                connection
                    .send_unmasked(OPCODE_TEXT, reply.as_bytes())
                    .await?;
            }
        }
    }

    impl Connection {
        /// A server's frame, which is not masked.
        async fn send_unmasked(&mut self, opcode: u8, payload: &[u8]) -> Result<(), anyhow::Error> {
            let mut frame = vec![0x80 | opcode];
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            self.stream.write_all(&frame).await?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    #[test]
    fn validates_and_normalizes_player_relay_urls() {
        let own = vec![
            "5day4cast.com".to_string(),
            "relay.5day4cast.com".to_string(),
        ];
        assert_eq!(
            validate_player_relay_url("  WSS://Relay.Damus.IO:443/ ", &own).unwrap(),
            "wss://relay.damus.io"
        );
        assert_eq!(
            validate_player_relay_url("wss://relay.example.com:8443/nostr?v=1", &own).unwrap(),
            "wss://relay.example.com:8443/nostr?v=1"
        );
        for bad in [
            "",
            "ws://relay.damus.io",
            "https://relay.damus.io",
            "wss://user:pass@relay.damus.io",
            "wss://relay.damus.io#frag",
            "wss://localhost",
            "wss://foo.localhost",
            "wss://printer.local",
            "wss://127.0.0.1",
            "wss://10.0.0.5",
            "wss://100.64.0.1",
            "wss://169.254.169.254",
            "wss://[::1]",
            "wss://5day4cast.com",
            "wss://RELAY.5DAY4CAST.COM/",
        ] {
            assert!(
                validate_player_relay_url(bad, &own).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    async fn spawn_readback_relay(accept: bool, reason: &str, store: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let reason = reason.to_string();
        let stored: Arc<Mutex<HashMap<String, serde_json::Value>>> =
            Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let reason = reason.clone();
                let stored = stored.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        let mut byte = [0u8; 1];
                        if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                        )
                        .await;
                    let mut conn = Connection {
                        stream: Box::new(socket),
                        buffer: Vec::new(),
                    };
                    loop {
                        let Ok((_, opcode, payload)) = conn.read_frame().await else {
                            return;
                        };
                        if opcode == OPCODE_CLOSE {
                            return;
                        }
                        let Ok(msg) = serde_json::from_slice::<serde_json::Value>(&payload) else {
                            continue;
                        };
                        match msg[0].as_str() {
                            Some("EVENT") => {
                                let ev = msg[1].clone();
                                let id = ev["id"].as_str().unwrap_or_default().to_string();
                                if accept && store {
                                    stored.lock().unwrap().insert(id.clone(), ev);
                                }
                                let reply =
                                    serde_json::json!(["OK", id, accept, reason]).to_string();
                                let _ =
                                    conn.send_unmasked_test(OPCODE_TEXT, reply.as_bytes()).await;
                            }
                            Some("REQ") => {
                                let sub = msg[1].as_str().unwrap_or_default().to_string();
                                let ids: Vec<String> = msg[2]["ids"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect();
                                let matches: Vec<serde_json::Value> = {
                                    let guard = stored.lock().unwrap();
                                    ids.iter().filter_map(|id| guard.get(id).cloned()).collect()
                                };
                                for ev in matches {
                                    let frame = serde_json::json!(["EVENT", sub, ev]).to_string();
                                    let _ = conn
                                        .send_unmasked_test(OPCODE_TEXT, frame.as_bytes())
                                        .await;
                                }
                                let eose = serde_json::json!(["EOSE", sub]).to_string();
                                let _ = conn.send_unmasked_test(OPCODE_TEXT, eose.as_bytes()).await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        url
    }

    impl Connection {
        async fn send_unmasked_test(
            &mut self,
            opcode: u8,
            payload: &[u8],
        ) -> Result<(), anyhow::Error> {
            let mut frame = vec![0x80 | opcode];
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            self.stream.write_all(&frame).await?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn publish_and_read_back_checks_acceptance_and_storage() {
        let ev_id = "11".repeat(32);
        let ev_json = serde_json::json!({"id": ev_id, "kind": 30078}).to_string();

        let good = spawn_readback_relay(true, "", true).await;
        let conn = Connection::open(&good).await.unwrap();
        publish_and_read_back_conn(conn, &ev_id, &ev_json)
            .await
            .expect("accepted and stored event should verify");

        let picky = spawn_readback_relay(false, "restricted: paid relay", false).await;
        let conn = Connection::open(&picky).await.unwrap();
        let err = publish_and_read_back_conn(conn, &ev_id, &ev_json)
            .await
            .unwrap_err();
        assert_eq!(err, "restricted: paid relay");

        let forgetful = spawn_readback_relay(true, "", false).await;
        let conn = Connection::open(&forgetful).await.unwrap();
        let err = publish_and_read_back_conn(conn, &ev_id, &ev_json)
            .await
            .unwrap_err();
        assert!(err.contains("did not return it"));
    }

    #[tokio::test]
    async fn ssrf_guard_refuses_loopback_private_cgnat_link_local_and_own_hosts() {
        let own = vec!["5day4cast.com".to_string()];
        let wait = Duration::from_secs(2);
        for host in [
            "localhost",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "5day4cast.com",
        ] {
            let err = resolve_public_addrs(host, 443, &own, wait)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("not a public")
                    || err.to_string().contains("does not resolve to a public")
                    || err.to_string().contains("not allowed"),
                "unexpected error for {host}: {err}"
            );
        }
        let err = publish_to_player_relay("wss://localhost", &[], wait, &own)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not a public"));
    }

    #[test]
    fn per_relay_semaphore_canonicalizes_by_host_port_and_uses_weak_entries() {
        let s1 = per_relay_semaphore("wss://relay.example.com/path1?token=a");
        let s2 = per_relay_semaphore("wss://RELAY.EXAMPLE.COM:443/path2?token=b");
        assert!(
            Arc::ptr_eq(&s1, &s2),
            "different paths/queries on the same relay host:port must share one semaphore"
        );
        let s3 = per_relay_semaphore("wss://relay.example.com:8443/");
        assert!(!Arc::ptr_eq(&s1, &s3));
        let weak = Arc::downgrade(&s3);
        drop(s3);
        assert!(
            weak.upgrade().is_none(),
            "per-host map must not retain strong references after active tasks complete"
        );
    }
}
