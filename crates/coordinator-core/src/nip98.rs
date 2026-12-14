//! NIP-98 HTTP auth event construction shared between `infra` outbound clients and `api` tests.

use std::str::FromStr;

use nostr::{
    hashes::sha256::Hash as Sha256Hash,
    nips::nip98::{HttpData, HttpMethod},
    Event, EventBuilder, Keys, Tag, TagKind, Url,
};

pub async fn create_auth_event(
    method: &str,
    url: &str,
    payload_hash: Option<Sha256Hash>,
    keys: &Keys,
) -> anyhow::Result<Event> {
    let http_method = HttpMethod::from_str(method)?;
    let http_url = Url::from_str(url)?;
    let mut http_data = HttpData::new(http_url, http_method);

    if let Some(hash) = payload_hash {
        http_data = http_data.payload(hash);
    }

    Ok(EventBuilder::http_auth(http_data)
        .tag(Tag::custom(
            TagKind::Custom("request-id".into()),
            [hex::encode(rand::random::<[u8; 16]>())],
        ))
        .sign_with_keys(keys)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{hashes::Hash, Kind};

    #[tokio::test]
    async fn create_auth_event_signs_nip98_event_with_request_id_and_optional_payload() {
        let keys = Keys::generate();
        let payload = Sha256Hash::hash(b"body");
        let event = create_auth_event("POST", "https://example.com/path", Some(payload), &keys)
            .await
            .unwrap();
        assert_eq!(event.kind, Kind::HttpAuth);
        assert_eq!(event.pubkey, keys.public_key());
        assert!(event.verify().is_ok());
        let http_data = HttpData::try_from(event.tags.clone().to_vec()).unwrap();
        assert_eq!(http_data.method, HttpMethod::POST);
        assert_eq!(http_data.payload, Some(payload));
        assert!(event
            .tags
            .iter()
            .any(|tag| tag.as_slice().first().map(String::as_str) == Some("request-id")));
    }
}
