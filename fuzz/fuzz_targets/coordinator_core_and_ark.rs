#![no_main]

use bitcoin::absolute::LockTime;
use bitcoin::hashes::Hash;
use bitcoin::key::{Keypair, Secp256k1};
use bitcoin::{Amount, OutPoint, Psbt, ScriptBuf, TxOut, Txid};
use coordinator_ark::{
    verify_server_offchain_submission, EscrowInput, OffchainSubmission, PoolFunding,
    RefundTransactions,
};
use coordinator_ark_escrow::{EntryEscrow, EscrowTerms, RelativeTimelock, ServerRules};
use coordinator_core::types::{
    CompetitionStatusKind, DataSourceConfig, MetricConfig, ObservationChoice, ObservationWindow,
    PayoutRegistrationRequest, RegistrationAssignment, ScoringConfig, Tiebreaker,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 1. coordinator-core JSON wire types.
    let _ = serde_json::from_slice::<RegistrationAssignment>(data);
    let _ = serde_json::from_slice::<PayoutRegistrationRequest>(data);
    let _ = serde_json::from_slice::<ScoringConfig>(data);
    let _ = serde_json::from_slice::<DataSourceConfig>(data);
    let _ = serde_json::from_slice::<ObservationWindow>(data);
    let _ = serde_json::from_slice::<Tiebreaker>(data);
    let _ = serde_json::from_slice::<ObservationChoice>(data);
    let _ = serde_json::from_slice::<MetricConfig>(data);
    let _ = serde_json::from_slice::<CompetitionStatusKind>(data);

    // 2. PoolFunding::new / with_coordinator_fee validation invariants.
    if data.len() >= 32 {
        let secp = Secp256k1::new();
        let xonly = |b: u8| {
            Keypair::from_seckey_slice(&secp, &[b; 32])
                .expect("valid test key")
                .x_only_public_key()
                .0
        };
        let server = xonly(3);
        let rules = ServerRules {
            signer: server,
            min_exit_delay: RelativeTimelock::Seconds(2048),
            block_timelocks_allowed: false,
        };
        let escrow = EntryEscrow::new(EscrowTerms {
            player: xonly(1),
            coordinator: xonly(2),
            server,
            refund_locktime: LockTime::from_time(1_790_000_000).expect("valid locktime"),
            exit_delay: RelativeTimelock::Seconds(2048),
            unilateral_refund_delay: RelativeTimelock::Seconds(2048 * 4),
        })
        .expect("valid escrow");

        let dust = Amount::from_sat(u64::from(u16::from_le_bytes([data[0], data[1]])));
        let amt1 = Amount::from_sat(u64::from_le_bytes(data[2..10].try_into().unwrap()));
        let amt2 = Amount::from_sat(u64::from_le_bytes(data[10..18].try_into().unwrap()));
        let funding_val = Amount::from_sat(u64::from_le_bytes(data[18..26].try_into().unwrap()));
        let fee_val = Amount::from_sat(u64::from(u32::from_le_bytes(
            data[26..30].try_into().unwrap(),
        )));
        let vout2 = u32::from(data[30] & 1);
        let same_script = (data[31] & 1) != 0;

        let inputs = vec![
            EscrowInput {
                escrow: escrow.clone(),
                outpoint: OutPoint::new(Txid::from_byte_array([0x11; 32]), 0),
                amount: amt1,
            },
            EscrowInput {
                escrow,
                outpoint: OutPoint::new(Txid::from_byte_array([0x11; 32]), vout2),
                amount: amt2,
            },
        ];
        let funding_spk = ScriptBuf::new_p2tr(&secp, xonly(4), None);
        let fee_spk = if same_script {
            funding_spk.clone()
        } else {
            ScriptBuf::new_p2tr(&secp, xonly(5), None)
        };
        if let Ok(pool) = PoolFunding::new(
            inputs,
            TxOut {
                value: funding_val,
                script_pubkey: funding_spk,
            },
            &rules,
            dust,
        ) {
            let _ = pool.with_coordinator_fee(
                TxOut {
                    value: fee_val,
                    script_pubkey: fee_spk,
                },
                dust,
            );
        }
    }

    // 3. Offchain refund submission verification on arbitrary PSBTs.
    if let Ok(psbt) = Psbt::deserialize(data) {
        let secp = Secp256k1::new();
        let server_pk = Keypair::from_seckey_slice(&secp, &[9u8; 32])
            .expect("valid test key")
            .x_only_public_key()
            .0;
        let built = RefundTransactions {
            ark: psbt.clone(),
            checkpoint: psbt.clone(),
        };
        let submitted = OffchainSubmission {
            ark_tx: psbt.clone(),
            checkpoints: vec![psbt],
        };
        let _ = verify_server_offchain_submission(server_pk, &built, &submitted);
    }
});
