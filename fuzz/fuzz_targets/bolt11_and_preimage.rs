#![no_main]

use coordinator_ark_swap::preimages::{checked, from_hex, PreimageKey, Row};
use coordinator_escrow::escrow_lightning::{
    validate_prepared_invoice, verify_payment_preimage, LightningNetwork,
};
use libfuzzer_sys::fuzz_target;
use uuid::Uuid;

fuzz_target!(|data: &[u8]| {
    let key = PreimageKey::from_wallet_secret(&[0x42u8; 32]);
    let id = Uuid::nil();
    let hash_hex = "00".repeat(32);

    let _ = key.open(Row::Swap, id, &hash_hex, data);
    let _ = key.open(Row::Refund, id, &hash_hex, data);

    if data.len() >= 32 {
        let mut preimage = [0u8; 32];
        preimage.copy_from_slice(&data[..32]);
        let _ = checked(id, &hash_hex, &preimage);
        if let Ok(inv) = std::str::from_utf8(&data[32..]) {
            let _ = validate_prepared_invoice(inv, 100_000, LightningNetwork::Signet);
            let _ = validate_prepared_invoice(inv, 100_000, LightningNetwork::Bitcoin);
            let _ = verify_payment_preimage(inv, &preimage);
        }
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = from_hex(id, text);
    }
});
