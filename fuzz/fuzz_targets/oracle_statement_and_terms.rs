#![no_main]

use coordinator_escrow::oracle_statement::SignedStatement;
use coordinator_escrow::queued::{QueuedEntryTerms, QueuedTerms};
use dlctix::musig2::secp256k1::{Keypair, Secp256k1, SecretKey};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(signed) = serde_json::from_slice::<SignedStatement>(data) {
        let _ = signed.statement.digest();
        let secp = Secp256k1::new();
        let kp = Keypair::from_secret_key(&secp, &SecretKey::from_byte_array([7u8; 32]).unwrap());
        let (xonly, _) = kp.x_only_public_key();
        let _ = signed.verify(&xonly);
    }
    let _ = serde_json::from_slice::<QueuedTerms>(data);
    let _ = serde_json::from_slice::<QueuedEntryTerms>(data);
});
