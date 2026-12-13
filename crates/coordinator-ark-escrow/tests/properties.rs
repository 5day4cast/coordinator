//! Property-based tests for `coordinator-ark-escrow` ArkAddress encoding,
//! relative timelock safety inequalities, and EntryEscrow VtxoScript round-trips.

use bitcoin::absolute::LockTime;
use bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
use bitcoin::{ScriptBuf, XOnlyPublicKey};
use coordinator_ark_escrow::{
    ArkAddress, EntryEscrow, EscrowPath, EscrowTerms, RefundSwap, RelativeTimelock, SwapTerms,
    VtxoScript, MAINNET_HRP, TESTNET_HRP,
};
use proptest::prelude::*;

fn xonly_strategy() -> impl Strategy<Value = XOnlyPublicKey> {
    any::<[u8; 32]>()
        .prop_filter_map("valid secp256k1 secret key", |bytes| {
            SecretKey::from_slice(&bytes).ok()
        })
        .prop_map(|sk| {
            let secp = Secp256k1::signing_only();
            Keypair::from_secret_key(&secp, &sk).x_only_public_key().0
        })
}

proptest! {
    #[test]
    fn ark_address_encode_decode_round_trip_and_checksum(
        is_mainnet in any::<bool>(),
        server in xonly_strategy(),
        vtxo_key in xonly_strategy(),
        corrupt_pos in 10usize..100usize,
    ) {
        let hrp = if is_mainnet { MAINNET_HRP } else { TESTNET_HRP };
        let addr = ArkAddress::new(hrp, server, vtxo_key).unwrap();
        let encoded = addr.encode();
        let decoded = ArkAddress::decode(&encoded).expect("encoded address must decode");
        prop_assert_eq!(decoded, addr);

        // Flipping one character in the data/checksum part breaks bech32m verification.
        let mut chars: Vec<char> = encoded.chars().collect();
        let idx = corrupt_pos % (chars.len() - hrp.len() - 1) + hrp.len() + 1;
        chars[idx] = if chars[idx] == 'q' { 'p' } else { 'q' };
        let corrupted: String = chars.into_iter().collect();
        prop_assert!(ArkAddress::decode(&corrupted).is_err());
    }

    #[test]
    fn unilateral_refund_delay_preserves_safety_inequalities(
        created_at in 1_700_000_000u32..=1_900_000_000u32,
        refund_offset in 0u32..=(30 * 86_400),
        exit_units in 1u32..=200u32,
    ) {
        let exit_seconds = exit_units * 512;
        let refund_at = created_at + refund_offset;
        let refund_locktime = LockTime::from_time(refund_at).unwrap();
        let exit_delay = RelativeTimelock::Seconds(exit_seconds);

        let delay = EscrowTerms::unilateral_refund_delay_for(refund_locktime, exit_delay, created_at)
            .expect("reasonable horizon must succeed");
        let RelativeTimelock::Seconds(delay_secs) = delay else {
            prop_assert!(false, "expected seconds-based relative timelock");
            unreachable!();
        };

        // Granularity: exact BIP68 512-second multiple.
        prop_assert_eq!(delay_secs % 512, 0);
        // Unilateral funding always opens strictly before unilateral refund.
        prop_assert!(delay_secs >= exit_seconds + 512);
        // Even if unrolled at `created_at`, player cannot solo-refund before `T + exit_delay`.
        prop_assert!(
            u64::from(created_at) + u64::from(delay_secs)
                >= u64::from(refund_at) + u64::from(exit_seconds)
        );
    }

    #[test]
    fn entry_escrow_round_trips_through_vtxo_script(
        player in xonly_strategy(),
        coordinator in xonly_strategy(),
        server in xonly_strategy(),
        created_at in 1_700_000_000u32..=1_850_000_000u32,
        refund_offset in 3600u32..=(14 * 86_400),
        exit_units in 1u32..=100u32,
    ) {
        prop_assume!(player != coordinator && player != server && coordinator != server);

        let refund_locktime = LockTime::from_time(created_at + refund_offset).unwrap();
        let exit_delay = RelativeTimelock::Seconds(exit_units * 512);
        let unilateral_refund_delay =
            EscrowTerms::unilateral_refund_delay_for(refund_locktime, exit_delay, created_at)
                .unwrap();

        let terms = EscrowTerms {
            player,
            coordinator,
            server,
            refund_locktime,
            exit_delay,
            unilateral_refund_delay,
        };
        let escrow = EntryEscrow::new(terms).expect("valid distinct-key terms must build");
        let parsed = EntryEscrow::from_vtxo_script(escrow.vtxo_script())
            .expect("VtxoScript must decode back to identical EntryEscrow");

        prop_assert_eq!(parsed.terms(), escrow.terms());
        prop_assert_eq!(parsed.script_pubkey(), escrow.script_pubkey());
        prop_assert_eq!(
            parsed.address(TESTNET_HRP).unwrap(),
            escrow.address(TESTNET_HRP).unwrap()
        );
        for path in EscrowPath::ALL {
            prop_assert_eq!(parsed.script(path), escrow.script(path));
            prop_assert_eq!(parsed.control_block(path), escrow.control_block(path));
        }
    }

    #[test]
    fn swap_unilateral_reclaim_delay_preserves_safety_inequalities(
        created_at in 1_700_000_000u32..=1_900_000_000u32,
        deadline_offset in 0u32..=(30 * 86_400),
        exit_units in 1u32..=200u32,
    ) {
        let exit_seconds = exit_units * 512;
        let deadline_ts = created_at + deadline_offset;
        let deadline = LockTime::from_time(deadline_ts).unwrap();
        let exit_delay = RelativeTimelock::Seconds(exit_seconds);

        let delay = SwapTerms::unilateral_reclaim_delay_for(deadline, exit_delay, created_at)
            .expect("reasonable horizon must succeed");
        let RelativeTimelock::Seconds(delay_secs) = delay else {
            prop_assert!(false, "expected seconds-based relative timelock");
            unreachable!();
        };

        prop_assert_eq!(delay_secs % 512, 0);
        prop_assert!(delay_secs >= exit_seconds + 512);
        prop_assert!(
            u64::from(created_at) + u64::from(delay_secs)
                >= u64::from(deadline_ts) + u64::from(exit_seconds)
        );
    }

    #[test]
    fn refund_swap_round_trips_through_vtxo_script_and_tap_tree(
        player in xonly_strategy(),
        swapper in xonly_strategy(),
        server in xonly_strategy(),
        payment_hash in any::<[u8; 32]>(),
        created_at in 1_700_000_000u32..=1_850_000_000u32,
        deadline_offset in 3600u32..=(14 * 86_400),
        exit_units in 1u32..=100u32,
    ) {
        prop_assume!(player != swapper && player != server && swapper != server);
        prop_assume!(payment_hash != [0u8; 32]);

        let deadline = LockTime::from_time(created_at + deadline_offset).unwrap();
        let exit_delay = RelativeTimelock::Seconds(exit_units * 512);
        let unilateral_reclaim_delay =
            SwapTerms::unilateral_reclaim_delay_for(deadline, exit_delay, created_at).unwrap();
        let terms = SwapTerms {
            player,
            swapper,
            server,
            payment_hash,
            deadline,
            exit_delay,
            unilateral_reclaim_delay,
        };
        let swap = RefundSwap::new(terms).expect("valid refund swap must build");

        let encoded = swap.vtxo_script().encode_tap_tree();
        let decoded_vtxo = VtxoScript::decode_tap_tree(&encoded).expect("tap tree must decode");
        prop_assert_eq!(&decoded_vtxo, swap.vtxo_script());
        prop_assert_eq!(decoded_vtxo.script_pubkey(), swap.script_pubkey());

        let parsed = RefundSwap::from_vtxo_script(&decoded_vtxo)
            .expect("decoded VtxoScript must rebuild identical RefundSwap");
        prop_assert_eq!(parsed.terms(), swap.terms());
        prop_assert_eq!(parsed.script_pubkey(), swap.script_pubkey());
    }

    #[test]
    fn vtxo_script_tap_tree_encode_decode_round_trips_arbitrary_leaves(
        raw_leaves in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..=80), 1..=8),
    ) {
        let scripts: Vec<ScriptBuf> = raw_leaves.into_iter().map(ScriptBuf::from_bytes).collect();
        let vtxo = VtxoScript::new(scripts).expect("non-empty leaves must build VtxoScript");
        let encoded = vtxo.encode_tap_tree();
        let decoded = VtxoScript::decode_tap_tree(&encoded).expect("encoded tap tree must decode");
        prop_assert_eq!(decoded.scripts(), vtxo.scripts());
        prop_assert_eq!(decoded.script_pubkey(), vtxo.script_pubkey());
        prop_assert_eq!(decoded.tweaked_key(), vtxo.tweaked_key());
    }
}
