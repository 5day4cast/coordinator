#![no_main]

use bitcoin::psbt::Psbt;
use coordinator_escrow::ark::{check_intent_delete_fresh, ArkEscrowSpend};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = Psbt::deserialize(data);
    if let Ok(spend) = serde_json::from_slice::<ArkEscrowSpend>(data) {
        let _ = check_intent_delete_fresh(&spend, 1_790_000_000);
    }
});
