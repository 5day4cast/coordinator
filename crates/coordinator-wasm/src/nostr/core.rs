use super::{login::LoginKeys, CustomSigner, NostrError, SignerType};
use ::nostr::nips::nip01::Metadata;
use ::nostr::{
    hashes::{sha256::Hash as Sha256Hash, Hash},
    prelude::*,
    Event, EventBuilder, Keys, Kind, PublicKey, SecretKey,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::Serialize;
use std::str::FromStr;
use zeroize::Zeroizing;

#[cfg(target_arch = "wasm32")]
use nostr_browser_signer::BrowserSigner;

/// The watch party's chat message kind: NIP-29 names kind 9 a group chat
/// message, and carries its group in an `h` tag. The chat relay accepts this
/// kind and kind 5 only.
pub const CHAT_MESSAGE_KIND: u16 = 9;

/// Longest chat message, in characters. The chat relay bounds an event's bytes
/// as well, so it refuses a client that ignores this.
pub const MAX_CHAT_MESSAGE_CHARS: usize = 1000;

/// Longest room name, in characters.
const MAX_CHAT_ROOM_CHARS: usize = 64;

/// How far ahead of this browser's clock a chat message may be stamped. The chat
/// relay refuses an event further ahead than its own `reject_future_seconds`, but
/// this gate must not depend on a relay's configuration: an unbounded
/// `created_at` reaches `new Date(...).toISOString()` on the page, which throws
/// above about 8.64e15 ms, and a far-future stamp would sort a message to the
/// bottom of every reader's view where the on-screen limit never prunes it.
const MAX_CHAT_FUTURE_SECS: u64 = 15 * 60;

/// Earliest a chat message may be stamped: 2024-01-01. Nothing older can be a
/// message in this room, and it keeps a stamp of 0 from sorting to the top for
/// good.
const MIN_CHAT_CREATED_AT: u64 = 1_704_067_200;

/// The user's Nostr identity: signs NIP-98 HTTP auth and encrypts wallet
/// backups to itself. It makes no relay connections.
#[derive(Clone, Default)]
pub struct NostrClientCore {
    pub signer: Option<CustomSigner>,
}

impl NostrClientCore {
    pub fn initialize(
        &mut self,
        signer_type: SignerType,
        private_key: Option<Zeroizing<String>>,
    ) -> Result<(), NostrError> {
        self.signer = Some(match signer_type {
            SignerType::PrivateKey => CustomSigner::Keys(match private_key {
                Some(key) => Keys::parse(key.as_str())?,
                None => Keys::generate(),
            }),
            #[cfg(target_arch = "wasm32")]
            SignerType::NIP07 => CustomSigner::BrowserSigner(BrowserSigner::new()?),
        });
        Ok(())
    }

    /// Unlock a password-sealed key (see [`LoginKeys`]).
    pub fn unlock(&mut self, login: &LoginKeys, sealed_key: &str) -> Result<(), NostrError> {
        self.signer = Some(CustomSigner::Keys(login.open(sealed_key)?));
        Ok(())
    }

    /// Seal the local key for password login. Extension signers have no local key.
    pub fn seal(&self, login: &LoginKeys) -> Result<String, NostrError> {
        Ok(login.seal(self.local_secret_key()?)?)
    }

    fn local_secret_key(&self) -> Result<&SecretKey, NostrError> {
        match &self.signer {
            Some(CustomSigner::Keys(keys)) => Ok(keys.secret_key()),
            #[cfg(target_arch = "wasm32")]
            Some(CustomSigner::BrowserSigner(_)) => Err(NostrError::NoLocalKey),
            None => Err(NostrError::NoSigner),
        }
    }

    /// The local key as `nsec`, shown once at registration as the recovery key.
    pub fn nsec(&self) -> Result<Zeroizing<String>, NostrError> {
        let encoded = self
            .local_secret_key()?
            .to_bech32()
            .unwrap_or_else(|never| match never {});
        Ok(Zeroizing::new(encoded))
    }

    fn signer(&self) -> Result<&CustomSigner, NostrError> {
        self.signer.as_ref().ok_or(NostrError::NoSigner)
    }

    pub async fn public_key(&self) -> Result<PublicKey, NostrError> {
        Ok(self.signer()?.get_public_key().await?)
    }

    /// NIP-98 `Authorization` header. `body` must be the exact bytes sent, so
    /// the server can check the payload hash.
    pub async fn auth_header(
        &self,
        method: &str,
        url: &str,
        body: Option<&[u8]>,
    ) -> Result<String, NostrError> {
        let event = auth_event_builder(method, url, body)?
            .sign(self.signer()?)
            .await?;
        Ok(format!("Nostr {}", BASE64.encode(event.as_json())))
    }

    /// Sign a password-reset challenge, proving control of the account key.
    pub async fn sign_challenge(&self, challenge: &str) -> Result<Event, NostrError> {
        Ok(EventBuilder::new(Kind::HttpAuth, challenge)
            .sign(self.signer()?)
            .await?)
    }

    /// The event that signs the player in to another app, such as the Satchel wallet: NIP-98
    /// for a form POST to that app's handoff `url`, with `name`, when given, suggested as the
    /// username of an account it creates.
    pub async fn handoff_event(&self, url: &str, name: Option<&str>) -> Result<Event, NostrError> {
        let mut builder = auth_event_builder("POST", url, None)?;
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            builder = builder.tag(Tag::custom(TagKind::Name, [name]));
        }
        Ok(builder.sign(self.signer()?).await?)
    }

    /// The watch party's chat message: kind 9, with `room` in an `h` tag, as
    /// NIP-29 group messages carry their group. The tag holds the room, so
    /// per-competition rooms need no new kind and no migration. The page
    /// publishes the signed event to the chat relay; this client opens no
    /// connection.
    pub async fn chat_message_event(&self, room: &str, message: &str) -> Result<Event, NostrError> {
        let room = chat_room(room)?;
        let message = message.trim();
        if message.is_empty() || message.chars().count() > MAX_CHAT_MESSAGE_CHARS {
            return Err(NostrError::InvalidRequest("chat message"));
        }
        Ok(EventBuilder::new(Kind::Custom(CHAT_MESSAGE_KIND), message)
            .tag(Tag::custom(TagKind::h(), [room]))
            .sign(self.signer()?)
            .await?)
    }
}

/// One chat message the watch party may show, read from an event the relay sent.
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    /// Event id, hex: the page keys messages by it, so a relay that sends one
    /// twice does not show it twice.
    pub id: String,
    /// The author's x-only public key, hex, as the name lookup takes it.
    pub pubkey: String,
    /// The author's `npub`, shown when the coordinator knows no name for them.
    pub npub: String,
    /// Seconds since the epoch, as the author's own clock stated.
    pub created_at: u64,
    /// The message text.
    pub content: String,
}

/// The chat message in `json`, when it holds: a valid signature over its own id,
/// kind 9, and `room` in its `h` tag. Returns an error otherwise, so a relay
/// cannot attribute a message to a player who did not sign it, and cannot move
/// a message into a room it was not sent to.
pub fn read_chat_message(json: &str, room: &str) -> Result<ChatMessage, NostrError> {
    let room = chat_room(room)?;
    let event = Event::from_json(json).map_err(|_| NostrError::InvalidRequest("chat event"))?;
    // Checks the id against the event's own fields, and the signature over it.
    event
        .verify()
        .map_err(|_| NostrError::InvalidRequest("chat event signature"))?;
    if event.kind != Kind::Custom(CHAT_MESSAGE_KIND) {
        return Err(NostrError::InvalidRequest("chat event kind"));
    }
    let in_room = event
        .tags
        .iter()
        .map(Tag::as_slice)
        .any(|tag| tag.len() > 1 && tag[0] == "h" && tag[1] == room);
    if !in_room {
        return Err(NostrError::InvalidRequest("chat event room"));
    }
    let content = event.content.trim();
    if content.is_empty() || content.chars().count() > MAX_CHAT_MESSAGE_CHARS {
        return Err(NostrError::InvalidRequest("chat event content"));
    }
    let created_at = event.created_at.as_secs();
    let now = Timestamp::now().as_secs();
    if created_at < MIN_CHAT_CREATED_AT || created_at > now.saturating_add(MAX_CHAT_FUTURE_SECS) {
        return Err(NostrError::InvalidRequest("chat event time"));
    }
    Ok(ChatMessage {
        id: event.id.to_hex(),
        pubkey: event.pubkey.to_hex(),
        npub: event
            .pubkey
            .to_bech32()
            .unwrap_or_else(|never| match never {}),
        created_at,
        content: content.to_owned(),
    })
}

/// The name in `json`, a kind 0 profile event, when it holds: a valid signature,
/// kind 0, and `pubkey` as its author. NIP-24's `display_name` is preferred over
/// NIP-01's `name`, as clients show it. Returns `None` when the profile carries
/// neither, and an error when the event does not hold up.
///
/// A new Nostr-extension account has no username to be known by, so its own
/// profile is the only name it arrives with. The author check means a relay
/// cannot hand the page somebody else's profile for the key signing up.
pub fn read_profile_name(json: &str, pubkey: &str) -> Result<Option<String>, NostrError> {
    let author = PublicKey::from_hex(pubkey).map_err(|_| NostrError::InvalidRequest("pubkey"))?;
    let event = Event::from_json(json).map_err(|_| NostrError::InvalidRequest("profile event"))?;
    event
        .verify()
        .map_err(|_| NostrError::InvalidRequest("profile event signature"))?;
    if event.kind != Kind::Metadata {
        return Err(NostrError::InvalidRequest("profile event kind"));
    }
    if event.pubkey != author {
        return Err(NostrError::InvalidRequest("profile event author"));
    }
    let metadata: Metadata =
        serde_json::from_str(&event.content).map_err(|_| NostrError::InvalidRequest("profile"))?;
    let name = metadata
        .display_name
        .into_iter()
        .chain(metadata.name)
        .map(|name| name.trim().to_owned())
        .find(|name| !name.is_empty());
    Ok(name)
}

/// The `wss://` relays in `json`, a NIP-65 relay list (kind 10002), when it holds: a valid
/// signature, kind 10002, and `pubkey` as its author. Write and unmarked relays come first,
/// followed by read-only relays, deduplicated.
pub fn read_nip65_relays(json: &str, pubkey: &str) -> Result<Vec<String>, NostrError> {
    let author = PublicKey::from_hex(pubkey).map_err(|_| NostrError::InvalidRequest("pubkey"))?;
    let event =
        Event::from_json(json).map_err(|_| NostrError::InvalidRequest("relay list event"))?;
    event
        .verify()
        .map_err(|_| NostrError::InvalidRequest("relay list signature"))?;
    if event.kind != Kind::RelayList {
        return Err(NostrError::InvalidRequest("relay list kind"));
    }
    if event.pubkey != author {
        return Err(NostrError::InvalidRequest("relay list author"));
    }
    let mut write_relays = Vec::new();
    let mut read_relays = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.first().map(String::as_str) != Some("r") {
            continue;
        }
        let Some(raw) = slice.get(1).map(|s| s.trim()) else {
            continue;
        };
        let Ok(url) = nostr::Url::parse(raw) else {
            continue;
        };
        if url.scheme() != "wss" || url.host_str().is_none() {
            continue;
        }
        let Some(host) = url.host_str() else {
            continue;
        };
        let mut normalized = format!("wss://{}", host.trim_end_matches('.').to_ascii_lowercase());
        if let Some(port) = url.port() {
            if port != 443 {
                normalized.push_str(&format!(":{port}"));
            }
        }
        if url.path() != "/" || url.query().is_some() {
            normalized.push_str(url.path());
        }
        if let Some(query) = url.query() {
            normalized.push('?');
            normalized.push_str(query);
        }
        let marker = slice.get(2).map(|m| m.trim().to_ascii_lowercase());
        let target = if marker.as_deref() == Some("read") {
            &mut read_relays
        } else {
            &mut write_relays
        };
        if !target.contains(&normalized) {
            target.push(normalized);
        }
    }
    for relay in read_relays {
        if !write_relays.contains(&relay) {
            write_relays.push(relay);
        }
    }
    Ok(write_relays)
}

/// A room name the chat relay can index: lowercase ASCII, digits, `:`, `-` and
/// `_`, such as `lobby` or `competition:<uuid>`. Anything else is refused, so a
/// room name cannot carry a second tag value or whitespace.
fn chat_room(room: &str) -> Result<&str, NostrError> {
    let shaped = !room.is_empty()
        && room.chars().count() <= MAX_CHAT_ROOM_CHARS
        && room
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ':' | '-' | '_'));
    shaped
        .then_some(room)
        .ok_or(NostrError::InvalidRequest("chat room"))
}

fn auth_event_builder(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
) -> Result<EventBuilder, NostrError> {
    let method = HttpMethod::from_str(&method.to_uppercase())
        .map_err(|_| NostrError::InvalidRequest("HTTP method"))?;
    let url = Url::from_str(url).map_err(|_| NostrError::InvalidRequest("URL"))?;
    let mut http_data = HttpData::new(url, method);
    if let Some(body) = body {
        http_data = http_data.payload(Sha256Hash::hash(body));
    }

    // Event IDs exclude the signature and timestamps have one-second precision.
    // Distinguish legitimate requests for the same resource within one second.
    Ok(EventBuilder::http_auth(http_data).tag(Tag::custom(
        TagKind::Custom("request-id".into()),
        [hex::encode(rand::random::<[u8; 16]>())],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn local_signer_binds_the_http_auth_body() {
        let keys = Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
        let pubkey = keys.public_key();
        let client = NostrClientCore {
            signer: Some(CustomSigner::Keys(keys)),
        };
        let body = br#"{"invoice":"ln-test"}"#;
        let mut signing = std::pin::pin!(client.auth_header(
            "POST",
            "https://coordinator.example/payout",
            Some(body),
        ));
        // The local signer performs no I/O; exercise the boxed-future trait
        // through the same path used by the browser's private-key signer.
        let Poll::Ready(header) = signing
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("local signing unexpectedly waited for I/O");
        };
        let bytes = BASE64
            .decode(header.unwrap().strip_prefix("Nostr ").unwrap())
            .unwrap();
        let event: Event = serde_json::from_slice(&bytes).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, pubkey);
        assert_eq!(event.kind, Kind::HttpAuth);
        assert!(event.content.is_empty());
        let http = HttpData::try_from(event.tags.to_vec()).unwrap();
        assert_eq!(http.url.as_str(), "https://coordinator.example/payout");
        assert_eq!(http.method, HttpMethod::POST);
        assert_eq!(http.payload, Some(Sha256Hash::hash(body)));
        assert_ne!(
            http.payload,
            Some(Sha256Hash::hash(br#"{"invoice":"changed"}"#))
        );
    }

    #[test]
    fn handoff_events_name_the_handoff_url_and_the_suggested_username() {
        let keys = Keys::generate();
        let pubkey = keys.public_key();
        let client = NostrClientCore {
            signer: Some(CustomSigner::Keys(keys)),
        };
        let url = "https://wallet.example.org/auth/nostr/handoff";
        for name in [Some("alice"), None, Some("")] {
            let mut signing = std::pin::pin!(client.handoff_event(url, name));
            let Poll::Ready(event) = signing
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("local signing unexpectedly waited for I/O");
            };
            let event = event.unwrap();
            event.verify().unwrap();
            assert_eq!(event.pubkey, pubkey);
            assert_eq!(event.kind, Kind::HttpAuth);
            assert!(event.content.is_empty());
            let http = HttpData::try_from(event.tags.clone().to_vec()).unwrap();
            assert_eq!(http.url.as_str(), url);
            assert_eq!(http.method, HttpMethod::POST);
            assert_eq!(http.payload, None);
            let named: Vec<&[String]> = event
                .tags
                .iter()
                .map(Tag::as_slice)
                .filter(|tag| tag[0] == "name")
                .collect();
            match name.filter(|name| !name.is_empty()) {
                Some(name) => assert_eq!(named, [&["name".to_owned(), name.to_owned()][..]]),
                None => assert!(named.is_empty()),
            }
        }
    }

    /// Polls a local signer's future to completion; it performs no I/O.
    fn signed<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("local signing unexpectedly waited for I/O"),
        }
    }

    fn local_client() -> NostrClientCore {
        NostrClientCore {
            signer: Some(CustomSigner::Keys(Keys::generate())),
        }
    }

    #[test]
    fn chat_messages_carry_the_room_in_an_h_tag() {
        let client = local_client();
        let event = signed(client.chat_message_event("lobby", "  snow in Denver  ")).unwrap();
        event.verify().unwrap();
        assert_eq!(event.kind, Kind::Custom(CHAT_MESSAGE_KIND));
        // The content is trimmed, so a message of spaces cannot pass as text.
        assert_eq!(event.content, "snow in Denver");
        let rooms: Vec<&[String]> = event
            .tags
            .iter()
            .map(Tag::as_slice)
            .filter(|tag| tag[0] == "h")
            .collect();
        assert_eq!(rooms, [&["h".to_owned(), "lobby".to_owned()][..]]);
    }

    #[test]
    fn a_competition_room_needs_no_new_kind() {
        let client = local_client();
        let room = "competition:0193f3a0-0000-7000-8000-000000000000";
        let event = signed(client.chat_message_event(room, "good luck")).unwrap();
        event.verify().unwrap();
        assert_eq!(event.kind, Kind::Custom(CHAT_MESSAGE_KIND));
        assert!(event
            .tags
            .iter()
            .map(Tag::as_slice)
            .any(|tag| tag == ["h".to_owned(), room.to_owned()]));
    }

    #[test]
    fn empty_and_oversized_chat_messages_are_refused() {
        let client = local_client();
        for message in ["", "   ", "\n\t "] {
            assert!(signed(client.chat_message_event("lobby", message)).is_err());
        }
        let longest = "a".repeat(MAX_CHAT_MESSAGE_CHARS);
        assert!(signed(client.chat_message_event("lobby", &longest)).is_ok());
        let too_long = "a".repeat(MAX_CHAT_MESSAGE_CHARS + 1);
        assert!(signed(client.chat_message_event("lobby", &too_long)).is_err());
    }

    #[test]
    fn a_room_name_cannot_carry_whitespace_or_upper_case() {
        let client = local_client();
        for room in [
            "",
            "Lobby",
            "lobby room",
            "lobby\n",
            "lobby\"]",
            "competition/1",
            &"a".repeat(MAX_CHAT_ROOM_CHARS + 1),
        ] {
            assert!(
                signed(client.chat_message_event(room, "hello")).is_err(),
                "{room:?} was accepted as a room"
            );
        }
        assert!(signed(client.chat_message_event(&"a".repeat(MAX_CHAT_ROOM_CHARS), "hi")).is_ok());
    }

    #[test]
    fn a_signed_chat_message_reads_back_with_its_author() {
        let keys = Keys::generate();
        let pubkey = keys.public_key();
        let client = NostrClientCore {
            signer: Some(CustomSigner::Keys(keys)),
        };
        let event = signed(client.chat_message_event("lobby", "hail in Boulder")).unwrap();
        let message = read_chat_message(&event.as_json(), "lobby").unwrap();
        assert_eq!(message.pubkey, pubkey.to_hex());
        assert_eq!(message.npub, pubkey.to_bech32().unwrap());
        assert_eq!(message.content, "hail in Boulder");
        assert_eq!(message.id, event.id.to_hex());
    }

    #[test]
    fn a_message_stamped_outside_the_window_is_refused() {
        let keys = Keys::generate();
        let now = Timestamp::now().as_secs();
        let message = |created_at: u64| {
            EventBuilder::new(Kind::Custom(CHAT_MESSAGE_KIND), "hello")
                .tag(Tag::custom(TagKind::h(), ["lobby"]))
                .custom_created_at(Timestamp::from(created_at))
                .sign_with_keys(&keys)
                .unwrap()
                .as_json()
        };
        // Inside the window: now, and a clock a few minutes fast.
        assert!(read_chat_message(&message(now), "lobby").is_ok());
        assert!(read_chat_message(&message(now + 60), "lobby").is_ok());
        // A stamp the page would turn into an Invalid Date, and one that would
        // pin the message below every other for good.
        for refused in [0, 1, MIN_CHAT_CREATED_AT - 1, now + 3600, u64::MAX / 2] {
            assert!(
                read_chat_message(&message(refused), "lobby").is_err(),
                "{refused} was accepted"
            );
        }
    }

    #[test]
    fn a_message_from_another_room_is_refused() {
        let client = local_client();
        let event = signed(client.chat_message_event("lobby", "hello")).unwrap();
        let json = event.as_json();
        assert!(read_chat_message(&json, "lobby").is_ok());
        assert!(read_chat_message(&json, "competition:1").is_err());
    }

    #[test]
    fn a_tampered_message_is_refused() {
        let client = local_client();
        let event = signed(client.chat_message_event("lobby", "sell your picks")).unwrap();
        let mut json: serde_json::Value = serde_json::from_str(&event.as_json()).unwrap();
        // A relay that rewrites the text keeps the author's key and signature.
        json["content"] = serde_json::Value::String("buy my picks".to_owned());
        assert!(read_chat_message(&json.to_string(), "lobby").is_err());
    }

    #[test]
    fn a_message_of_another_kind_is_refused() {
        let keys = Keys::generate();
        let note = EventBuilder::new(Kind::TextNote, "hello")
            .tag(Tag::custom(TagKind::h(), ["lobby"]))
            .sign_with_keys(&keys)
            .unwrap();
        assert!(read_chat_message(&note.as_json(), "lobby").is_err());
    }

    #[test]
    fn a_message_without_a_room_tag_is_refused() {
        let keys = Keys::generate();
        let orphan = EventBuilder::new(Kind::Custom(CHAT_MESSAGE_KIND), "hello")
            .sign_with_keys(&keys)
            .unwrap();
        assert!(read_chat_message(&orphan.as_json(), "lobby").is_err());
    }

    #[test]
    fn malformed_relay_payloads_are_refused() {
        for json in ["", "{}", "not json", r#"{"kind":9}"#] {
            assert!(read_chat_message(json, "lobby").is_err(), "{json:?}");
        }
    }

    fn profile(secret: u8, content: &str) -> (String, String) {
        let keys = Keys::parse(&format!("{:064x}", secret)).unwrap();
        let event = EventBuilder::new(Kind::Metadata, content)
            .sign_with_keys(&keys)
            .unwrap();
        (event.as_json(), keys.public_key().to_hex())
    }

    #[test]
    fn a_profile_name_prefers_display_name_over_name() {
        let (json, pubkey) = profile(
            7,
            r#"{"name":"stormy","display_name":"Storm Chaser","about":"hi"}"#,
        );
        assert_eq!(
            read_profile_name(&json, &pubkey).unwrap(),
            Some("Storm Chaser".to_owned())
        );
    }

    #[test]
    fn nip65_relays_verify_signature_and_prioritize_write_wss_urls() {
        let keys = Keys::parse(&format!("{:064x}", 19)).unwrap();
        let pubkey = keys.public_key().to_hex();
        let event = EventBuilder::new(Kind::RelayList, "")
            .tags([
                Tag::parse(["r", "ws://insecure.example"]).unwrap(),
                Tag::parse(["r", "wss://read-only.example/", "read"]).unwrap(),
                Tag::parse(["r", "WSS://Write-One.Example:443/", "write"]).unwrap(),
                Tag::parse(["r", "wss://both.example"]).unwrap(),
                Tag::parse(["r", "wss://write-one.example"]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        let relays = read_nip65_relays(&event.as_json(), &pubkey).unwrap();
        assert_eq!(
            relays,
            vec![
                "wss://write-one.example",
                "wss://both.example",
                "wss://read-only.example",
            ]
        );
        let stranger = Keys::parse(&format!("{:064x}", 20))
            .unwrap()
            .public_key()
            .to_hex();
        assert!(read_nip65_relays(&event.as_json(), &stranger).is_err());

        let wrong_kind = EventBuilder::new(Kind::TextNote, "")
            .tags([Tag::parse(["r", "wss://both.example"]).unwrap()])
            .sign_with_keys(&keys)
            .unwrap();
        assert!(read_nip65_relays(&wrong_kind.as_json(), &pubkey).is_err());
    }

    #[test]
    fn a_profile_falls_back_to_name_and_then_to_nothing() {
        let (json, pubkey) = profile(8, r#"{"name":"stormy"}"#);
        assert_eq!(
            read_profile_name(&json, &pubkey).unwrap(),
            Some("stormy".to_owned())
        );
        // An empty or blank entry counts as absent, as does a profile with neither.
        for content in [
            r#"{"name":"","display_name":""}"#,
            r#"{"display_name":"   ","name":"\t"}"#,
            r#"{"about":"no name here"}"#,
            "{}",
        ] {
            let (json, pubkey) = profile(8, content);
            assert_eq!(
                read_profile_name(&json, &pubkey).unwrap(),
                None,
                "{content}"
            );
        }
    }

    #[test]
    fn another_keys_profile_is_refused() {
        let (json, _) = profile(9, r#"{"display_name":"Somebody Else"}"#);
        let stranger = Keys::parse(&format!("{:064x}", 10)).unwrap().public_key();
        assert!(read_profile_name(&json, &stranger.to_hex()).is_err());
    }

    #[test]
    fn a_tampered_or_wrong_kind_profile_is_refused() {
        let (json, pubkey) = profile(11, r#"{"display_name":"Storm Chaser"}"#);
        let mut tampered: serde_json::Value = serde_json::from_str(&json).unwrap();
        tampered["content"] = serde_json::Value::String(r#"{"display_name":"Admin"}"#.to_owned());
        assert!(read_profile_name(&tampered.to_string(), &pubkey).is_err());

        // A note, not a profile.
        let keys = Keys::parse(&format!("{:064x}", 11)).unwrap();
        let note = EventBuilder::new(Kind::TextNote, r#"{"display_name":"Storm"}"#)
            .sign_with_keys(&keys)
            .unwrap();
        assert!(read_profile_name(&note.as_json(), &pubkey).is_err());
    }

    #[test]
    fn malformed_profiles_and_pubkeys_are_refused() {
        let (json, pubkey) = profile(12, r#"{"display_name":"Storm Chaser"}"#);
        // Content that is not an object at all.
        let (bad_content, bad_pubkey) = profile(12, "not json");
        assert!(read_profile_name(&bad_content, &bad_pubkey).is_err());
        for broken in ["", "{}", "not json"] {
            assert!(read_profile_name(broken, &pubkey).is_err(), "{broken}");
        }
        assert!(read_profile_name(&json, "not a pubkey").is_err());
    }

    #[test]
    fn repeated_requests_in_the_same_second_have_unique_event_ids() {
        let keys = Keys::generate();
        let timestamp = Timestamp::from(1_000);
        for (method, body) in [("GET", None), ("POST", Some(b"{}".as_slice()))] {
            let make_event = || {
                auth_event_builder(method, "https://coordinator.example/entries", body)
                    .unwrap()
                    .custom_created_at(timestamp)
                    .sign_with_keys(&keys)
                    .unwrap()
            };
            let first = make_event();
            let second = make_event();
            assert_ne!(first.id, second.id);
            for event in [first, second] {
                event.verify().unwrap();
                assert!(event.content.is_empty());
                let data = HttpData::try_from(event.tags.to_vec()).unwrap();
                assert_eq!(data.payload, body.map(Sha256Hash::hash));
            }
        }
    }
}
