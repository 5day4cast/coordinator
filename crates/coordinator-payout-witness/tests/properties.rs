//! Property-based tests for `coordinator-payout-witness` SQLite ledger uniqueness
//! and occupancy invariants under arbitrary reservation sequences.

use std::collections::HashMap;

use coordinator_escrow::payout_witness::{Claim, Reservation, WitnessError};
use coordinator_payout_witness::{initialize_empty, Ledger};
use proptest::prelude::*;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct Op {
    session: u8,
    user: u8,
    claim: u8,
    hash_id: u8,
    executing: bool,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    (0u8..3, 0u8..4, 0u8..3, 0u8..6, any::<bool>()).prop_map(
        |(session, user, claim, hash_id, executing)| Op {
            session,
            user,
            claim,
            hash_id,
            executing,
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn sqlite_ledger_enforces_uniqueness_and_exact_occupancy_model(
        ops in prop::collection::vec(op_strategy(), 1..25),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async move {
            // Each generated case needs an independent SQLite file. Use memory-backed
            // scratch space when available so concurrent builds do not consume the
            // ledger’s two-second connection budget during fixture setup.
            let tmp = tempfile::tempdir_in("/dev/shm")
                .or_else(|_| tempfile::tempdir())
                .unwrap();
            let db_path = tmp.path().join("witness.sqlite");
            let ledger_id = initialize_empty(&db_path, true).await.unwrap();
            let ledger = Ledger::open(&db_path).await.unwrap();

            // Reference model:
            // - payment_hashes maps hash -> (session, user, claim)
            // - released_entries maps (session, user) -> claim
            let mut hashes: HashMap<[u8; 32], (Uuid, Uuid, Uuid)> = HashMap::new();
            let mut released: HashMap<(Uuid, Uuid), Uuid> = HashMap::new();

            for op in ops {
                let session_id = Uuid::from_u128(100 + u128::from(op.session));
                let user_id = Uuid::from_u128(200 + u128::from(op.user));
                let claim_id = Uuid::from_u128(300 + u128::from(op.claim));
                let mut payment_hash = [0u8; 32];
                payment_hash[0] = op.hash_id;

                let reservation = Reservation {
                    claim: Claim {
                        session_id,
                        user_id,
                        claim_id,
                    },
                    payment_hash,
                    executing: op.executing,
                };

                let hash_conflict = hashes
                    .get(&payment_hash)
                    .is_some_and(|&(s, u, c)| (s, u, c) != (session_id, user_id, claim_id));
                let entry_conflict = released
                    .get(&(session_id, user_id))
                    .is_some_and(|&c| c != claim_id);

                let expected_conflict = hash_conflict || entry_conflict;
                let res = ledger.reserve(ledger_id, &reservation).await;

                if expected_conflict {
                    assert_eq!(res, Err(WitnessError::Conflict));
                } else {
                    hashes.entry(payment_hash).or_insert((session_id, user_id, claim_id));
                    if op.executing {
                        released.entry((session_id, user_id)).or_insert(claim_id);
                    }
                    let occ = res.expect("non-conflicting reservation must succeed");
                    assert_eq!(occ.payment_hashes, hashes.len() as u64);
                    assert_eq!(occ.released_entries, released.len() as u64);
                }
            }

            let final_occ = ledger.occupancy().await.unwrap();
            assert_eq!(final_occ.payment_hashes, hashes.len() as u64);
            assert_eq!(final_occ.released_entries, released.len() as u64);
            ledger.close().await;
        });
    }
}
