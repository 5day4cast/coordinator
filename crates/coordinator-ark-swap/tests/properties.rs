//! Property-based tests for `coordinator-ark-swap` coin selection/renewal,
//! payment state machine, funding margin conservation, invoice lattice,
//! and AES-256-GCM preimage sealing.

use std::collections::{HashMap, HashSet};

use ark_core::server::VirtualTxOutPoint;
use bitcoin::hashes::Hash;
use bitcoin::{Amount, OutPoint, ScriptBuf, Txid};
use coordinator_ark_swap::coins::{Coin, Coins, DAY_SECS};
use coordinator_ark_swap::invoices::SeenState;
use coordinator_ark_swap::lnd::InvoiceState;
use coordinator_ark_swap::preimages::{self, PreimageKey, Row};
use coordinator_ark_swap::store::{Swap, SwapState};
use coordinator_ark_swap::swap::{
    check_funded, payment_step, PaymentStep, FEE_MARGIN_SAT, PAYMENT_LISTING_GRACE_SECS,
    PAY_ATTEMPTS,
};
use proptest::prelude::*;
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn outpoint_from_seed(id: u32) -> OutPoint {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&id.to_le_bytes());
    OutPoint::new(Txid::from_byte_array(bytes), id % 8)
}

fn vtxo_strategy(now: i64) -> impl Strategy<Value = VirtualTxOutPoint> {
    (
        0u32..40u32,
        0u64..=5_000_000u64,
        -10i64..=14i64,
        1i64..=14i64,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            move |(
                id,
                sat,
                exp_days,
                life_days,
                is_spent,
                is_swept,
                is_unrolled,
                is_preconfirmed,
            )| {
                let expires_at = now + exp_days * DAY_SECS;
                let created_at = expires_at - life_days * DAY_SECS;
                VirtualTxOutPoint {
                    outpoint: outpoint_from_seed(id),
                    created_at,
                    expires_at,
                    amount: Amount::from_sat(sat),
                    script: ScriptBuf::new(),
                    is_preconfirmed,
                    is_swept,
                    is_unrolled,
                    is_spent,
                    spent_by: None,
                    commitment_txids: vec![],
                    settled_by: None,
                    ark_txid: None,
                    assets: vec![],
                    depth: 0,
                }
            },
        )
}

fn coin_strategy(now: i64) -> impl Strategy<Value = (u32, u64, i64, i64, bool)> {
    (
        0u32..1000u32,
        1u64..=500_000u64,
        -2i64..=14i64,
        1i64..=14i64,
        any::<bool>(),
    )
        .prop_map(move |(id, sat, exp_days, life_days, preconfirmed)| {
            let expires_at = now + exp_days * DAY_SECS;
            let created_at = expires_at - life_days * DAY_SECS;
            (id, sat, created_at, expires_at, preconfirmed)
        })
}

fn invoice_state_strategy() -> impl Strategy<Value = InvoiceState> {
    prop_oneof![
        Just(InvoiceState::Open),
        Just(InvoiceState::Accepted),
        Just(InvoiceState::Settled),
        Just(InvoiceState::Canceled),
    ]
}

fn state_rank(state: InvoiceState) -> u8 {
    match state {
        InvoiceState::Open => 0,
        InvoiceState::Accepted => 1,
        InvoiceState::Settled | InvoiceState::Canceled => 2,
    }
}

fn dummy_swap(pay_attempted_at: Option<i64>, pay_attempts: u32) -> Swap {
    Swap {
        id: Uuid::nil(),
        state: SwapState::PayingEscrow,
        amount_sat: 10_000,
        escrow_address: "tark1test".to_string(),
        payment_hash: "00".repeat(32),
        preimage: String::new(),
        invoice: "lnbc1test".to_string(),
        escrow_vtxo: None,
        ark_txid: None,
        error: None,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
        expires_at: 2_000_000_000,
        vtxo_lookups: 0,
        vtxo_lookup_after: None,
        vtxo_lookup_gave_up_at: None,
        pay_attempted_at,
        pay_attempts,
    }
}

proptest! {
    #[test]
    fn coins_classify_deduplicates_and_conserves_balances(
        vtxos in prop::collection::vec(vtxo_strategy(1_760_000_000), 0..40),
        dust_sat in 330u64..=2000u64,
        pay_days in 0u32..=7u32,
    ) {
        let now = 1_760_000_000;
        let dust = Amount::from_sat(dust_sat);
        let pay_secs = i64::from(pay_days) * DAY_SECS;

        let coins = Coins::classify(&vtxos, dust, now);

        // No duplicate outpoints across spendable and recoverable.
        let mut seen = HashSet::new();
        for coin in coins.spendable.iter().chain(coins.recoverable.iter()) {
            prop_assert!(seen.insert(coin.outpoint), "duplicate outpoint in Coins");
        }

        // Conservation identity: awaiting_renewal + payable == recoverable + spendable.
        let total = coins.recoverable_sat() + coins.spendable_sat();
        let payable = coins.payable_sat(now, pay_secs);
        let awaiting = coins.awaiting_renewal_sat(now, pay_secs);
        prop_assert!(payable <= coins.spendable_sat());
        prop_assert_eq!(awaiting + payable, total);

        // Every spendable coin must be >= dust and not expired.
        for coin in &coins.spendable {
            prop_assert!(coin.sat >= dust_sat);
            prop_assert!(now <= coin.expires_at);
        }
    }

    #[test]
    fn coins_select_covers_amount_and_avoids_dust_change_when_possible(
        raw in prop::collection::vec(coin_strategy(1_760_000_000), 0..25),
        amount_sat in 1u64..=2_000_000u64,
        dust_sat in 330u64..=1000u64,
        pay_days in 0u32..=5u32,
    ) {
        let now = 1_760_000_000;
        let pay_secs = i64::from(pay_days) * DAY_SECS;

        // Ensure unique outpoints.
        let mut by_op = HashMap::new();
        let mut spendable = Vec::new();
        for (i, (_, sat, created_at, expires_at, preconfirmed)) in raw.into_iter().enumerate() {
            let op = outpoint_from_seed(i as u32);
            let coin = Coin { outpoint: op, sat, created_at, expires_at, preconfirmed };
            by_op.insert(op, coin.clone());
            spendable.push(coin);
        }
        let coins = Coins { spendable, recoverable: vec![] };
        let payable_sat = coins.payable_sat(now, pay_secs);
        let payable_count = coins.payable(now, pay_secs).count();

        match coins.select(amount_sat, dust_sat, now, pay_secs) {
            None => {
                prop_assert!(payable_sat < amount_sat);
            }
            Some(selected) => {
                let unique: HashSet<OutPoint> = selected.iter().copied().collect();
                prop_assert_eq!(unique.len(), selected.len(), "selected outpoints must be distinct");

                let selected_sat: u64 = selected.iter().map(|op| by_op[op].sat).sum();
                prop_assert!(selected_sat >= amount_sat);

                // Every selected coin must actually be payable.
                for op in &selected {
                    prop_assert!(by_op[op].expires_at - now >= pay_secs);
                }

                // If change is below dust and nonzero, we must have exhausted all payable coins.
                let change = selected_sat - amount_sat;
                if change > 0 && change < dust_sat {
                    prop_assert_eq!(selected.len(), payable_count);
                }
            }
        }
    }

    #[test]
    fn coins_renewal_respects_dust_floor_and_lifetime_guard(
        raw_spend in prop::collection::vec(coin_strategy(1_760_000_000), 0..15),
        raw_rec in prop::collection::vec(coin_strategy(1_760_000_000), 0..10),
        renew_days in 1u32..=7u32,
        dust_sat in 330u64..=2000u64,
    ) {
        let now = 1_760_000_000;
        let renew_secs = i64::from(renew_days) * DAY_SECS;

        let spendable: Vec<Coin> = raw_spend
            .into_iter()
            .enumerate()
            .map(|(i, (_, sat, created_at, expires_at, preconfirmed))| Coin {
                outpoint: outpoint_from_seed(i as u32),
                sat,
                created_at,
                expires_at,
                preconfirmed,
            })
            .collect();
        let recoverable: Vec<Coin> = raw_rec
            .into_iter()
            .enumerate()
            .map(|(i, (_, sat, created_at, expires_at, preconfirmed))| Coin {
                outpoint: outpoint_from_seed(10_000 + i as u32),
                sat,
                created_at,
                expires_at,
                preconfirmed,
            })
            .collect();
        let coins = Coins { spendable, recoverable };

        if let Some(renewal) = coins.renewal(now, renew_secs, dust_sat) {
            prop_assert!(!renewal.outpoints.is_empty());
            prop_assert_eq!(renewal.outpoints.len(), renewal.recoverable + renewal.expiring);
            prop_assert!(renewal.recoverable_sat + renewal.expiring_sat >= dust_sat);
            prop_assert_eq!(renewal.recoverable, coins.recoverable.len());
            prop_assert_eq!(renewal.recoverable_sat, coins.recoverable_sat());
            prop_assert_eq!(renewal.expiring > 0, renewal.earliest_expiry.is_some());
        }
    }

    #[test]
    fn payment_step_obeys_state_machine_invariants(
        listed in any::<bool>(),
        attempted in prop::option::of(1_700_000_000i64..=1_800_000_000i64),
        delta in -300i64..=300i64,
        attempts in 0u32..=10u32,
    ) {
        let now = attempted.unwrap_or(1_750_000_000) + delta;
        let swap = dummy_swap(attempted, attempts);
        let step = payment_step(&swap, listed, now);

        if listed {
            prop_assert_eq!(step, PaymentStep::Record);
        } else {
            match attempted {
                None => prop_assert_eq!(step, PaymentStep::Pay),
                Some(t) if now < t + PAYMENT_LISTING_GRACE_SECS => {
                    prop_assert_eq!(step, PaymentStep::Wait);
                }
                Some(_) if attempts >= PAY_ATTEMPTS => {
                    prop_assert_eq!(step, PaymentStep::GiveUp);
                }
                Some(_) => {
                    prop_assert_eq!(step, PaymentStep::Pay);
                }
            }
        }
    }

    #[test]
    fn check_funded_enforces_fee_margin_and_ignores_awaiting_renewal(
        spendable in 0u64..=u64::MAX / 4,
        awaiting in 0u64..=u64::MAX / 4,
        promised in 0u64..=u64::MAX / 4,
        amount in 0u64..=u64::MAX / 4,
    ) {
        let needed = promised.saturating_add(amount).saturating_add(FEE_MARGIN_SAT);
        let res_with_awaiting = check_funded(spendable, awaiting, promised, amount);
        let res_zero_awaiting = check_funded(spendable, 0, promised, amount);
        prop_assert_eq!(res_with_awaiting.is_ok(), res_zero_awaiting.is_ok());
        prop_assert_eq!(res_with_awaiting.is_ok(), spendable >= needed);
        if let Err(unfunded) = res_with_awaiting {
            prop_assert_eq!(unfunded.spendable_sat, spendable);
            prop_assert_eq!(unfunded.awaiting_renewal_sat, awaiting);
            prop_assert_eq!(unfunded.needed_sat, needed);
        }
    }

    #[test]
    fn seen_state_lattice_is_monotone_and_terminal_absorbs(
        states in prop::collection::vec(invoice_state_strategy(), 1..30),
    ) {
        let seen = SeenState::default();
        let mut prev_rank: Option<u8> = None;
        let mut first_terminal: Option<InvoiceState> = None;

        for st in states {
            seen.record(st);
            let cur = seen.get().expect("must be Some after record");
            let rank = state_rank(cur);
            if let Some(prev) = prev_rank {
                prop_assert!(rank >= prev, "SeenState regressed from rank {prev} to {rank}");
            }
            prev_rank = Some(rank);

            if let Some(term) = first_terminal {
                prop_assert_eq!(cur, term, "terminal state must never be overwritten");
            } else if matches!(cur, InvoiceState::Settled | InvoiceState::Canceled) {
                first_terminal = Some(cur);
            }
        }
    }

    #[test]
    fn preimage_key_round_trip_and_tamper_rejection(
        secret in any::<[u8; 32]>(),
        preimage in any::<[u8; 32]>(),
        id_bytes in any::<[u8; 16]>(),
        is_swap in any::<bool>(),
        flip_idx in 0usize..60usize,
        flip_bit in 0u8..8u8,
    ) {
        let key = PreimageKey::from_wallet_secret(&secret);
        let id = Uuid::from_bytes(id_bytes);
        let hash = hex::encode(Sha256::digest(preimage));
        let row = if is_swap { Row::Swap } else { Row::Refund };
        let other_row = if is_swap { Row::Refund } else { Row::Swap };

        let sealed = key.seal(row, id, &hash, &preimage).unwrap();
        prop_assert_eq!(sealed.len(), 60);
        prop_assert_eq!(key.open(row, id, &hash, &sealed).unwrap(), preimage);
        prop_assert_eq!(
            key.stored(row, id, &hash, Some(sealed.clone()), None).unwrap(),
            Some(hex::encode(preimage))
        );

        // 1-bit tamper anywhere in nonce/ciphertext/tag fails authentication.
        let mut tampered = sealed.clone();
        tampered[flip_idx] ^= 1u8 << flip_bit;
        prop_assert!(key.open(row, id, &hash, &tampered).is_err());

        // Cross-table / cross-id / wrong-key AAD isolation.
        prop_assert!(key.open(other_row, id, &hash, &sealed).is_err());
        let mut other_id_bytes = id_bytes;
        other_id_bytes[0] ^= 1;
        prop_assert!(key.open(row, Uuid::from_bytes(other_id_bytes), &hash, &sealed).is_err());

        let mut other_secret = secret;
        other_secret[0] ^= 1;
        let other_key = PreimageKey::from_wallet_secret(&other_secret);
        prop_assert!(other_key.open(row, id, &hash, &sealed).is_err());

        // `checked` rejects any 1-bit flip in preimage.
        let mut wrong_preimage = preimage;
        wrong_preimage[0] ^= 1;
        prop_assert!(preimages::checked(id, &hash, &wrong_preimage).is_err());
    }
}
