#![no_main]

use coordinator_escrow::payout_witness::Reservation;
use coordinator_payout_witness::BootstrapHeader;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = serde_json::from_slice::<BootstrapHeader>(data);
    let _ = serde_json::from_slice::<Reservation>(data);
});
