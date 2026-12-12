#![no_main]

use coordinator_ark_escrow::{ArkAddress, EntryEscrow, RefundSwap, VtxoScript};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(addr) = ArkAddress::decode(text) {
            let encoded = addr.encode();
            let reparsed = ArkAddress::decode(&encoded)
                .expect("valid ArkAddress must round-trip through encode");
            assert_eq!(addr, reparsed);
        }
    }
    if let Ok(script) = VtxoScript::decode_tap_tree(data) {
        let _ = EntryEscrow::from_vtxo_script(&script);
        let _ = RefundSwap::from_vtxo_script(&script);
    }
});
