//! Queued competitions: creation, tickets made on demand, and forming pools at kickoff.
//!
//! The database tests run on a real migrated database with the mock oracle and chain; Keymeld is
//! disabled, so a kickoff forms pools but leaves their sessions for the pools to make.

use super::queued::{self, CompetitionKind, CreateQueuedCompetition};
use super::queued_store::QueuedReservation;
use super::*;
use bitcoin::{hashes::Hash, BlockHash, Network};
use coordinator_config::KeymeldSettings;
use coordinator_escrow::pools::{self, Formation, PoolRules};
use coordinator_infra::{
    bitcoin::BlockSummary,
    bitcoin_mock::MockBitcoinClient,
    db::{DBConnection, DatabasePoolConfig, DatabaseType},
    keymeld::KeymeldService,
    lightning_mock::MockLnClient,
    lnurl_mock::MockLnurlPay,
    oracle::{Oracle, WeatherChoices},
    oracle_mock::MockOracle,
};
use dlctix::bitcoin::FeeRate;
use std::sync::Arc;
use tempfile::TempDir;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub(super) fn request(start: OffsetDateTime) -> CreateQueuedCompetition {
    CreateQueuedCompetition {
        id: Uuid::now_v7(),
        signing_date: start + Duration::days(2),
        start_observation_date: start,
        end_observation_date: start + Duration::DAY,
        locations: vec!["KORD".into(), "KSAW".into()],
        number_of_values_per_entry: 2,
        entry_fee: 5_000,
        coordinator_fee: CoordinatorFee::whole_percent(3),
        relative_locktime_block_delta: Some(72),
        min_players: 2,
        max_pool_size: 25,
        max_entries: None,
        max_entries_per_player: 1,
        number_of_places_win: 1,
        scoring_rules: None,
        scoring_fields: None,
        streak: None,
    }
}

#[test]
fn competition_kinds_round_trip_their_stored_names() {
    for kind in [
        CompetitionKind::Single,
        CompetitionKind::Queued,
        CompetitionKind::Pool,
    ] {
        assert_eq!(CompetitionKind::parse(kind.as_str()), Some(kind));
        assert_eq!(
            serde_json::to_value(kind).unwrap(),
            serde_json::json!(kind.as_str())
        );
    }
    assert_eq!(CompetitionKind::parse("other"), None);
    assert_eq!(CompetitionKind::default(), CompetitionKind::Single);
}

#[test]
fn queued_creation_checks_pool_rules_the_cap_and_registration_length() {
    let now = OffsetDateTime::now_utc();
    let valid = request(now + Duration::hours(6));
    let (rules, cap) = valid.settings().unwrap();
    assert_eq!((rules.min_players(), rules.max_players()), (2, 25));
    assert_eq!(cap, queued::DEFAULT_MAX_ENTRIES);
    valid.check_registration(now).unwrap();

    type Change = fn(&mut CreateQueuedCompetition);
    let invalid: &[(&str, Change)] = &[
        ("minimum below two", |r| r.min_players = 1),
        ("maximum above 25", |r| r.max_pool_size = 26),
        ("range too narrow", |r| {
            r.min_players = 13;
            r.max_pool_size = 24
        }),
        ("cap below a pool", |r| {
            r.min_players = 5;
            r.max_pool_size = 9;
            r.max_entries = Some(4)
        }),
        ("cap too large", |r| {
            r.max_entries = Some(queued::MAX_ENTRIES + 1)
        }),
        ("no stake", |r| r.entry_fee = 0),
        ("no places", |r| r.number_of_places_win = 0),
        ("three places", |r| {
            r.number_of_places_win = 3;
            r.max_pool_size = 20
        }),
        ("two places in pools above 20", |r| {
            r.number_of_places_win = 2
        }),
    ];
    for (name, change) in invalid {
        let mut candidate = request(now + Duration::hours(6));
        change(&mut candidate);
        assert!(candidate.settings().is_err(), "{name}");
    }
    let mut capped = request(now + Duration::hours(6));
    capped.max_entries = Some(40);
    assert_eq!(capped.settings().unwrap().1, 40);
    let late = request(now + Duration::days(7));
    assert!(late.check_registration(now).is_err());

    // The default competition: one pool of up to 20, paying two places from ten players.
    let mut default = request(now + Duration::hours(6));
    default.max_pool_size = 20;
    default.max_entries = Some(20);
    default.number_of_places_win = 2;
    let (rules, cap) = default.settings().unwrap();
    assert_eq!((rules.max_players(), cap), (20, 20));
    assert_eq!(default.largest_pool_places(), 2);
    let event = default.reference_event().unwrap();
    assert_eq!(
        (event.total_allowed_entries, event.number_of_places_win),
        (20, 2)
    );
    event.validate_oracle_settings().unwrap();
    // Pools of at most nine never pay a second place.
    default.max_pool_size = 9;
    assert_eq!(default.largest_pool_places(), 1);
}

#[test]
fn adjusted_showdown_pool_inherits_its_reference_rule() {
    use coordinator_infra::oracle::ScoringRules;
    let mut request = request(OffsetDateTime::now_utc() + Duration::hours(6));
    request.locations = ["KORD", "KSAW", "KJXN", "KARB", "KMTO"]
        .map(String::from)
        .to_vec();
    request.number_of_values_per_entry = 9;
    let event = request.reference_event().unwrap();
    assert_eq!(event.scoring_rules, Some(ScoringRules::ShowdownAdjusted));
    let pool = queued::pool_event(&event, Uuid::now_v7(), 7, 5000, 1).unwrap();
    assert_eq!(pool.scoring_rules, event.scoring_rules);
    let mut invalid = event.clone();
    invalid.locations.pop();
    assert!(invalid.validate_oracle_settings().is_err());
    let mut legacy = event;
    legacy.scoring_rules = Some(ScoringRules::Showdown);
    assert_eq!(
        queued::pool_event(&legacy, Uuid::now_v7(), 7, 5000, 1)
            .unwrap()
            .scoring_rules,
        legacy.scoring_rules
    );
}

#[test]
fn precipitation_showdown_selects_adjusted_rules_for_three_to_six_metrics() {
    use coordinator_infra::oracle::ScoringRules;
    let start = time::macros::datetime!(2030-01-17 06:00 UTC);
    let mut request = request(start);
    request.start_observation_date = start;
    request.end_observation_date = start + Duration::days(1);
    request.signing_date = request.end_observation_date + Duration::hours(6);
    request.locations = ["KORD", "KSAW", "KJXN", "KARB", "KMTO"]
        .map(String::from)
        .to_vec();
    request.number_of_values_per_entry = 9;
    request.scoring_fields = Some(
        [
            "temp_high",
            "temp_low",
            "wind_speed",
            "precip_amt",
            "rain_amt",
        ]
        .map(String::from)
        .to_vec(),
    );
    let event = request.reference_event().unwrap();
    assert_eq!(event.scoring_rules, Some(ScoringRules::ShowdownAdjusted));
    event.validate_oracle_settings().unwrap();

    // 2 metrics stays regular Showdown and fails adjusted validation.
    let mut two_metrics = event.clone();
    two_metrics.scoring_fields = Some(vec!["temp_high".into(), "temp_low".into()]);
    assert!(two_metrics.validate_oracle_settings().is_err());
    two_metrics.scoring_rules = Some(ScoringRules::Showdown);
    two_metrics.select_new_showdown_rules();
    assert_eq!(two_metrics.scoring_rules, Some(ScoringRules::Showdown));
}

#[test]
fn the_reference_event_has_one_winner_lines_and_room_for_the_largest_pool() {
    let request = request(OffsetDateTime::now_utc() + Duration::hours(6));
    let event = request.reference_event().unwrap();
    assert_eq!(event.id, request.id);
    assert_eq!(event.total_allowed_entries, 25);
    assert_eq!(event.number_of_places_win, 1);
    assert_eq!(event.total_competition_pool, 25 * 5_000);
    assert_eq!(
        event.scoring_rules,
        Some(coordinator_infra::oracle::ScoringRules::Showdown)
    );
    assert!(event.unlisted);
    event.validate_oracle_settings().unwrap();
    let mut lines_req = request.clone();
    lines_req.scoring_rules = Some(coordinator_infra::oracle::ScoringRules::Lines);
    let lines_event = lines_req.reference_event().unwrap();
    assert_eq!(
        lines_event.scoring_rules,
        Some(coordinator_infra::oracle::ScoringRules::Lines)
    );
    lines_event.validate_oracle_settings().unwrap();

    let pool = queued::pool_event(&event, Uuid::now_v7(), 7, 5_000, 1).unwrap();
    assert_eq!(pool.total_allowed_entries, 7);
    assert_eq!(pool.total_competition_pool, 35_000);
    assert_eq!(pool.locations, event.locations);
    assert_eq!(pool.signing_date, event.signing_date);
    assert_eq!(pool.scoring_rules, event.scoring_rules);
    assert_eq!(pool.coordinator_fee, event.coordinator_fee);
    assert!(!pool.unlisted);
    assert_ne!(pool.id, event.id);
    pool.validate_oracle_settings().unwrap();
}

/// An entry id the player's wallet made at `when`.
pub(super) fn entry_id_at(when: OffsetDateTime) -> Uuid {
    Uuid::new_v7(uuid::Timestamp::from_unix(
        uuid::NoContext,
        when.unix_timestamp() as u64,
        when.nanosecond(),
    ))
}

#[test]
fn a_queued_entry_id_must_be_a_recent_uuidv7() {
    let now = OffsetDateTime::now_utc();
    queued::check_entry_id(Uuid::now_v7(), now).unwrap();
    assert!(
        queued::check_entry_id(uuid::Builder::from_random_bytes([7; 16]).into_uuid(), now).is_err()
    );
    queued::check_entry_id(entry_id_at(now - Duration::minutes(30)), now).unwrap();
    assert!(queued::check_entry_id(entry_id_at(now - Duration::hours(2)), now).is_err());
    assert!(queued::check_entry_id(entry_id_at(now + Duration::minutes(10)), now).is_err());
}

/// A ticket is issued, or an unpaid one handed back, only while its entry id leaves time to pay
/// it and finish the entry; the entry itself may be made until the id is an hour old.
#[test]
fn a_ticket_leaves_time_to_pay_and_finish_its_entry_within_the_hour() {
    let now = OffsetDateTime::now_utc();
    let made = |minutes: i64| entry_id_at(now - Duration::minutes(minutes));
    queued::check_ticket_entry_id(made(40), now).unwrap();
    assert_eq!(
        queued::check_ticket_entry_id(made(50), now),
        Err(queued::STALE_ENTRY_ID.to_string())
    );
    assert!(queued::check_ticket_entry_id(entry_id_at(now + Duration::minutes(10)), now).is_err());
    queued::check_entry_id(made(50), now).unwrap();
    assert!(queued::check_entry_id(made(61), now).is_err());

    let finish_by = queued::entry_finish_by(made(20)).unwrap();
    assert!((finish_by - (now + Duration::minutes(40))).abs() < Duration::seconds(1));
    assert!(queued::entry_finish_by(Uuid::from_u128(1)).is_err());
}

/// A queued competition's reference event is off the oracle's list and its pools are on it;
/// the public lists show both. A single competition's flag keeps it off the lists.
#[test]
fn queues_and_pools_are_listed_whatever_their_events_say() {
    let event = request(OffsetDateTime::now_utc() + Duration::hours(6))
        .reference_event()
        .unwrap();
    let mut queue = Competition::new(&event);
    queue.kind = CompetitionKind::Queued;
    assert!(queue.is_listed());
    let mut pool =
        Competition::new(&queued::pool_event(&event, Uuid::now_v7(), 7, 5_000, 1).unwrap());
    pool.kind = CompetitionKind::Pool;
    assert!(!pool.event_submission.unlisted && pool.is_listed());

    assert!(!Competition::new(&event).is_listed());
    let listed = CreateEvent {
        unlisted: false,
        ..event
    };
    assert!(Competition::new(&listed).is_listed());
}

#[test]
fn a_queued_competition_takes_entries_until_its_pools_form() {
    let start = OffsetDateTime::now_utc() + Duration::hours(1);
    let mut competition = Competition::new(&request(start).reference_event().unwrap());
    competition.kind = CompetitionKind::Queued;
    // Its entry count never fills it: pools take as many as come.
    competition.total_entries = 40;
    competition.total_paid_entries = 40;
    assert_eq!(competition.get_state(), CompetitionState::Created);
    competition
        .require_ticket_admission(start - Duration::minutes(2))
        .unwrap();
    assert_eq!(
        crate::leaderboard::phase_of(&competition, start + Duration::minutes(1)),
        crate::leaderboard::Phase::Live,
        "a queued competition is not unfilled at its start: it forms pools"
    );
    competition.pools_formed_at = Some(start);
    assert_eq!(competition.get_state(), CompetitionState::PoolsFormed);
    assert_eq!(competition.get_state().to_string(), "pools_formed");
    assert!(competition
        .require_entry_admission(start - Duration::minutes(2))
        .is_err());
    competition.cancelled_at = Some(start);
    assert_eq!(competition.get_state(), CompetitionState::Cancelled);
}

fn block(height: u32, time: i64) -> BlockSummary {
    BlockSummary {
        height,
        hash: BlockHash::hash(&height.to_be_bytes()),
        time: time as u32,
    }
}

#[test]
fn the_closing_block_is_the_first_at_or_after_the_close() {
    let close = 1_900_000_000;
    let chain: Vec<_> = (0..40)
        .map(|height| block(height, close - 20 * 600 + i64::from(height) * 600))
        .collect();
    let found = queued::first_block_at_or_after(&chain, close).unwrap();
    assert_eq!(found.height, 20);
    // Header times may run out of order: the lowest height at or after the close wins.
    let mut jumbled = chain.clone();
    jumbled[18].time = close as u32 + 5;
    assert_eq!(
        queued::first_block_at_or_after(&jumbled, close)
            .unwrap()
            .height,
        18
    );
    // A run of headers that starts too close to the close might miss an earlier block.
    assert!(queued::first_block_at_or_after(&chain[15..], close).is_none());
    // Nothing yet at or after the close.
    assert!(queued::first_block_at_or_after(&chain[..20], close).is_none());
}

/// A queued competition in a migrated database, with the coordinator that runs it.
pub(super) struct Queue {
    _directory: TempDir,
    pub(super) db: DBConnection,
    pub(super) coordinator: Coordinator,
    pub(super) oracle: Arc<MockOracle>,
    pub(super) bitcoin: Arc<MockBitcoinClient>,
    pub(super) competition: Competition,
    pub(super) settings: QueueSettings,
}

impl Queue {
    pub(super) async fn new(start: OffsetDateTime, rules: PoolRules, max_entries: u32) -> Self {
        Self::paying(start, rules, max_entries, 1).await
    }

    /// A queue whose pools of ten or more pay `places`.
    pub(super) async fn paying(
        start: OffsetDateTime,
        rules: PoolRules,
        max_entries: u32,
        places: usize,
    ) -> Self {
        Self::paying_with_locktime(start, rules, max_entries, places, Some(72)).await
    }

    pub(super) async fn paying_with_locktime(
        start: OffsetDateTime,
        rules: PoolRules,
        max_entries: u32,
        places: usize,
        locktime: Option<u16>,
    ) -> Self {
        let mut request = request(start);
        request.relative_locktime_block_delta = locktime;
        request.min_players = rules.min_players();
        request.max_pool_size = rules.max_players();
        request.number_of_places_win = places;
        Self::from_request(request, rules, max_entries).await
    }

    async fn from_request(
        request: CreateQueuedCompetition,
        rules: PoolRules,
        max_entries: u32,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let db = DBConnection::new(
            directory.path().to_str().unwrap(),
            "competitions",
            DatabasePoolConfig::default(),
            DatabaseType::Competitions,
        )
        .await
        .unwrap();
        let oracle = Arc::new(MockOracle::new([7; 32]));
        let bitcoin = Arc::new(MockBitcoinClient::new(Network::Regtest));
        let coordinator = Coordinator::new(
            oracle.clone(),
            CompetitionStore::new(db.clone()),
            bitcoin.clone(),
            Arc::new(MockLnClient::new()),
            Arc::new(MockLnurlPay::new(Network::Regtest)),
            Arc::new(
                KeymeldService::new(KeymeldSettings::default(), Uuid::now_v7(), &[1; 32]).unwrap(),
            ),
            None,
            72,
            1,
            "queued-test".into(),
            false,
            1,
        )
        .await
        .unwrap();

        let event = request.reference_event().unwrap();
        let created = oracle.create_event(event.clone()).await.unwrap();
        let reference = oracle.get_event_terms(&event.id).await.unwrap();
        let terms = queued::build_terms(
            queued::TermsInputs {
                competition_id: event.id,
                network: Network::Regtest,
                market_maker: dlctix::secp::Scalar::from_slice(&[3; 32])
                    .unwrap()
                    .base_point_mul(),
                oracle_key: oracle.public_key().await.unwrap(),
                pool_rules: rules,
                stake_sats: event.entry_fee as u64,
                relative_locktime_block_delta: 72,
                max_fee_rate: FeeRate::from_sat_per_vb_u32(10),
            },
            &reference,
        )
        .unwrap();
        let settings = QueueSettings {
            competition_id: event.id,
            pool_rules: rules,
            stake_sats: terms.stake_sats,
            max_entries,
            terms_digest: terms.digest().unwrap(),
            terms,
        };
        let mut competition = Competition::new(&event);
        competition.kind = CompetitionKind::Queued;
        competition.event_announcement = Some(created.event_announcement);
        coordinator
            .competition_store
            .add_queued_competition(&competition, &settings)
            .await
            .unwrap();
        Self {
            _directory: directory,
            db,
            coordinator,
            oracle,
            bitcoin,
            competition,
            settings,
        }
    }

    pub(super) fn store(&self) -> &CompetitionStore {
        &self.coordinator.competition_store
    }

    /// Blocks every ten minutes, the `close_height`th at the close.
    pub(super) fn chain_closing_at(&self, close_height: u32, tip: u32) {
        let close = self
            .competition
            .event_submission
            .start_observation_date
            .unix_timestamp();
        self.bitcoin.set_blocks(
            (0..=tip)
                .map(|height| {
                    block(
                        height,
                        close + (i64::from(height) - i64::from(close_height)) * 600,
                    )
                })
                .collect(),
        );
    }

    /// A paid ticket of the queue; with `entered`, also its entry, payout policy, funded escrow
    /// and key deposit, which make it complete.
    pub(super) async fn ticket(&self, player: &str, entered: bool) -> Uuid {
        self.ticket_with_id(player, entered, Uuid::now_v7()).await
    }

    /// [`Self::ticket`], for the entry id `ticket`.
    pub(super) async fn ticket_with_id(&self, player: &str, entered: bool, ticket: Uuid) -> Uuid {
        let parent = self.competition.id;
        let player = player.to_string();
        let hash = format!("{:064x}", ticket.as_u128());
        let policy = self.policy(&player, ticket, &hash);
        let mut payload = AddEventEntry {
            opening_pick: None,
            id: ticket,
            event_id: parent,
            expected_observations: vec![WeatherChoices {
                stations: "KORD".into(),
                temp_high: Some(coordinator_infra::oracle::ValueOptions::Over),
                temp_low: None,
                wind_speed: None,
                ..Default::default()
            }],
            captain: Some(coordinator_infra::oracle::CaptainPick {
                target: "KORD".into(),
                metric: "temp_high".into(),
            }),
        };
        if self
            .competition
            .event_submission
            .scoring_rules()
            .is_streak()
        {
            payload.captain = None;
            payload.expected_observations.clear();
            payload.opening_pick = Some(coordinator_infra::oracle::OpeningPick {
                target: "KORD".into(),
                metric: "temp_high".into(),
                prediction: coordinator_infra::oracle::StreakPrediction::NotOver,
            });
        }
        let submission = serde_json::to_vec(&payload).unwrap();
        self.db
            .execute_write(move |conn| Box::pin(async move {
                sqlx::query(
                    "INSERT INTO tickets (id, event_id, encrypted_preimage, hash, reserved_by,
                        reserved_at, paid_at, settled_at)
                     VALUES (?, ?, 'preimage', ?, ?, datetime('now'), datetime('now'), datetime('now'))",
                )
                .bind(ticket.to_string())
                .bind(parent.to_string())
                .bind(&hash)
                .bind(&player)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "INSERT INTO ticket_ark_escrows (ticket_id, ticket_hash, escrow_tap_tree,
                        escrow_address, vtxo_outpoint, vtxo_sats, funded_at)
                     VALUES (?, ?, '00', 'address', ?, 5150, 1)",
                )
                .bind(ticket.to_string())
                .bind(&hash)
                .bind(format!("{}:0", "00".repeat(32)))
                .execute(&mut *conn)
                .await?;
                if entered {
                    sqlx::query(
                        "INSERT INTO entries (id, event_id, ticket_id, pubkey, ephemeral_pubkey,
                            payout_hash, entry_submission)
                         VALUES (?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(ticket.to_string())
                    .bind(parent.to_string())
                    .bind(ticket.to_string())
                    .bind(&player)
                    .bind(format!("key-{ticket}"))
                    .bind(format!("payout-{ticket}"))
                    .bind(submission)
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(
                        "INSERT INTO entry_payout_policies (entry_id, policy_json) VALUES (?, ?)",
                    )
                    .bind(ticket.to_string())
                    .bind(policy)
                    .execute(&mut *conn)
                    .await?;
                    sqlx::query(
                        "INSERT INTO ticket_keymeld_registrations (ticket_id, ticket_hash,
                            registration_json) VALUES (?, ?, '{}')",
                    )
                    .bind(ticket.to_string())
                    .bind(&hash)
                    .execute(&mut *conn)
                    .await?;
                }
                Ok(())
            }))
            .await
            .unwrap();
        ticket
    }

    /// The payout authorization `player` signs for queued `ticket`, whose hash is `hash`.
    pub(super) fn policy(&self, player: &str, ticket: Uuid, hash: &str) -> String {
        serde_json::to_string(&coordinator_escrow::authorization::PayoutPolicy {
            automatic_lightning_address: Some(format!("{player}@example.org")),
            allow_invoice_fallback: true,
            release_entry_key_after_payment: true,
            contract_terms: String::new(),
            ark_escrow: Some(coordinator_escrow::authorization::ArkEscrowPolicy {
                escrow_tap_tree: "00".into(),
                max_fee_sats: 150,
                max_refund_fee_sats: 100,
                checkpoint_exit_script: "00".into(),
            }),
            queued_entry: Some(
                coordinator_escrow::queued::QueuedEntryTerms {
                    terms: self.settings.terms.clone(),
                    entry_id: ticket,
                    ticket_hash: hex::decode(hash).unwrap().try_into().unwrap(),
                    payout_hash: dlctix::hashlock::sha256(ticket.as_bytes()),
                }
                .to_json()
                .unwrap(),
            ),
        })
        .unwrap()
    }

    pub(super) async fn lease(&self) -> Lease {
        self.store()
            .acquire_lease(
                &Lease::competition_resource(self.competition.id),
                "queued-test",
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap()
    }

    pub(super) async fn advance(&self) -> Step {
        let lease = self.lease().await;
        self.coordinator
            .advance_competition(self.competition.id, &lease, &Pacing::default())
            .await
            .unwrap()
    }

    pub(super) async fn event_of(&self, ticket: Uuid) -> (Uuid, Option<Uuid>) {
        let row = sqlx::query(
            "SELECT t.event_id AS ticket_event, e.event_id AS entry_event, e.entry_submission
             FROM tickets t LEFT JOIN entries e ON e.ticket_id = t.id WHERE t.id = ?",
        )
        .bind(ticket.to_string())
        .fetch_one(self.db.read())
        .await
        .unwrap();
        use sqlx::Row;
        let ticket_event = Uuid::parse_str(&row.get::<String, _>("ticket_event")).unwrap();
        let entry_event = row
            .get::<Option<String>, _>("entry_event")
            .map(|id| Uuid::parse_str(&id).unwrap());
        if let Some(submission) = row.get::<Option<Vec<u8>>, _>("entry_submission") {
            let submission: AddEventEntry = serde_json::from_slice(&submission).unwrap();
            assert_eq!(
                Some(submission.event_id),
                entry_event,
                "an entry's oracle submission names the competition it is in"
            );
        }
        (ticket_event, entry_event)
    }
}

#[tokio::test]
async fn queued_terms_come_from_the_reference_event_and_are_stored_with_their_digest() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(3, 5).unwrap(), 40).await;
    let terms = &queue.settings.terms;
    assert_eq!(terms.competition_id, queue.competition.id);
    assert_eq!(terms.stake_sats, 5_000);
    assert_eq!(terms.number_of_places_win, 1);
    assert_eq!(
        terms.signing_date,
        queue
            .competition
            .event_submission
            .signing_date
            .unix_timestamp()
    );
    assert_eq!(
        Some(terms.expiry),
        queue
            .competition
            .event_announcement
            .as_ref()
            .unwrap()
            .expiry
    );
    assert_eq!(terms.observation.targets, vec!["KORD", "KSAW"]);
    assert_eq!(
        terms.observation.lines.len(),
        6,
        "each station's three metrics"
    );
    let mut sorted = terms.observation.lines.clone();
    sorted.sort_by(|a, b| (&a.target, &a.metric).cmp(&(&b.target, &b.metric)));
    assert_eq!(
        sorted, terms.observation.lines,
        "lines sorted by target, then metric"
    );

    let stored = queue
        .store()
        .queue_settings(queue.competition.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, queue.settings);
    assert!(queue
        .store()
        .queue_settings(Uuid::now_v7())
        .await
        .unwrap()
        .is_none());

    // The API shows the queue's settings and how many entered, not a seat count.
    let loaded = queue
        .coordinator
        .get_competition(queue.competition.id)
        .await
        .unwrap();
    assert_eq!(loaded.kind, CompetitionKind::Queued);
    let json = serde_json::to_value(&loaded).unwrap();
    assert_eq!(json["kind"], "queued");
    assert_eq!(json["entries"], 0);
    assert_eq!(json["max_entries"], 40);
    assert_eq!(json["held"], 0);
    assert_eq!(json["stake_sats"], 5_000);
    assert_eq!(
        json["pool_rules"],
        serde_json::json!({"min_players": 3, "max_players": 5})
    );
    assert_eq!(json["pools"], serde_json::json!([]));
    assert_eq!(json["state"], "created");
    assert!(json.get("parent_id").is_none());

    // A stored digest that is not the terms' own is refused.
    let id = queue.competition.id.to_string();
    queue
        .db
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "UPDATE queued_competitions SET terms_digest = ? WHERE competition_id = ?",
                )
                .bind("00".repeat(32))
                .bind(id)
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    assert!(queue
        .store()
        .queue_settings(queue.competition.id)
        .await
        .is_err());
}

#[tokio::test]
async fn queued_tickets_are_made_on_demand_up_to_the_cap() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 4).await;
    let store = queue.store();
    let id = queue.competition.id;
    let deadline = queue.competition.ticket_deadline();
    let reserve = |ticket: Uuid, player: &'static str| async move {
        store
            .reserve_queued_ticket(id, ticket, player, 4, 1, deadline)
            .await
            .unwrap()
    };

    let first = Uuid::now_v7();
    let QueuedReservation::Reserved(reserved) = reserve(first, "alice").await else {
        panic!("a ticket is made for the entry");
    };
    assert_eq!(reserved.ticket.id, first);
    assert_eq!(reserved.ticket.competition_id, id);
    assert_eq!(reserved.ticket.reserved_by.as_deref(), Some("alice"));
    assert!(reserved.superseded_payment_hash.is_none());
    let hash = reserved.ticket.hash.clone();
    let original = hash.clone();
    assert_eq!(
        hex::encode(dlctix::hashlock::sha256(
            &store.ticket_preimage(&reserved.ticket).unwrap()
        )),
        hash
    );
    // A sealed preimage is not also kept in plaintext.
    assert_eq!(reserved.ticket.legacy_preimage_hex, "");

    // Asking again for the same entry gets the same ticket.
    let QueuedReservation::Reserved(again) = reserve(first, "alice").await else {
        panic!("the same ticket again");
    };
    assert_eq!((again.ticket.id, again.ticket.hash), (first, hash));
    // Nobody else can take it.
    assert!(matches!(
        reserve(first, "bob").await,
        QueuedReservation::Taken
    ));

    // A player holds at most three unpaid tickets at a time.
    for _ in 0..2 {
        assert!(matches!(
            reserve(Uuid::now_v7(), "alice").await,
            QueuedReservation::Reserved(_)
        ));
    }
    assert!(matches!(
        reserve(Uuid::now_v7(), "alice").await,
        QueuedReservation::TooManyUnpaid
    ));
    // No seat count: anyone may enter until the cap of four live tickets.
    assert!(matches!(
        reserve(Uuid::now_v7(), "bob").await,
        QueuedReservation::Reserved(_)
    ));
    assert!(matches!(
        reserve(Uuid::now_v7(), "carol").await,
        QueuedReservation::Full
    ));
    // The API counts the held tickets as the cap does, so the page can say the queue is full
    // while none of them is paid yet.
    let json = serde_json::to_value(queue.coordinator.get_competition(id).await.unwrap()).unwrap();
    assert_eq!(json["entries"], 0);
    assert_eq!(json["held"], 4);
    assert_eq!(json["max_entries"], 4);

    // Tickets stop at the deadline.
    assert!(matches!(
        store
            .reserve_queued_ticket(
                id,
                Uuid::now_v7(),
                "dave",
                100,
                1,
                OffsetDateTime::now_utc() - Duration::seconds(1)
            )
            .await
            .unwrap(),
        QueuedReservation::Closed
    ));

    // An expired unpaid invoice gives the ticket a fresh hash; the old one is superseded.
    let first_id = first.to_string();
    queue
        .db
        .execute_write(move |conn| Box::pin(async move {
            sqlx::query(
                "UPDATE tickets SET payment_request = 'lnbc1', invoice_expires_at = datetime('now', '-1 minute')
                 WHERE id = ?",
            )
            .bind(first_id)
            .execute(&mut *conn)
            .await?;
            Ok(())
        }))
        .await
        .unwrap();
    let QueuedReservation::Reserved(rotated) = reserve(first, "alice").await else {
        panic!("the expired ticket is reserved again");
    };
    assert_eq!(rotated.ticket.id, first);
    assert_ne!(rotated.ticket.hash, original);
    assert!(rotated.ticket.payment_request.is_none());
    assert!(rotated.superseded_payment_hash.is_some());

    // A hold that lapsed stops counting toward the cap. Once someone else takes the place, the
    // lapsed ticket is not held again: the queue is full.
    let first_id = first.to_string();
    queue
        .db
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "UPDATE tickets SET reserved_at = datetime('now', '-20 minutes'),
                     payment_request = 'lnbc1', invoice_expires_at = datetime('now', '-1 minute')
                 WHERE id = ?",
                )
                .bind(first_id)
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    assert!(matches!(
        reserve(Uuid::now_v7(), "carol").await,
        QueuedReservation::Reserved(_)
    ));
    assert!(matches!(
        reserve(first, "alice").await,
        QueuedReservation::Full
    ));
}

/// The default competition takes 20 entries. Players asking at once get exactly 20 tickets: paid
/// and payable tickets count, and the writes are serialized, so a 21st cannot slip in.
#[tokio::test]
async fn concurrent_entries_stop_at_the_cap() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 20).unwrap(), 20).await;
    let id = queue.competition.id;
    let deadline = queue.competition.ticket_deadline();
    // Five have paid already.
    for index in 0..5 {
        queue.ticket(&format!("paid{index}"), true).await;
    }
    let attempts = (0..30).map(|index| {
        let store = queue.store().clone();
        async move {
            store
                .reserve_queued_ticket(
                    id,
                    Uuid::now_v7(),
                    &format!("player{index}"),
                    20,
                    1,
                    deadline,
                )
                .await
                .unwrap()
        }
    });
    let results = futures::future::join_all(attempts).await;
    let reserved = results
        .iter()
        .filter(|result| matches!(result, QueuedReservation::Reserved(_)))
        .count();
    let full = results
        .iter()
        .filter(|result| matches!(result, QueuedReservation::Full))
        .count();
    assert_eq!((reserved, full), (15, 15));
}

/// A player who paid for as many entries as the queue allows one player gets no new ticket.
/// Unpaid tickets don't count, so abandoning a payment never locks a player out.
#[tokio::test]
async fn a_player_who_paid_for_their_entries_gets_no_more_tickets() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 100).await;
    let store = queue.store();
    let id = queue.competition.id;
    let deadline = queue.competition.ticket_deadline();
    let reserve = |player: &'static str, max_per_player| {
        let store = store.clone();
        async move {
            store
                .reserve_queued_ticket(id, Uuid::now_v7(), player, 100, max_per_player, deadline)
                .await
                .unwrap()
        }
    };

    assert!(matches!(
        reserve("alice", 1).await,
        QueuedReservation::Reserved(_)
    ));
    assert!(matches!(
        reserve("alice", 1).await,
        QueuedReservation::Reserved(_)
    ));
    queue.ticket("alice", true).await;
    assert!(matches!(
        reserve("alice", 1).await,
        QueuedReservation::EntryLimit
    ));
    assert!(matches!(
        reserve("alice", 2).await,
        QueuedReservation::Reserved(_)
    ));
    // Paid without an entry yet still counts: that ticket is the entry on its way.
    queue.ticket("bob", false).await;
    assert!(matches!(
        reserve("bob", 1).await,
        QueuedReservation::EntryLimit
    ));
    assert!(matches!(
        reserve("carol", 1).await,
        QueuedReservation::Reserved(_)
    ));
}

/// A paid ticket left without its entry past the hour its entry id allows has lapsed: it no
/// longer counts as its player's entry, nor takes one of the queue's places, so its player can
/// enter again under a new id and the place can go to someone. Within the hour it still counts.
/// Its own entry is refused, at the write too, so it never both plays and is refunded.
#[tokio::test]
async fn a_lapsed_paid_ticket_frees_its_player_and_its_place() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 3).await;
    let store = queue.store();
    let id = queue.competition.id;
    let deadline = queue.competition.ticket_deadline();
    let reserve = |player: &'static str| {
        let store = store.clone();
        async move {
            store
                .reserve_queued_ticket(id, Uuid::now_v7(), player, 3, 1, deadline)
                .await
                .unwrap()
        }
    };
    let coordinator = &queue.coordinator;
    let held = move || async move {
        let json = serde_json::to_value(coordinator.get_competition(id).await.unwrap()).unwrap();
        (json["held"].clone(), json["entries"].clone())
    };
    let now = OffsetDateTime::now_utc();
    queue.ticket("bob", true).await;
    // Paid 55 minutes after alice started the entry, which is not in yet.
    queue
        .ticket_with_id("alice", false, entry_id_at(now - Duration::minutes(55)))
        .await;
    // Paid, and the hour since dave started the entry passed without it.
    let lapsed = queue
        .ticket_with_id("dave", false, entry_id_at(now - Duration::minutes(61)))
        .await;
    assert_eq!(
        held().await,
        (serde_json::json!(2), serde_json::json!(1)),
        "bob's entry and alice's paid ticket take places; dave's lapsed ticket does not"
    );

    assert!(
        matches!(reserve("alice").await, QueuedReservation::EntryLimit),
        "within its hour, alice's paid ticket is her entry on its way"
    );
    assert!(
        matches!(reserve("dave").await, QueuedReservation::Reserved(_)),
        "dave's lapsed ticket is no longer his entry"
    );
    assert_eq!(held().await, (serde_json::json!(3), serde_json::json!(1)));
    assert!(
        matches!(reserve("carol").await, QueuedReservation::Full),
        "bob, alice and dave's new entry take the three places"
    );

    // The lapsed ticket's entry is refused where it is written, whatever checked it before.
    let entry = AddEntry {
        opening_pick: None,
        id: lapsed,
        ticket_id: lapsed,
        ephemeral_pubkey: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
            .into(),
        payout_hash: hex::encode(dlctix::hashlock::sha256(lapsed.as_bytes())),
        event_id: id,
        expected_observations: vec![],
        captain: None,
        encrypted_keymeld_private_key: None,
        keymeld_auth_pubkey: None,
        keymeld_registration_context: None,
        keymeld_escrow_policy: None,
    }
    .into_user_entry("dave".into());
    let refused = store
        .add_entry_with_policy_before(
            entry,
            lapsed,
            None,
            start,
            Some(queued::entry_finish_by(lapsed).unwrap()),
            1,
        )
        .await
        .unwrap();
    assert!(matches!(&refused, EntryAdmission::Lapsed), "{refused:?}");
    assert_eq!(store.get_ticket(lapsed).await.unwrap().entry_id, None);
    assert_eq!(held().await, (serde_json::json!(3), serde_json::json!(1)));
}

/// A lapsed ticket never reaches a pool, though its player entered again: the kickoff takes the
/// complete tickets, and the lapsed one stays with the queue, the one escrow the queue's refunds
/// pay back.
#[tokio::test]
async fn a_lapsed_ticket_is_left_out_of_the_pools_and_refunded_alone() {
    let start = OffsetDateTime::now_utc() - Duration::minutes(10);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 3).await;
    queue.chain_closing_at(20, 30);
    let lapsed = queue
        .ticket_with_id(
            "dave",
            false,
            entry_id_at(OffsetDateTime::now_utc() - Duration::minutes(61)),
        )
        .await;
    let mut complete = Vec::new();
    for player in ["dave", "bob", "carol"] {
        complete.push(queue.ticket(player, true).await);
    }
    complete.sort_unstable();
    assert_eq!(
        queue
            .store()
            .complete_queued_tickets(queue.competition.id)
            .await
            .unwrap(),
        complete
    );

    assert_eq!(queue.advance().await, Step::Finished);
    let records = queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].members, complete);
    assert_eq!(
        records[0].tickets, complete,
        "the lapsed ticket was not placed"
    );
    assert_eq!(
        queue.event_of(lapsed).await,
        (queue.competition.id, None),
        "it stays with the queue, without an entry"
    );
    let refunded: Vec<Uuid> = queue
        .store()
        .refundable_ark_escrows(queue.competition.id)
        .await
        .unwrap()
        .iter()
        .map(|escrow| escrow.ticket_id)
        .collect();
    assert_eq!(
        refunded,
        vec![lapsed],
        "its escrow alone is the queue's to refund"
    );
    assert!(queue
        .store()
        .get_competitions_pending_cleanup(false)
        .await
        .unwrap()
        .contains(&queue.competition.id));
}

#[tokio::test]
async fn kickoff_forms_pools_from_the_seed_and_moves_their_tickets() {
    let start = OffsetDateTime::now_utc() - Duration::minutes(10);
    let rules = PoolRules::new(2, 3).unwrap();
    let queue = Queue::new(start, rules, 100).await;
    queue.chain_closing_at(20, 30);
    let mut complete = Vec::new();
    for player in ["a", "b", "c", "d", "e", "f", "g"] {
        complete.push(queue.ticket(player, true).await);
    }
    // Paid but never entered: no pool takes it, and it stays to be refunded.
    let leftover = queue.ticket("h", false).await;
    complete.sort_unstable();
    assert_eq!(
        queue
            .store()
            .complete_queued_tickets(queue.competition.id)
            .await
            .unwrap(),
        complete
    );

    assert_eq!(queue.advance().await, Step::Finished);

    let close = BlockHash::hash(&20u32.to_be_bytes());
    let Formation::Pools {
        pools: expected, ..
    } = pools::form(&rules, queue.competition.id, &complete, &close).unwrap()
    else {
        panic!("seven tickets form pools");
    };
    let records = queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap();
    assert_eq!(records.len(), 3, "seven players in pools of at most three");
    for (index, (record, mut members)) in records.iter().zip(expected).enumerate() {
        members.sort_unstable();
        assert_eq!(record.pool_index as usize, index);
        assert_eq!(record.members, members, "the pools follow from the seed");
        assert_eq!(record.tickets, complete);
        assert_eq!(record.block_hash, close);
        assert_eq!(record.close_height, 20);
        assert_eq!(record.parent_id, queue.competition.id);

        let pool = queue
            .coordinator
            .get_competition(record.competition_id)
            .await
            .unwrap();
        assert_eq!(pool.kind, CompetitionKind::Pool);
        assert_eq!(pool.parent_id, Some(queue.competition.id));
        assert_eq!(pool.pool_index, Some(record.pool_index));
        assert_eq!(pool.event_submission.id, pool.id);
        assert_eq!(pool.event_submission.total_allowed_entries, members.len());
        assert_eq!(
            pool.event_submission.total_competition_pool,
            members.len() * 5_000
        );
        assert_eq!(pool.total_entries as usize, members.len());
        assert!(pool.escrow_funds_confirmed_at.is_some());
        assert_eq!(
            pool.get_state(),
            CompetitionState::EscrowFundsConfirmed,
            "a pool starts where a filled competition's escrows are confirmed"
        );
        assert!(queue.store().is_ark_funded(pool.id).await.unwrap());
        assert!(queue.store().has_automatic_payouts(pool.id).await.unwrap());
        let json = serde_json::to_value(&pool).unwrap();
        assert_eq!(json["kind"], "pool");
        assert_eq!(json["parent_id"], serde_json::json!(queue.competition.id));
        for member in &members {
            assert_eq!(
                queue.event_of(*member).await,
                (pool.id, Some(pool.id)),
                "a member's ticket and entry move to its pool"
            );
        }
    }
    assert_eq!(
        queue.event_of(leftover).await,
        (queue.competition.id, None),
        "a ticket no pool took stays with the queue"
    );

    let parent = queue
        .coordinator
        .get_competition(queue.competition.id)
        .await
        .unwrap();
    assert!(parent.pools_formed_at.is_some());
    assert_eq!(parent.get_state(), CompetitionState::PoolsFormed);
    let summary = parent.queue.clone().unwrap();
    assert_eq!(summary.entries, 7);
    assert_eq!(
        summary
            .pools
            .iter()
            .map(|pool| pool.players)
            .collect::<Vec<_>>(),
        vec![3, 2, 2]
    );
    let active = queue.store().active_competition_ids().await.unwrap();
    assert!(!active.contains(&queue.competition.id), "the queue is done");
    for record in &records {
        assert!(active.contains(&record.competition_id), "its pools run");
    }
    assert!(
        queue
            .store()
            .get_competitions_pending_cleanup(false)
            .await
            .unwrap()
            .contains(&queue.competition.id),
        "the leftover ticket's escrow is refunded"
    );

    // Running the kickoff again forms nothing more.
    assert_eq!(queue.advance().await, Step::Finished);
    assert_eq!(
        queue
            .store()
            .competition_pools(queue.competition.id)
            .await
            .unwrap(),
        records
    );
    let pools: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM competitions WHERE kind = 'pool'")
        .fetch_one(queue.db.read())
        .await
        .unwrap();
    assert_eq!(pools, 3);

    // The queue finishes once every pool has, and its leftover ticket is still refunded.
    let store = queue.store();
    assert_eq!(
        store.finish_formed_queues().await.unwrap(),
        0,
        "its pools run"
    );
    let now = OffsetDateTime::now_utc();
    let mut pools = Vec::new();
    for record in &records {
        pools.push(store.get_competition(record.competition_id).await.unwrap());
    }
    pools[0].completed_at = Some(now);
    pools[1].completed_at = Some(now);
    // Cancelled after its contract was funded, a pool may still settle.
    pools[2].cancelled_at = Some(now);
    pools[2].funding_confirmed_at = Some(now);
    store.update_competitions(pools.clone()).await.unwrap();
    assert_eq!(store.finish_formed_queues().await.unwrap(), 0);
    pools[2].funding_confirmed_at = None;
    store
        .update_competitions(vec![pools[2].clone()])
        .await
        .unwrap();
    assert_eq!(store.finish_formed_queues().await.unwrap(), 1);
    assert_eq!(store.finish_formed_queues().await.unwrap(), 0, "once");
    let parent = store.get_competition(queue.competition.id).await.unwrap();
    assert!(parent.pools_finished_at.is_some());
    assert_eq!(parent.get_state(), CompetitionState::PoolsFinished);
    assert_eq!(parent.get_state().to_string(), "pools_finished");
    assert!(
        store
            .get_competitions_pending_cleanup(false)
            .await
            .unwrap()
            .contains(&queue.competition.id),
        "the leftover ticket's escrow is still refunded"
    );
    assert!(!store
        .active_competition_ids()
        .await
        .unwrap()
        .contains(&queue.competition.id));
}

#[tokio::test]
async fn kickoff_waits_for_the_close_and_its_block() {
    let later = OffsetDateTime::now_utc() + Duration::hours(1);
    let queue = Queue::new(later, PoolRules::new(2, 3).unwrap(), 100).await;
    queue.ticket("a", true).await;
    queue.ticket("b", true).await;
    assert_eq!(
        queue.advance().await,
        Step::Next(Wait::Until(later)),
        "registration is open until the start"
    );

    let start = OffsetDateTime::now_utc() - Duration::minutes(1);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 100).await;
    queue.ticket("a", true).await;
    queue.ticket("b", true).await;
    // Observations started, but nothing cancels a queued competition as unfilled.
    let lease = queue.lease().await;
    assert!(!queue
        .store()
        .cancel_unfilled_at_deadline(&queue.competition, &lease)
        .await
        .unwrap());
    // The chain's tip is still before the close.
    queue.chain_closing_at(40, 30);
    assert!(matches!(queue.advance().await, Step::Next(Wait::Until(_))));
    assert!(queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap()
        .is_empty());
    queue.chain_closing_at(20, 30);
    assert_eq!(queue.advance().await, Step::Finished);
    assert_eq!(
        queue
            .store()
            .competition_pools(queue.competition.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_queue_too_small_for_a_pool_is_cancelled_and_refunded() {
    let start = OffsetDateTime::now_utc() - Duration::minutes(10);
    let queue = Queue::new(start, PoolRules::new(3, 5).unwrap(), 100).await;
    queue.chain_closing_at(20, 30);
    let entered = queue.ticket("a", true).await;
    queue.ticket("b", true).await;
    queue.ticket("c", false).await;

    assert_eq!(queue.advance().await, Step::Finished);
    let parent = queue
        .coordinator
        .get_competition(queue.competition.id)
        .await
        .unwrap();
    assert!(parent.is_cancelled());
    assert!(parent.pools_formed_at.is_none());
    assert_eq!(parent.get_state(), CompetitionState::Cancelled);
    assert!(queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(queue.event_of(entered).await.0, queue.competition.id);
    assert!(queue
        .store()
        .get_competitions_pending_cleanup(false)
        .await
        .unwrap()
        .contains(&queue.competition.id));
    // Refunds are the only thing left.
    assert!(!queue
        .store()
        .active_competition_ids()
        .await
        .unwrap()
        .contains(&queue.competition.id));
}

#[tokio::test]
async fn a_formation_that_does_not_match_the_tickets_writes_nothing() {
    let start = OffsetDateTime::now_utc() - Duration::minutes(10);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 100).await;
    let a = queue.ticket("a", true).await;
    let b = queue.ticket("b", true).await;
    let stranger = Uuid::now_v7();
    let lease = queue.lease().await;
    let pool_id = Uuid::now_v7();
    let formation = super::queued_store::PoolFormation {
        parent_id: queue.competition.id,
        close_height: 1,
        block_hash: BlockHash::all_zeros(),
        tickets: vec![a, b, stranger],
        pools: vec![super::queued_store::NewPool {
            competition_id: pool_id,
            pool_index: 0,
            members: vec![a, b, stranger],
            event_submission: queued::pool_event(
                &queue.competition.event_submission,
                pool_id,
                3,
                5_000,
                1,
            )
            .unwrap(),
        }],
        formed_at: OffsetDateTime::now_utc(),
    };
    assert!(queue
        .store()
        .form_queued_pools(formation, &lease)
        .await
        .is_err());
    assert_eq!(queue.event_of(a).await.0, queue.competition.id);
    assert!(queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap()
        .is_empty());
    let parent = queue
        .store()
        .get_competition(queue.competition.id)
        .await
        .unwrap();
    assert!(parent.pools_formed_at.is_none());
    let pools: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM competitions WHERE kind = 'pool'")
        .fetch_one(queue.db.read())
        .await
        .unwrap();
    assert_eq!(pools, 0);
}

#[tokio::test]
async fn a_pool_that_cannot_get_its_session_retries_then_fails_to_be_refunded() {
    let start = OffsetDateTime::now_utc() - Duration::minutes(10);
    let queue = Queue::new(start, PoolRules::new(2, 3).unwrap(), 100).await;
    queue.chain_closing_at(20, 30);
    for player in ["a", "b"] {
        queue.ticket(player, true).await;
    }
    assert_eq!(queue.advance().await, Step::Finished);
    let pool_id = queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap()[0]
        .competition_id;
    let advance_pool = || async {
        let lease = queue
            .store()
            .acquire_lease(
                &Lease::competition_resource(pool_id),
                "queued-test",
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap()
            .unwrap();
        queue
            .coordinator
            .advance_competition(pool_id, &lease, &Pacing::default())
            .await
    };

    // Keymeld is unavailable here, so the pool has no session: it tries again later.
    assert!(advance_pool().await.is_err());
    let pool = queue.store().get_competition(pool_id).await.unwrap();
    assert!(pool.failed_at.is_none());
    assert!(
        pool.event_announcement.is_none(),
        "no event before its session"
    );

    // Past the deadline it fails, and cleanup refunds its escrows.
    let long_ago = (OffsetDateTime::now_utc() - Duration::hours(2))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let id = pool_id.to_string();
    queue
        .db
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query("UPDATE competitions SET created_at = ? WHERE id = ?")
                    .bind(long_ago)
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    assert!(matches!(
        advance_pool().await.unwrap(),
        Step::Next(Wait::Until(_))
    ));
    let pool = queue.store().get_competition(pool_id).await.unwrap();
    assert!(pool.failed_at.is_some());
    assert!(queue
        .store()
        .get_competitions_pending_cleanup(false)
        .await
        .unwrap()
        .contains(&pool_id));
}

/// New competitions pay one winning place unless the coordinator allows two, on the single
/// and the queued create paths, before anything is made.
#[tokio::test]
async fn new_competitions_pay_one_place_unless_two_are_allowed() {
    let start = OffsetDateTime::now_utc() + Duration::hours(6);
    let Queue {
        _directory: _kept,
        coordinator,
        ..
    } = Queue::new(start, PoolRules::new(2, 3).unwrap(), 100).await;
    let refused = |result: &Result<Competition, Error>| matches!(result, Err(Error::BadRequest(message)) if message.contains("one winning place"));
    let mut queued = request(start);
    queued.max_pool_size = 20;
    queued.number_of_places_win = 2;
    let mut single = queued.reference_event().unwrap();
    single.id = Uuid::now_v7();

    assert_eq!(coordinator.max_winning_places(), 1);
    let created = coordinator.create_queued_competition(queued.clone()).await;
    assert!(refused(&created), "{created:?}");
    let created = coordinator.create_competition(single.clone()).await;
    assert!(refused(&created), "{created:?}");
    assert!(coordinator
        .competition_store
        .get_competition(single.id)
        .await
        .is_err());

    // Allowing two places lets both requests past the gate to their usual checks.
    let coordinator = coordinator.with_max_winning_places(2);
    let created = coordinator.create_queued_competition(queued).await;
    assert!(!refused(&created), "{created:?}");
    let created = coordinator.create_competition(single).await;
    assert!(!refused(&created), "{created:?}");
    let mut three = request(start).reference_event().unwrap();
    three.number_of_places_win = 3;
    let created = coordinator.create_competition(three).await;
    assert!(
        matches!(&created, Err(Error::BadRequest(message)) if message.contains("at most 2 winning places")),
        "{created:?}"
    );
}

#[tokio::test]
async fn a_player_s_unpaid_tickets_are_listed_oldest_first_while_they_can_be_paid() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 25).unwrap(), 100).await;
    let store = queue.store();
    let id = queue.competition.id;
    let deadline = queue.competition.ticket_deadline();
    let reserve = |ticket: Uuid, player: &'static str| async move {
        assert!(matches!(
            store
                .reserve_queued_ticket(id, ticket, player, 100, 3, deadline)
                .await
                .unwrap(),
            QueuedReservation::Reserved(_)
        ));
    };
    let set = |sql: &'static str, ticket: Uuid| {
        let ticket = ticket.to_string();
        let db = queue.db.clone();
        async move {
            db.execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query(sql).bind(ticket).execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        }
    };

    // Ids in entry order, oldest first, all young enough to be handed back.
    let now = OffsetDateTime::now_utc();
    let [oldest, invoiced, expiring, paid, expired] =
        [30, 25, 20, 15, 10].map(|minutes| entry_id_at(now - Duration::minutes(minutes)));
    // Three unpaid tickets is as many as a player may hold, so the last two are made once the
    // first ones stop counting.
    reserve(invoiced, "alice").await;
    reserve(expiring, "alice").await;
    reserve(paid, "alice").await;
    reserve(Uuid::now_v7(), "bob").await;
    set(
        "UPDATE tickets SET payment_request = 'lnbc1', invoice_expires_at = datetime('now', '+1 hour')
         WHERE id = ?",
        invoiced,
    )
    .await;
    set(
        "UPDATE tickets SET payment_request = 'lnbc2', reserved_at = datetime('now', '-20 minutes'),
             invoice_expires_at = datetime('now', '+1 minute')
         WHERE id = ?",
        expiring,
    )
    .await;
    set(
        "UPDATE tickets SET paid_at = datetime('now') WHERE id = ?",
        paid,
    )
    .await;
    reserve(expired, "alice").await;
    set(
        "UPDATE tickets SET payment_request = 'lnbc3', reserved_at = datetime('now', '-20 minutes'),
             invoice_expires_at = datetime('now', '-1 minute')
         WHERE id = ?",
        expired,
    )
    .await;
    // Reserved last, with no invoice yet, though its entry is the oldest.
    reserve(oldest, "alice").await;

    let listed = queue
        .coordinator
        .unpaid_tickets("alice", Some(id))
        .await
        .unwrap();
    let ids: Vec<Uuid> = listed.iter().map(|ticket| ticket.ticket_id).collect();
    // Bob's, the paid one, the expired invoice and the one expiring within two minutes are not
    // there; the rest are, oldest entry first.
    assert_eq!(ids, vec![oldest, invoiced]);
    assert!(listed[0].invoice_expires_at.is_none());
    assert!(listed[1].invoice_expires_at.is_some());
    assert!(listed.iter().all(|ticket| ticket.competition_id == id));
    assert_eq!(
        queue
            .coordinator
            .unpaid_tickets("alice", None)
            .await
            .unwrap(),
        listed
    );
    assert!(queue
        .coordinator
        .unpaid_tickets("alice", Some(Uuid::now_v7()))
        .await
        .unwrap()
        .is_empty());
    let json = serde_json::to_value(&listed[1]).unwrap();
    assert_eq!(json["ticket_id"], invoiced.to_string());
    assert!(json["invoice_expires_at"].is_string());
}

/// An unpaid ticket whose entry id is too old to pay for now is neither listed nor handed back.
/// Asking for it releases it, as the next ticket request does, so a new entry under a new id
/// can take its place even when the player held as many unpaid tickets as one may.
#[tokio::test]
async fn an_unpaid_ticket_too_old_to_pay_for_is_released_for_a_new_entry() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 25).unwrap(), 100).await;
    let store = queue.store();
    let id = queue.competition.id;
    let deadline = queue.competition.ticket_deadline();
    let now = OffsetDateTime::now_utc();
    let [stale, older, newer] =
        [50, 20, 10].map(|minutes| entry_id_at(now - Duration::minutes(minutes)));
    for ticket in [stale, older, newer] {
        assert!(matches!(
            store
                .reserve_queued_ticket(id, ticket, "alice", 100, 3, deadline)
                .await
                .unwrap(),
            QueuedReservation::Reserved(_)
        ));
    }
    let stale_id = stale.to_string();
    queue
        .db
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                    "UPDATE tickets SET payment_request = 'lnbc1',
                     invoice_expires_at = datetime('now', '+1 hour')
                 WHERE id = ?",
                )
                .bind(stale_id)
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    let coordinator = &queue.coordinator;
    let listed = move || async move {
        coordinator
            .unpaid_tickets("alice", Some(id))
            .await
            .unwrap()
            .iter()
            .map(|ticket| ticket.ticket_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed().await,
        vec![older, newer],
        "the stale one is not offered"
    );
    let fresh = Uuid::now_v7();
    assert!(
        matches!(
            store
                .reserve_queued_ticket(id, fresh, "alice", 100, 3, deadline)
                .await
                .unwrap(),
            QueuedReservation::TooManyUnpaid
        ),
        "it still counts until it is released"
    );

    let key: bitcoin::PublicKey =
        "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
            .parse()
            .unwrap();
    let choice = coordinator_core::PayoutRegistrationRequest {
        entry_id: stale,
        payout_hash: hex::encode([4; 32]),
        lightning_address: Some("alice@example.org".into()),
        allow_invoice_fallback: true,
        release_entry_key_after_payment: true,
    };
    let refused = queue
        .coordinator
        .request_ticket_with_payout("alice".into(), id, key, Some(choice))
        .await
        .err();
    assert!(
        matches!(&refused, Some(Error::BadRequest(reason)) if reason == queued::STALE_ENTRY_ID),
        "{refused:?}"
    );
    assert_eq!(store.get_ticket(stale).await.unwrap().reserved_by, None);
    assert_eq!(listed().await, vec![older, newer]);
    assert!(matches!(
        store
            .reserve_queued_ticket(id, fresh, "alice", 100, 3, deadline)
            .await
            .unwrap(),
        QueuedReservation::Reserved(_)
    ));
}

/// A paid ticket's entry is made within the hour its entry id allows. Past it the entry is
/// refused, and the ticket is left for its refund.
#[tokio::test]
async fn a_paid_entry_is_refused_once_its_entry_id_is_over_an_hour_old() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 25).unwrap(), 100).await;
    let now = OffsetDateTime::now_utc();
    let entry = |ticket: Uuid| AddEntry {
        opening_pick: None,
        id: ticket,
        ticket_id: ticket,
        ephemeral_pubkey: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
            .into(),
        payout_hash: hex::encode(dlctix::hashlock::sha256(ticket.as_bytes())),
        event_id: queue.competition.id,
        expected_observations: ["KORD", "KSAW"]
            .map(|station| WeatherChoices {
                stations: station.into(),
                temp_high: Some(coordinator_infra::oracle::ValueOptions::Over),
                temp_low: None,
                wind_speed: None,
                ..Default::default()
            })
            .into(),
        captain: Some(coordinator_infra::oracle::CaptainPick {
            target: "KORD".into(),
            metric: "temp_high".into(),
        }),
        encrypted_keymeld_private_key: None,
        keymeld_auth_pubkey: None,
        keymeld_registration_context: None,
        keymeld_escrow_policy: None,
    };
    let late = queue
        .ticket_with_id("alice", false, entry_id_at(now - Duration::minutes(61)))
        .await;
    let refused = queue
        .coordinator
        .add_entry("alice".into(), entry(late))
        .await
        .err();
    assert!(
        matches!(&refused, Some(Error::BadRequest(reason)) if reason == queued::ENTRY_WINDOW_PASSED),
        "{refused:?}"
    );
    assert_eq!(queue.store().get_ticket(late).await.unwrap().entry_id, None);

    // Within the hour the entry gets past this check to the ones after it, here the payout
    // authorization this ticket was never given.
    let timely = queue
        .ticket_with_id("alice", false, entry_id_at(now - Duration::minutes(55)))
        .await;
    let other = queue
        .coordinator
        .add_entry("alice".into(), entry(timely))
        .await
        .err();
    assert!(
        matches!(&other, Some(Error::BadRequest(reason)) if reason != queued::ENTRY_WINDOW_PASSED),
        "{other:?}"
    );
}

#[tokio::test]
async fn a_player_s_paid_tickets_without_an_entry_are_listed_while_entries_are_open() {
    let start = OffsetDateTime::now_utc() + Duration::hours(3);
    let queue = Queue::new(start, PoolRules::new(2, 25).unwrap(), 100).await;
    let id = queue.competition.id;
    // Paid, with the payout authorization and registration sent before paying.
    let authorize = |player: &'static str, ticket: Uuid, registered: bool| {
        let hash = format!("{:064x}", ticket.as_u128());
        let policy = queue.policy(player, ticket, &hash);
        let db = queue.db.clone();
        async move {
            db.execute_write(move |conn| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO ticket_payout_policies (ticket_id, ticket_hash, entry_pubkey,
                        policy_json) VALUES (?, ?, ?, ?)",
                    )
                    .bind(ticket.to_string())
                    .bind(&hash)
                    .bind(format!("key-{ticket}"))
                    .bind(policy)
                    .execute(&mut *conn)
                    .await?;
                    if registered {
                        sqlx::query(
                            "INSERT INTO ticket_keymeld_registrations (ticket_id, ticket_hash,
                            registration_json) VALUES (?, ?, '{}')",
                        )
                        .bind(ticket.to_string())
                        .bind(&hash)
                        .execute(&mut *conn)
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();
        }
    };
    let paid = queue.ticket("alice", false).await;
    authorize("alice", paid, true).await;
    // Entered already; another player's; one without a payout authorization naming its entry;
    // one whose entry id is over an hour old, too late to finish.
    queue.ticket("alice", true).await;
    let bobs = queue.ticket("bob", false).await;
    authorize("bob", bobs, true).await;
    queue.ticket("alice", false).await;
    let late = queue
        .ticket_with_id(
            "alice",
            false,
            entry_id_at(OffsetDateTime::now_utc() - Duration::minutes(61)),
        )
        .await;
    authorize("alice", late, true).await;

    let listed = queue
        .coordinator
        .paid_tickets("alice", Some(id))
        .await
        .unwrap();
    assert_eq!(
        listed,
        vec![PaidTicket {
            ticket_id: paid,
            competition_id: id,
            entry_id: paid,
            ephemeral_pubkey: Some(format!("key-{paid}")),
            finish_by: queued::entry_finish_by(paid).unwrap(),
        }]
    );
    assert_eq!(
        queue.coordinator.paid_tickets("alice", None).await.unwrap(),
        listed
    );
    let json = serde_json::to_value(&listed[0]).unwrap();
    assert_eq!(json["entry_id"], paid.to_string());
    assert!(json["finish_by"].is_string());
    // The one whose hour passed is listed apart: it lapsed, and its fee is refunded.
    let unentered = queue
        .coordinator
        .unentered_tickets("alice", Some(id))
        .await
        .unwrap();
    assert_eq!(unentered.paid, listed);
    assert_eq!(
        unentered.lapsed,
        vec![LapsedTicket {
            ticket_id: late,
            competition_id: id,
        }]
    );
    assert!(
        !unentered.pay_refused,
        "in a queue a lapsed ticket is not an entry, so Pay starts a new one"
    );
    assert_eq!(
        queue
            .coordinator
            .unentered_tickets("alice", None)
            .await
            .unwrap(),
        unentered
    );

    // Once the pools formed, its entries are closed: there is nothing to finish here.
    let competition = id.to_string();
    queue
        .db
        .execute_write(move |conn| {
            Box::pin(async move {
                sqlx::query(
                "UPDATE competitions SET pools_formed_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE id = ?",
            )
            .bind(competition)
            .execute(&mut *conn)
            .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    assert!(queue
        .coordinator
        .paid_tickets("alice", Some(id))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        queue
            .coordinator
            .unentered_tickets("alice", Some(id))
            .await
            .unwrap(),
        UnenteredTickets::default()
    );
}

async fn streak_queue(start: OffsetDateTime) -> Queue {
    use coordinator_infra::oracle::{ScoringRules, StreakConfig, StreakPickMode};
    let mut signup = request(start);
    signup.max_pool_size = 3;
    signup.end_observation_date = start + Duration::weeks(3);
    signup.signing_date = signup.end_observation_date + Duration::hours(3);
    signup.scoring_rules = Some(ScoringRules::Streak);
    signup.streak = Some(StreakConfig {
        total_rounds: 3,
        round_interval_secs: 7 * 86400,
        observation_window_secs: 86400,
        strikes_allowed: 1,
        pick_mode: StreakPickMode::AvoidTail,
    });
    Queue::from_request(signup, PoolRules::new(2, 3).unwrap(), 10).await
}

#[tokio::test]
async fn streak_signup_only_the_owner_can_change_a_paid_opening_pick() {
    use coordinator_infra::oracle::StreakPrediction;
    let queue = streak_queue(OffsetDateTime::now_utc() + Duration::hours(1)).await;
    let id = queue.competition.id;
    let ticket = queue.ticket("alice", true).await;
    let change = |who, round| {
        queue.coordinator.submit_streak_pick(
            id,
            round,
            who,
            ticket,
            "KSAW".into(),
            "wind_speed".into(),
            StreakPrediction::NotUnder,
        )
    };
    assert!(change("bob", 1).await.is_err());
    assert!(change("alice", 2).await.is_err());
    change("alice", 1).await.unwrap();
    let entries = queue
        .coordinator
        .get_competition_entries_for_user(id, "alice")
        .await
        .unwrap();
    let saved = entries[0].entry_submission.opening_pick.as_ref().unwrap();
    assert_eq!(saved.target, "KSAW");
    assert_eq!(saved.prediction, StreakPrediction::NotUnder);
}

#[tokio::test]
async fn streak_opening_pick_moves_with_the_ticket_and_registers_in_the_pool() {
    use coordinator_infra::oracle::StreakPrediction;
    let queue = streak_queue(OffsetDateTime::now_utc() - Duration::minutes(10)).await;
    queue.chain_closing_at(20, 30);
    let alice = queue.ticket("alice", true).await;
    queue.ticket("bob", true).await;
    assert_eq!(queue.advance().await, Step::Finished);
    let pool_id = queue
        .store()
        .competition_pools(queue.competition.id)
        .await
        .unwrap()[0]
        .competition_id;
    let pool = queue.coordinator.get_competition(pool_id).await.unwrap();
    // Exercise the same two transitions as the worker, including verification
    // of the new pool event against the terms the players joined.
    let created = queue.coordinator.process_status(pool.into()).await;
    assert!(
        matches!(&created, states::CompetitionStatus::EventCreated(_)),
        "{created:?}"
    );
    let submitted = queue.coordinator.process_status(created).await;
    assert!(
        matches!(&submitted, states::CompetitionStatus::EntriesSubmitted(_)),
        "{submitted:?}"
    );
    let view = queue.coordinator.get_streak_rounds(pool_id).await.unwrap();
    let first = &view.rounds[0];
    assert_eq!(first.picks.len(), 2);
    assert!(first.picks.iter().any(|p| p.entry_id == alice
        && p.target == "KORD"
        && p.prediction == StreakPrediction::NotOver));
    assert_eq!(
        first.lines,
        queue
            .coordinator
            .get_streak_rounds(queue.competition.id)
            .await
            .unwrap()
            .rounds[0]
            .lines
    );
}
