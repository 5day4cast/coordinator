#![no_main]

use std::str::FromStr;

use coordinator_ark_swap::config::Config;
use coordinator_ark_swap::store::{RefundState, SwapState};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = toml::from_str::<Config>(text);
        let _ = SwapState::from_str(text);
        let _ = RefundState::from_str(text);
    }
});
