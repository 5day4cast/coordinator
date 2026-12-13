#![no_main]

use bitcoin::hashes::Hash;
use bitcoin::{Amount, OutPoint, ScriptBuf, Txid};
use coordinator_ark::VirtualTxOutPoint;
use coordinator_ark_swap::api::{CreateSwap, FindSwap, IndexerPermit, MintRefund, RefundPaid};
use coordinator_ark_swap::coins::Coins;
use coordinator_ark_swap::lnd::parse_invoice_stream_line;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. coordinator-ark-swap HTTP API wire payloads (all deny_unknown_fields).
    let _ = serde_json::from_slice::<CreateSwap>(data);
    let _ = serde_json::from_slice::<FindSwap>(data);
    let _ = serde_json::from_slice::<IndexerPermit>(data);
    let _ = serde_json::from_slice::<MintRefund>(data);
    let _ = serde_json::from_slice::<RefundPaid>(data);

    // 2. LND SubscribeSingleInvoice NDJSON line parser.
    let _ = parse_invoice_stream_line(data);
    for line in data.split(|&b| b == b'\n') {
        let _ = parse_invoice_stream_line(line);
    }

    // 3. Coins::classify on arbitrary VirtualTxOutPoint lists.
    if data.len() >= 16 {
        let dust = Amount::from_sat(u64::from(u16::from_le_bytes([data[0], data[1]])));
        let now = i64::from(i32::from_le_bytes(data[2..6].try_into().unwrap()));
        let amount_sat = u64::from(u32::from_le_bytes(data[6..10].try_into().unwrap()));
        let mut vtxos = Vec::new();
        for chunk in data[10..].chunks_exact(24).take(64) {
            let mut txid_bytes = [0u8; 32];
            txid_bytes[..4].copy_from_slice(&chunk[0..4]);
            let vout = u32::from(chunk[4]);
            let sat = u64::from(u32::from_le_bytes(chunk[5..9].try_into().unwrap()));
            let created_at = i64::from(i32::from_le_bytes(chunk[9..13].try_into().unwrap()));
            let expires_at = i64::from(i32::from_le_bytes(chunk[13..17].try_into().unwrap()));
            let flags = chunk[17];
            vtxos.push(VirtualTxOutPoint {
                outpoint: OutPoint::new(Txid::from_byte_array(txid_bytes), vout),
                created_at,
                expires_at,
                amount: Amount::from_sat(sat),
                script: ScriptBuf::new(),
                is_preconfirmed: (flags & 1) != 0,
                is_swept: (flags & 2) != 0,
                is_unrolled: (flags & 4) != 0,
                is_spent: (flags & 8) != 0,
                spent_by: None,
                commitment_txids: Vec::new(),
                settled_by: None,
                ark_txid: None,
                assets: Vec::new(),
                depth: u32::from(chunk[18]),
            });
        }
        let coins = Coins::classify(&vtxos, dust, now);
        let _ = coins.spendable_sat();
        let _ = coins.recoverable_sat();
        let _ = coins.earliest_expiry();
        let _ = coins.select(amount_sat, dust.to_sat(), now, 86_400);
    }
});
