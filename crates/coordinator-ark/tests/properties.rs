//! Property-based tests for `PoolFunding` invariants and `intent_fee` monotonicity.

mod common;

use ark_core::server::{FeeInfo, Info, IntentFeeInfo};
use bitcoin::hashes::Hash;
use bitcoin::{Amount, OutPoint, ScriptBuf, TxOut, Txid};
use coordinator_ark::{escrow_terms, intent_fee, EscrowInput, PoolFunding};
use coordinator_ark_escrow::EntryEscrow;
use proptest::prelude::*;

use common::*;

fn make_inputs(fixture: &Fixture, amounts: &[u64]) -> Vec<EscrowInput> {
    amounts
        .iter()
        .enumerate()
        .map(|(i, &sats)| {
            let player = keypair((i as u8) + 1);
            let terms = escrow_terms(
                &fixture.rules,
                xonly(&player),
                xonly(&fixture.coordinator),
                REFUND_AT,
                CREATED_AT,
            )
            .unwrap();
            let mut txid = [0u8; 32];
            txid[0] = (i as u8) + 1;
            txid[1] = 0xaa;
            EscrowInput {
                escrow: EntryEscrow::new(terms).unwrap(),
                outpoint: OutPoint::new(Txid::from_byte_array(txid), i as u32),
                amount: Amount::from_sat(sats),
            }
        })
        .collect()
}

fn fee_info(offchain_input: &str, onchain_output: &str) -> Info {
    let mut info = mock_info(&keypair(9));
    info.fees = Some(FeeInfo {
        intent_fee: IntentFeeInfo {
            offchain_input: Some(offchain_input.into()),
            offchain_output: Some("0.0".into()),
            onchain_input: Some("0.0".into()),
            onchain_output: Some(onchain_output.into()),
        },
        tx_fee_rate: "0".into(),
    });
    info
}

proptest! {
    #[test]
    fn pool_funding_conserves_value_and_enforces_dust(
        amounts in prop::collection::vec(330u64..=100_000, 1..=6),
        funding_sats in 0u64..=700_000,
    ) {
        let fixture = Fixture::new();
        let dust = fixture.info.dust;
        let total: u64 = amounts.iter().sum();
        let inputs = make_inputs(&fixture, &amounts);
        let funding_out = TxOut {
            value: Amount::from_sat(funding_sats),
            script_pubkey: p2tr(50),
        };

        let result = PoolFunding::new(inputs, funding_out, &fixture.rules, dust);
        let should_succeed = funding_sats >= dust.to_sat() && funding_sats <= total;
        prop_assert_eq!(result.is_ok(), should_succeed);
    }

    #[test]
    fn pool_funding_rejects_any_dust_input(
        mut amounts in prop::collection::vec(330u64..=50_000, 1..=6),
        bad_idx in any::<prop::sample::Index>(),
        sub_dust in 0u64..330,
    ) {
        let fixture = Fixture::new();
        let dust = fixture.info.dust;
        let idx = bad_idx.index(amounts.len());
        amounts[idx] = sub_dust;
        let total: u64 = amounts.iter().sum();
        let inputs = make_inputs(&fixture, &amounts);
        let funding_out = TxOut {
            value: Amount::from_sat(total.max(dust.to_sat())),
            script_pubkey: p2tr(50),
        };

        prop_assert!(PoolFunding::new(inputs, funding_out, &fixture.rules, dust).is_err());
    }

    #[test]
    fn pool_funding_rejects_duplicate_outpoints(
        amounts in prop::collection::vec(1_000u64..=50_000, 2..=6),
        src in any::<prop::sample::Index>(),
        dst in any::<prop::sample::Index>(),
    ) {
        let fixture = Fixture::new();
        let dust = fixture.info.dust;
        let mut inputs = make_inputs(&fixture, &amounts);
        let i = src.index(inputs.len());
        let mut j = dst.index(inputs.len());
        if i == j {
            j = (j + 1) % inputs.len();
        }
        inputs[j].outpoint = inputs[i].outpoint;
        let total: u64 = amounts.iter().sum();
        let funding_out = TxOut {
            value: Amount::from_sat(total),
            script_pubkey: p2tr(50),
        };

        prop_assert!(PoolFunding::new(inputs, funding_out, &fixture.rules, dust).is_err());
    }

    #[test]
    fn coordinator_fee_conserves_value_enforces_dust_and_distinct_script(
        amounts in prop::collection::vec(1_000u64..=50_000, 1..=5),
        funding_sats in 330u64..=250_000,
        fee_sats in 0u64..=100_000,
        same_script in any::<bool>(),
    ) {
        let fixture = Fixture::new();
        let dust = fixture.info.dust;
        let total: u64 = amounts.iter().sum();
        prop_assume!(funding_sats <= total);
        let inputs = make_inputs(&fixture, &amounts);
        let funding_script = p2tr(50);
        let pool = PoolFunding::new(
            inputs,
            TxOut {
                value: Amount::from_sat(funding_sats),
                script_pubkey: funding_script.clone(),
            },
            &fixture.rules,
            dust,
        )
        .unwrap();

        let fee_script: ScriptBuf = if same_script {
            funding_script
        } else {
            p2tr(60)
        };
        let res = pool.with_coordinator_fee(
            TxOut {
                value: Amount::from_sat(fee_sats),
                script_pubkey: fee_script,
            },
            dust,
        );
        let should_succeed = !same_script
            && fee_sats >= dust.to_sat()
            && funding_sats.saturating_add(fee_sats) <= total;
        prop_assert_eq!(res.is_ok(), should_succeed);
    }

    #[test]
    fn intent_fee_is_monotone_in_input_and_output_amounts(
        a1 in 0u64..=10_000_000,
        delta_in in 0u64..=10_000_000,
        o1 in 0u64..=10_000_000,
        delta_out in 0u64..=10_000_000,
        extra in 0u64..=5_000_000,
    ) {
        let a2 = a1 + delta_in;
        let o2 = o1 + delta_out;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let info = fee_info(
            "inputType == 'vtxo' && expiry - now() > 518656.0 ? amount * 0.002 : 0.0",
            "amount * 0.001",
        );

        let f_a1 = intent_fee(&info, [Amount::from_sat(a1)], now, [Amount::from_sat(o1)]).unwrap();
        let f_a2 = intent_fee(&info, [Amount::from_sat(a2)], now, [Amount::from_sat(o1)]).unwrap();
        let f_o2 = intent_fee(&info, [Amount::from_sat(a1)], now, [Amount::from_sat(o2)]).unwrap();
        let f_extra = intent_fee(
            &info,
            [Amount::from_sat(a1), Amount::from_sat(extra)],
            now,
            [Amount::from_sat(o1)],
        )
        .unwrap();

        prop_assert!(f_a1 <= f_a2);
        prop_assert!(f_a1 <= f_o2);
        prop_assert!(f_a1 <= f_extra);
    }
}
