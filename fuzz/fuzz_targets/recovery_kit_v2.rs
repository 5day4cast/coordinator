#![no_main]

use coordinator_recover::nostr_min::{is_valid_wss_relay_url, Event, PublicKey, SecretKey};
use coordinator_recover::passkey::PasskeyKeyRecord;
use coordinator_recover::spec::{assemble_parts, competition_from_value, Kit};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = Kit::parse(text);
        let _ = PublicKey::parse(text);
        let _ = SecretKey::parse(text);
        let _ = is_valid_wss_relay_url(text);
    }
    if let Ok(event) = serde_json::from_slice::<Event>(data) {
        let _ = event.verify();
    }
    let _ = serde_json::from_slice::<PasskeyKeyRecord>(data);
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(data) {
        let _ = competition_from_value(val.clone());
        let _ = assemble_parts(vec![val.clone()], Some(&val));
    }
});
