use super::*;
use crate::{
    authorization::ArkEscrowPolicy,
    oracle_statement::{LineTerms, RankingOutcomes, ScoringRules, Statement},
};
use dlctix::{
    bitcoin::hashes::Hash,
    musig2::secp256k1::{Keypair, Secp256k1, SecretKey},
    secp::{Point, Scalar},
};

const ORACLE_SECRET: [u8; 32] = [7; 32];
const START: i64 = 1_790_000_000;

fn oracle_key() -> XOnlyPublicKey {
    Keypair::from_secret_key(
        &Secp256k1::new(),
        &SecretKey::from_byte_array(ORACLE_SECRET).unwrap(),
    )
    .x_only_public_key()
    .0
}

/// The oracle's full public key, whichever its parity: the oracle announces locking points with it.
fn full_oracle_key() -> Point {
    Point::from(
        SecretKey::from_byte_array(ORACLE_SECRET)
            .unwrap()
            .public_key(&Secp256k1::new()),
    )
}

#[test]
fn locking_points_do_not_depend_on_the_oracle_key_parity() {
    let signed = statement_for(&[uuid7(1), uuid7(2)]);
    for secret in 1..=8u8 {
        let full = Point::from(
            SecretKey::from_byte_array([secret; 32])
                .unwrap()
                .public_key(&Secp256k1::new()),
        );
        let even = Point::from((
            XOnlyPublicKey::from_byte_array(full.serialize_xonly()).unwrap(),
            Parity::Even,
        ));
        assert_eq!(
            signed.statement.locking_points(full),
            signed.statement.locking_points(even)
        );
    }
}

fn uuid7(n: u128) -> Uuid {
    Uuid::from_u128(0x01926f3a_0000_7000_8000_000000000000 | n)
}

fn observation() -> ObservationTerms {
    ObservationTerms {
        source: "noaa_weather".into(),
        start_observation_date: START,
        end_observation_date: START + 86_400,
        targets: vec!["KORD".into(), "KSAW".into()],
        scoring_fields: vec!["temp_high".into()],
        number_of_values_per_entry: 2,
        scoring_rules: ScoringRules::Lines,
        lines: vec![
            LineTerms {
                target: "KORD".into(),
                metric: "temp_high".into(),
                lower: -2.5,
                upper: -0.5,
                window_hours: 24,
            },
            LineTerms {
                target: "KSAW".into(),
                metric: "temp_high".into(),
                lower: -1.25,
                upper: 1.75,
                window_hours: 24,
            },
        ],
    }
}

fn terms() -> QueuedTerms {
    QueuedTerms {
        competition_id: uuid7(0xc0),
        network: Network::Signet,
        market_maker: MarketMaker {
            pubkey: Scalar::from_slice(&[3; 32]).unwrap().base_point_mul(),
        },
        oracle_pubkey: oracle_key().to_string(),
        signing_date: START + 2 * 86_400,
        expiry: (START + 3 * 86_400) as u32,
        observation: observation(),
        number_of_places_win: 1,
        multi_place_min_players: None,
        pool_rules: PoolRules::new(2, 25).unwrap(),
        stake_sats: 5_000,
        relative_locktime_block_delta: 72,
        max_fee_rate: FeeRate::from_sat_per_vb_u32(10),
        streak: None,
    }
}

fn entry(n: u128) -> QueuedEntryTerms {
    QueuedEntryTerms {
        terms: terms(),
        entry_id: uuid7(n),
        ticket_hash: [n as u8; 32],
        payout_hash: crate::payout::sha256(&[n as u8 + 100; 32]),
    }
}

fn policy(entry: &QueuedEntryTerms) -> PayoutPolicy {
    PayoutPolicy {
        automatic_lightning_address: Some("player@example.org".into()),
        allow_invoice_fallback: true,
        release_entry_key_after_payment: true,
        contract_terms: String::new(),
        ark_escrow: Some(ArkEscrowPolicy {
            escrow_tap_tree: "00".into(),
            max_fee_sats: 150,
            max_refund_fee_sats: 100,
            checkpoint_exit_script: "00".into(),
        }),
        queued_entry: Some(entry.to_json().unwrap()),
    }
}

fn statement_for(members: &[Uuid]) -> SignedStatement {
    let mut entry_ids = members.to_vec();
    entry_ids.sort_unstable();
    let statement = Statement {
        event_id: uuid7(0xe1),
        signing_date: terms().signing_date,
        expiry: terms().expiry,
        nonce_point: Scalar::from_slice(&[9; 32]).unwrap().base_point_mul(),
        outcomes: Outcomes::Ranking(RankingOutcomes {
            number_of_places_win: 1,
            entry_ids,
        }),
        terms: Terms::Observation(observation()),
    };
    crate::oracle_statement::tests::sign(statement, ORACLE_SECRET)
}

fn resign(mut signed: SignedStatement, change: impl FnOnce(&mut Statement)) -> SignedStatement {
    change(&mut signed.statement);
    crate::oracle_statement::tests::sign(signed.statement, ORACLE_SECRET)
}

#[test]
fn terms_validate_and_every_field_changes_the_digest() {
    terms().validate().unwrap();
    let digest = terms().digest().unwrap();
    assert_eq!(digest, terms().digest().unwrap());
    let changes: &[fn(&mut QueuedTerms)] = &[
        |t| t.competition_id = uuid7(0xc1),
        |t| t.stake_sats += 1,
        |t| t.expiry += 1,
        |t| t.observation.lines[0].lower = -2.0,
        |t| t.pool_rules = PoolRules::new(3, 25).unwrap(),
        |t| t.max_fee_rate = FeeRate::from_sat_per_vb_u32(11),
    ];
    for change in changes {
        let mut changed = terms();
        change(&mut changed);
        assert_ne!(changed.digest().unwrap(), digest);
    }
    let (session, scope_digest) = deposit_scope(&terms()).unwrap();
    assert_eq!(session, SessionId::from(terms().competition_id));
    assert_eq!(scope_digest, digest);

    let invalid: &[fn(&mut QueuedTerms)] = &[
        |t| t.oracle_pubkey = "zz".into(),
        |t| t.stake_sats = 0,
        |t| t.number_of_places_win = 2,
        |t| t.number_of_places_win = 0,
        |t| t.expiry = t.signing_date as u32,
        |t| t.observation.end_observation_date = t.signing_date + 1,
    ];
    for change in invalid {
        let mut changed = terms();
        change(&mut changed);
        assert!(changed.validate().is_err());
    }
}

/// Terms with the most stations, metrics and lines, each name at its longest.
fn terms_at_the_size_bounds() -> QueuedTerms {
    let name = "x".repeat(MAX_QUEUED_NAME_BYTES);
    let mut terms = terms();
    let observation = &mut terms.observation;
    observation.source = name.clone();
    observation.targets = vec![name.clone(); MAX_QUEUED_TARGETS];
    observation.scoring_fields = vec![name.clone(); MAX_QUEUED_SCORING_FIELDS];
    observation.lines = (0..MAX_QUEUED_LINES)
        .map(|_| LineTerms {
            target: name.clone(),
            metric: name.clone(),
            lower: -1.0,
            upper: 1.0,
            window_hours: 24,
        })
        .collect();
    terms
}

#[test]
fn terms_larger_than_a_pool_session_carries_are_refused() {
    terms_at_the_size_bounds().validate().unwrap();
    let larger: &[fn(&mut ObservationTerms)] = &[
        |o| o.source.push('x'),
        |o| o.targets.push("KORD".into()),
        |o| o.scoring_fields.push("temp_low".into()),
        |o| o.lines.push(o.lines[0].clone()),
        |o| o.lines[0].target.push('x'),
        |o| o.lines[0].metric.push('x'),
        // Characters JSON escapes grow in every encoding that repeats them.
        |o| o.targets[0] = "KORD\"".into(),
        |o| o.lines[0].target = "KORD\\".into(),
        |o| o.scoring_fields[0] = "temp\nhigh".into(),
    ];
    for change in larger {
        let mut changed = terms_at_the_size_bounds();
        change(&mut changed.observation);
        assert!(changed.validate().is_err());
    }
}

#[test]
fn a_queued_policy_names_no_contract_and_needs_an_escrow() {
    let entry = entry(1);
    let policy = policy(&entry);
    assert_eq!(
        QueuedEntryTerms::from_policy(&policy).unwrap(),
        Some(entry.clone())
    );
    assert!(matches!(
        EntryConsent::from_policy(&policy).unwrap(),
        EntryConsent::Queued(_)
    ));
    assert!(crate::payout::ContractAuthorization::from_policy(&policy).is_err());

    let mut with_contract = policy.clone();
    with_contract.contract_terms = "{}".into();
    assert!(EntryConsent::from_policy(&with_contract).is_err());
    let mut without_escrow = policy.clone();
    without_escrow.ark_escrow = None;
    assert!(EntryConsent::from_policy(&without_escrow).is_err());
    let mut without_consent = policy.clone();
    without_consent.release_entry_key_after_payment = false;
    assert!(EntryConsent::from_policy(&without_consent).is_err());
    let mut unknown = serde_json::to_value(&entry).unwrap();
    unknown["seat"] = 3.into();
    let mut unknown_field = policy;
    unknown_field.queued_entry = Some(unknown.to_string());
    assert!(EntryConsent::from_policy(&unknown_field).is_err());
}

#[test]
fn a_policy_without_the_field_serializes_as_before() {
    let policy = PayoutPolicy {
        automatic_lightning_address: None,
        allow_invoice_fallback: true,
        release_entry_key_after_payment: true,
        contract_terms: "{}".into(),
        ark_escrow: None,
        queued_entry: None,
    };
    assert_eq!(
        serde_json::to_string(&policy).unwrap(),
        r#"{"automatic_lightning_address":null,"allow_invoice_fallback":true,"release_entry_key_after_payment":true,"contract_terms":"{}"}"#
    );
}

#[test]
fn pool_evidence_recomputes_the_members_from_the_seed() {
    let tickets: Vec<Uuid> = (1..=30).map(uuid7).collect();
    let block_hash = BlockHash::from_byte_array([5; 32]);
    let rules = PoolRules::new(2, 25).unwrap();
    let pools::Formation::Pools { pools, .. } =
        pools::form(&rules, terms().competition_id, &tickets, &block_hash).unwrap()
    else {
        panic!("30 tickets form pools");
    };
    assert_eq!(pools.len(), 2);
    for (index, pool) in pools.iter().enumerate() {
        let evidence = DepositEvidence::Pool {
            competition_id: terms().competition_id,
            tickets: tickets.iter().rev().copied().collect(),
            block_hash,
            pool_index: index,
        };
        let decoded = DepositEvidence::decode(&evidence.encode().unwrap()).unwrap();
        let mut expected = pool.clone();
        expected.sort_unstable();
        assert_eq!(decoded.pool_members(&rules).unwrap(), Some(expected));
    }
    let missing = DepositEvidence::Pool {
        competition_id: terms().competition_id,
        tickets: tickets.clone(),
        block_hash,
        pool_index: 2,
    };
    assert!(missing.pool_members(&rules).is_err());
    let too_few = DepositEvidence::Pool {
        competition_id: terms().competition_id,
        tickets: tickets[..1].to_vec(),
        block_hash,
        pool_index: 0,
    };
    assert!(too_few.pool_members(&rules).is_err());
    let refund = DepositEvidence::Refund {
        competition_id: terms().competition_id,
    };
    assert_eq!(refund.pool_members(&rules).unwrap(), None);
    assert!(DepositEvidence::decode(br#"{"kind":"pool"}"#).is_err());
}

#[test]
fn payouts_follow_the_oracle_outcome_order() {
    let payouts = pool_payouts(3, 1).unwrap();
    assert_eq!(payouts.len(), 5);
    assert_eq!(
        payouts[&Outcome::Attestation(1)],
        BTreeMap::from([(1, 100)])
    );
    let equal: PayoutWeights = (0..3).map(|index| (index, 1)).collect();
    assert_eq!(payouts[&Outcome::Attestation(3)], equal);
    assert_eq!(payouts[&Outcome::Expiry], equal);
    assert!(pool_payouts(1, 1).is_err());
    assert!(pool_payouts(26, 1).is_err());
}

#[test]
fn a_pool_member_gets_the_contract_the_statement_fixes() {
    let members = [uuid7(3), uuid7(1), uuid7(2)];
    let signed = statement_for(&members);
    let entry = entry(2);
    let terms = pool_authorization(&entry, &members, &signed).unwrap();
    assert_eq!(terms.competition_id, signed.statement.event_id);
    assert_eq!(terms.entry_id, entry.entry_id);
    assert_eq!(terms.player_index, 1);
    assert_eq!(terms.player_count, 3);
    assert_eq!(terms.funding_value, Amount::from_sat(15_000));
    assert_eq!(terms.ticket_hash, entry.ticket_hash);
    assert_eq!(terms.payout_hash, entry.payout_hash);
    assert_eq!(
        terms.event.locking_points,
        signed.statement.locking_points(full_oracle_key())
    );
    assert_eq!(terms.event.expiry, Some(entry.terms.expiry));
    assert_eq!(terms.outcome_payouts, pool_payouts(3, 1).unwrap());
    let mut policy_terms = policy(&entry);
    policy_terms.queued_entry = None;
    policy_terms.contract_terms = serde_json::to_string(&terms).unwrap();
    // The derived terms are valid concrete consent.
    crate::payout::ContractAuthorization::from_policy(&policy_terms).unwrap();
}

#[test]
fn a_pool_statement_that_differs_from_the_template_is_refused() {
    let members = [uuid7(1), uuid7(2), uuid7(3)];
    let entry = entry(2);
    let signed = statement_for(&members);
    pool_authorization(&entry, &members, &signed).unwrap();

    // Another key signed it.
    let forged = crate::oracle_statement::tests::sign(signed.statement.clone(), [8; 32]);
    assert!(pool_authorization(&entry, &members, &forged).is_err());
    // Changed after signing.
    let mut tampered = signed.clone();
    tampered.statement.nonce_point = Point::generator();
    assert!(pool_authorization(&entry, &members, &tampered).is_err());

    let changes: &[fn(&mut Statement)] = &[
        |s| s.event_id = uuid7(0xc0),
        |s| s.signing_date += 1,
        |s| s.expiry += 1,
        |s| match &mut s.terms {
            Terms::Observation(terms) => terms.lines[1].upper = 2.0,
            Terms::Streak(_) => panic!("expected observation terms"),
        },
        |s| match &mut s.terms {
            Terms::Observation(terms) => terms.targets.reverse(),
            Terms::Streak(_) => panic!("expected observation terms"),
        },
        |s| match &mut s.outcomes {
            Outcomes::Ranking(ranking) => ranking.number_of_places_win = 2,
        },
        |s| match &mut s.outcomes {
            Outcomes::Ranking(ranking) => ranking.entry_ids.swap(0, 1),
        },
        |s| match &mut s.outcomes {
            Outcomes::Ranking(ranking) => ranking.entry_ids[2] = uuid7(9),
        },
    ];
    for change in changes {
        let changed = resign(signed.clone(), change);
        assert!(pool_authorization(&entry, &members, &changed).is_err());
    }

    // Not a member, a duplicated member, or a pool below the minimum.
    assert!(pool_authorization(&self::entry(4), &members, &signed).is_err());
    let duplicated = [uuid7(1), uuid7(2), uuid7(2)];
    assert!(pool_authorization(&entry, &duplicated, &signed).is_err());
    let lonely = [uuid7(2)];
    assert!(pool_authorization(&entry, &lonely, &statement_for(&lonely)).is_err());
}

/// Terms paying two places: 70% and 30% from ten players, the winner taking the pot below that.
fn two_place_terms() -> QueuedTerms {
    QueuedTerms {
        number_of_places_win: 2,
        multi_place_min_players: Some(MULTI_PLACE_MIN_PLAYERS),
        pool_rules: PoolRules::new(2, 20).unwrap(),
        ..terms()
    }
}

fn two_place_entry(n: u128) -> QueuedEntryTerms {
    QueuedEntryTerms {
        terms: two_place_terms(),
        ..entry(n)
    }
}

/// The oracle's statement of a pool of `members` paying `places`.
fn statement_paying(members: &[Uuid], places: u32) -> SignedStatement {
    resign(statement_for(members), |s| match &mut s.outcomes {
        Outcomes::Ranking(ranking) => ranking.number_of_places_win = places,
    })
}

#[test]
fn two_place_terms_state_the_place_rule() {
    let two = two_place_terms();
    two.validate().unwrap();
    assert_ne!(two.digest().unwrap(), terms().digest().unwrap());
    for (players, places) in [(2, 1), (9, 1), (10, 2), (20, 2)] {
        assert_eq!(two.pool_places(players), places, "a pool of {players}");
    }
    assert_eq!(terms().pool_places(20), 1);
    // One-place terms encode as before the rule existed, so their digest is unchanged.
    let one = serde_json::to_value(terms()).unwrap();
    assert!(one.get("multi_place_min_players").is_none());
    let read: QueuedTerms = serde_json::from_value(one).unwrap();
    assert_eq!(read, terms());
    assert_eq!(
        serde_json::to_value(&two).unwrap()["multi_place_min_players"],
        10
    );

    let invalid: &[fn(&mut QueuedTerms)] = &[
        // Two places without the rule, or with another threshold.
        |t| t.multi_place_min_players = None,
        |t| t.multi_place_min_players = Some(9),
        // Pools paying two places hold at most 20 players.
        |t| t.pool_rules = PoolRules::new(2, 21).unwrap(),
        |t| t.pool_rules = PoolRules::new(2, 25).unwrap(),
        // A third place is not offered.
        |t| t.number_of_places_win = 3,
    ];
    for change in invalid {
        let mut changed = two_place_terms();
        change(&mut changed);
        assert!(changed.validate().is_err());
    }
    // The rule on terms that pay one place.
    let mut one_place = terms();
    one_place.multi_place_min_players = Some(MULTI_PLACE_MIN_PLAYERS);
    assert!(one_place.validate().is_err());
}

#[test]
fn a_pool_of_ten_or_more_pays_seventy_thirty() {
    let payouts = pool_payouts(10, 2).unwrap();
    // 90 ordered pairs, refund-all and expiry.
    assert_eq!(payouts.len(), 92);
    assert_eq!(
        payouts[&Outcome::Attestation(0)],
        BTreeMap::from([(0, 70), (1, 30)])
    );
    assert_eq!(
        payouts[&Outcome::Attestation(9)],
        BTreeMap::from([(1, 70), (0, 30)])
    );
    let equal: PayoutWeights = (0..10).map(|index| (index, 1)).collect();
    assert_eq!(payouts[&Outcome::Attestation(90)], equal);
    assert_eq!(payouts[&Outcome::Expiry], equal);
    assert_eq!(place_percentages(2), vec![70, 30]);
}

#[test]
fn a_pool_pays_the_places_its_size_gives() {
    // Ten players pay two places; a statement of one place is refused.
    let ten: Vec<Uuid> = (1..=10).map(uuid7).collect();
    let entry = two_place_entry(4);
    let derived = pool_authorization(&entry, &ten, &statement_paying(&ten, 2)).unwrap();
    assert_eq!(derived.outcome_payouts, pool_payouts(10, 2).unwrap());
    assert!(pool_authorization(&entry, &ten, &statement_paying(&ten, 1)).is_err());

    // Three players pay their winner the pot; a statement of two places is refused.
    let three = [uuid7(1), uuid7(2), uuid7(4)];
    let derived = pool_authorization(&entry, &three, &statement_paying(&three, 1)).unwrap();
    assert_eq!(derived.outcome_payouts, pool_payouts(3, 1).unwrap());
    assert!(pool_authorization(&entry, &three, &statement_paying(&three, 2)).is_err());
}

#[test]
fn streak_pool_authorization_verifies_streak_statement_and_refuses_mismatch() {
    use crate::oracle_statement::{StreakPickMode, StreakTerms};

    let round_interval = 7 * 86_400u64;
    let total_rounds = 12u32;
    let end = START + (total_rounds as i64) * (round_interval as i64);
    let streak_terms = StreakTerms {
        source: "noaa_weather".into(),
        start_observation_date: START,
        end_observation_date: end,
        targets: vec!["KORD".into(), "KSAW".into()],
        scoring_fields: vec!["temp_high".into(), "temp_low".into(), "wind_speed".into()],
        total_rounds,
        round_interval_secs: round_interval,
        observation_window_secs: 86_400,
        strikes_allowed: 1,
        pick_mode: StreakPickMode::AvoidTail,
    };
    let mut streak_queued = terms();
    streak_queued.signing_date = end + 3 * 3600;
    streak_queued.expiry = (end + 3 * 3600 + 86_400) as u32;
    streak_queued.observation = ObservationTerms {
        source: streak_terms.source.clone(),
        start_observation_date: streak_terms.start_observation_date,
        end_observation_date: streak_terms.end_observation_date,
        targets: streak_terms.targets.clone(),
        scoring_fields: streak_terms.scoring_fields.clone(),
        number_of_values_per_entry: 1,
        scoring_rules: ScoringRules::Streak,
        lines: vec![],
    };
    streak_queued.streak = Some(Box::new(streak_terms.clone()));
    streak_queued.validate().unwrap();

    let members = [uuid7(1), uuid7(2), uuid7(3)];
    let streak_entry = QueuedEntryTerms {
        terms: streak_queued.clone(),
        ..entry(1)
    };
    let valid_stmt = resign(statement_for(&members), |s| {
        s.signing_date = streak_queued.signing_date;
        s.expiry = streak_queued.expiry;
        s.terms = Terms::Streak(streak_terms.clone());
    });
    let derived = pool_authorization(&streak_entry, &members, &valid_stmt).unwrap();
    assert_eq!(derived.player_count, 3);
    assert_eq!(derived.event.expiry, Some(streak_queued.expiry));

    // Tampered strikes_allowed is refused.
    let bad_strikes = resign(statement_for(&members), |s| {
        s.signing_date = streak_queued.signing_date;
        s.expiry = streak_queued.expiry;
        let mut wrong = streak_terms.clone();
        wrong.strikes_allowed = 2;
        s.terms = Terms::Streak(wrong);
    });
    assert!(pool_authorization(&streak_entry, &members, &bad_strikes).is_err());

    // Observation statement cannot satisfy Streak queued terms.
    assert!(pool_authorization(&streak_entry, &members, &statement_for(&members)).is_err());
}
