use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::CreateEvent;
use coordinator_infra::{
    oracle::{AddEventEntry, ScoringRules, WeatherChoices},
    oracle_weather::EventLine,
    refresh_cache::Fetched,
};
use ValueOptions::{Over, Par, Under};

fn start() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_900_000_000).unwrap()
}

/// Three paid entries, so its window runs rather than waiting to be cancelled.
fn competition() -> Competition {
    let mut competition = Competition::new(&CreateEvent {
        id: Uuid::now_v7(),
        signing_date: start() + time::Duration::days(2),
        start_observation_date: start(),
        end_observation_date: start() + time::Duration::hours(18),
        locations: vec!["KPWM".into(), "KBTV".into()],
        number_of_values_per_entry: 3,
        number_of_places_win: 1,
        total_allowed_entries: 3,
        entry_fee: 6_000,
        coordinator_fee: crate::CoordinatorFee::whole_percent(5),
        total_competition_pool: 18_000,
        relative_locktime_block_delta: None,
        unlisted: false,
        scoring_rules: None,
        scoring_fields: None,
        max_entries_per_player: 1,
        contract_options: None,
        streak: None,
    });
    competition.total_entries = 3;
    competition.total_paid_entries = 3;
    competition
}

fn entry(event_id: Uuid, pubkey: &str, picks: Vec<WeatherChoices>) -> UserEntry {
    let id = Uuid::now_v7();
    UserEntry {
        id,
        event_id,
        ticket_id: Uuid::now_v7(),
        pubkey: pubkey.into(),
        ephemeral_pubkey: String::new(),
        payout_hash: String::new(),
        entry_submission: AddEventEntry {
            opening_pick: None,
            id,
            event_id,
            expected_observations: picks,
            captain: None,
        },
        ephemeral_privatekey: None,
        payout_preimage: None,
        encrypted_keymeld_private_key: None,
        keymeld_auth_pubkey: None,
        keymeld_registration_context: None,
        keymeld_escrow_policy: None,
        public_nonces: None,
        funding_psbt_base64: None,
        partial_signatures: None,
        signed_at: None,
        paid_at: Some(start()),
        sellback_broadcasted_at: None,
        reclaimed_broadcasted_at: None,
        sweep_uneconomic_at: None,
        split_output_spent_at: None,
        paid_out_at: None,
        payout_ln_invoice: None,
    }
}

fn picks(
    station: &str,
    temp_high: Option<ValueOptions>,
    temp_low: Option<ValueOptions>,
    wind_speed: Option<ValueOptions>,
) -> WeatherChoices {
    WeatherChoices {
        stations: station.into(),
        temp_high,
        temp_low,
        wind_speed,
        ..Default::default()
    }
}

fn reading(target: &str, metric: &str, baseline: f64, observed: Option<f64>) -> Reading {
    Reading {
        target: target.into(),
        metric: metric.into(),
        baseline: Some(baseline),
        observed,
    }
}

fn cached(weather: CompetitionWeather) -> Cached<CompetitionWeather> {
    Cached {
        latest: Some(Arc::new(Fetched::new(weather))),
        refreshing: false,
    }
}

/// KPWM forecast: high 66, low 42, wind 9 kt. Observed three hours in: high 60.4, low 41, wind 12.
fn weather(scores: HashMap<Uuid, u64>, entries: usize, attested: bool) -> CompetitionWeather {
    CompetitionWeather {
        event: EventReadings {
            readings: vec![
                reading("KPWM", "temp_high", 66.0, Some(59.0)),
                reading("KPWM", "temp_low", 42.0, Some(41.0)),
                reading("KPWM", "wind_speed", 9.0, Some(12.0)),
            ],
            entry_count: entries,
            scores,
            attested,
            lines: vec![],
            settlement_block: None,
            expiry: None,
        },
        observations: Some(vec![StationObservations {
            station_id: "KPWM".into(),
            latest_report: Some(start() + time::Duration::hours(3)),
            temp_high: Some(60.4),
            temp_low: Some(41.0),
            wind_speed: Some(12.0),
            ..Default::default()
        }]),
        early_forecasts: EarlyForecastsState::Unavailable,
        round: None,
    }
}

fn players() -> HashMap<String, Player> {
    let pubkey = "aa".repeat(32);
    HashMap::from([(
        pubkey.clone(),
        Player {
            name: "freya".to_owned(),
            pubkey,
            avatar: None,
        },
    )])
}

#[test]
fn a_live_board_ranks_by_what_would_score_now() {
    let competition = competition();
    let alice = entry(
        competition.id,
        &"aa".repeat(32),
        vec![picks("KPWM", Some(Under), Some(Under), Some(Over))],
    );
    let bob = entry(
        competition.id,
        &"bb".repeat(32),
        vec![picks("KPWM", Some(Over), Some(Par), Some(Under))],
    );
    let now = start() + time::Duration::hours(4);
    let board = build(
        &competition,
        &[bob.clone(), alice.clone()],
        &cached(weather(HashMap::new(), 2, false)),
        &players(),
        now,
    );

    assert_eq!(board.phase, Phase::Live);
    assert!(board.provisional);
    assert!(!board.refreshing);
    assert_eq!(board.rows.len(), 2);
    let first = &board.rows[0];
    assert_eq!(first.entry_id, alice.id);
    assert_eq!(first.player.name, "freya");
    // Under the high (60 < 66), under the low (41 < 42), over the wind (12 > 9).
    assert_eq!(first.standing.score, 30);
    assert_eq!(first.standing.rank, 1);
    let states: Vec<PickState> = first.picks.iter().map(|pick| pick.state).collect();
    assert_eq!(
        states,
        vec![PickState::OnTrack, PickState::LockedIn, PickState::LockedIn]
    );
    let high = &first.picks[0];
    assert_eq!(high.forecast, Some(66.0));
    assert_eq!(
        high.observed,
        Some(60.4),
        "the latest observations, not the oracle's hourly reading"
    );
    assert_eq!(high.hours_covered, 3.0);
    assert_eq!(high.hours_total, 18.0);

    let second = &board.rows[1];
    assert_eq!(
        second.player.name, "bbbbbbbb",
        "no username: the key's start"
    );
    assert_eq!(second.standing.score, 0);
    assert_eq!(second.standing.rank, 2);
    let states: Vec<PickState> = second.picks.iter().map(|pick| pick.state).collect();
    assert_eq!(
        states,
        vec![PickState::OffTrack, PickState::Out, PickState::Out]
    );
    assert_eq!(
        board.observed_until,
        Some(start() + time::Duration::hours(3))
    );
}

#[test]
fn a_window_past_the_forecasts_reach_moves_back_whole_days() {
    let days = time::Duration::days;
    let window = (start(), start() + days(1));
    assert_eq!(within_forecast_reach(window, start() - days(1)), window);

    let now = start() - days(8) - time::Duration::hours(3);
    let (from, to) = within_forecast_reach(window, now);
    assert_eq!((from, to), (start() - days(4), start() - days(3)));
    assert!(from <= now + HEAT_FORECAST_REACH);
}

#[test]
fn picks_stay_hidden_until_the_window_opens() {
    let competition = competition();
    let alice = entry(
        competition.id,
        &"aa".repeat(32),
        vec![picks("KPWM", Some(Over), None, None)],
    );
    let board = build(
        &competition,
        &[alice],
        &cached(weather(HashMap::new(), 0, false)),
        &players(),
        start() - time::Duration::minutes(5),
    );
    assert_eq!(board.phase, Phase::Upcoming);
    assert!(board.rows[0].picks.is_empty());
}

#[test]
fn equal_scores_share_a_rank_and_the_earlier_entry_comes_first() {
    let competition = competition();
    let same = vec![picks("KPWM", None, None, Some(Over))];
    let early = entry(competition.id, &"aa".repeat(32), same.clone());
    let late = entry(competition.id, &"bb".repeat(32), same);
    let board = build(
        &competition,
        &[late.clone(), early.clone()],
        &cached(weather(HashMap::new(), 2, false)),
        &players(),
        start() + time::Duration::hours(4),
    );
    let ids: Vec<Uuid> = board.rows.iter().map(|row| row.entry_id).collect();
    assert_eq!(ids, vec![early.id, late.id]);
    assert!(board.rows.iter().all(|row| row.standing.rank == 1));
}

#[test]
fn once_scored_the_oracle_decides_and_picks_are_final() {
    let competition = competition();
    let alice = entry(
        competition.id,
        &"aa".repeat(32),
        vec![picks("KPWM", Some(Under), None, None)],
    );
    let bob = entry(
        competition.id,
        &"bb".repeat(32),
        vec![picks("KPWM", Some(Over), None, None)],
    );
    // The oracle's scores stand even where the latest observations would say otherwise.
    let scores = HashMap::from([
        (alice.entry_submission.id, 10),
        (bob.entry_submission.id, 20),
    ]);
    let board = build(
        &competition,
        &[alice.clone(), bob.clone()],
        &cached(weather(scores, 2, true)),
        &players(),
        start() + time::Duration::days(1),
    );
    assert_eq!(board.phase, Phase::Scored);
    assert!(!board.provisional);
    assert_eq!(board.rows[0].entry_id, bob.id);
    assert_eq!(board.rows[0].standing.score, 20);
    let pick = &board.rows[1].picks[0];
    assert_eq!(pick.state, PickState::Final);
    assert_eq!(
        pick.observed,
        Some(59.0),
        "the observation the oracle scored with"
    );
    assert!(pick.hit);
}

#[test]
fn without_weather_the_board_still_lists_entries() {
    let competition = competition();
    let alice = entry(
        competition.id,
        &"aa".repeat(32),
        vec![picks("KPWM", Some(Over), None, None)],
    );
    let loading = Cached {
        latest: None,
        refreshing: true,
    };
    let board = build(
        &competition,
        &[alice],
        &loading,
        &players(),
        start() + time::Duration::hours(1),
    );
    assert_eq!(board.rows.len(), 1);
    assert_eq!(board.rows[0].picks[0].state, PickState::Pending);
    assert!(board.weather_fetched_at.is_none());
    assert!(board.refreshing, "still loading, not unavailable");
}

/// The oracle rescores entries on every run once the window opens; only its attestation is final.
#[test]
fn running_oracle_scores_are_not_final() {
    let competition = competition();
    let alice = entry(
        competition.id,
        &"aa".repeat(32),
        vec![picks("KPWM", Some(Over), None, None)],
    );
    let scores = HashMap::from([(alice.entry_submission.id, 10)]);
    let live = build(
        &competition,
        std::slice::from_ref(&alice),
        &cached(weather(scores.clone(), 1, false)),
        &players(),
        start() + time::Duration::hours(4),
    );
    assert_eq!(live.phase, Phase::Live);
    assert!(live.provisional);
    assert_eq!(
        live.rows[0].standing.score, 0,
        "the high is not over 66 yet"
    );
    assert_eq!(live.rows[0].picks[0].state, PickState::OffTrack);

    // Closed but not attested: the ranking is still provisional, and so are the picks.
    let closed = build(
        &competition,
        &[alice],
        &cached(weather(scores, 1, false)),
        &players(),
        start() + time::Duration::hours(19),
    );
    assert_eq!(closed.phase, Phase::AwaitingResult);
    assert!(closed.provisional);
    assert_eq!(closed.rows[0].picks[0].state, PickState::AwaitingResult);
}

/// The coordinator can hold the attestation before the cached weather has the oracle's final
/// scores. Until it does, the rows are provisional, and the phase says so rather than Scored.
#[test]
fn scored_waits_for_the_attested_scores() {
    let mut competition = competition();
    competition.attestation = Some(dlctix::secp::MaybeScalar::Valid(dlctix::secp::Scalar::one()));
    let alice = entry(
        competition.id,
        &"aa".repeat(32),
        vec![picks("KPWM", Some(Under), None, None)],
    );
    let after = start() + time::Duration::days(1);
    let stale = build(
        &competition,
        std::slice::from_ref(&alice),
        &cached(weather(HashMap::new(), 1, false)),
        &players(),
        after,
    );
    assert_eq!(stale.phase, Phase::AwaitingResult);
    assert!(stale.provisional);
    assert_eq!(stale.rows[0].picks[0].state, PickState::AwaitingResult);

    let scores = HashMap::from([(alice.entry_submission.id, 10)]);
    let attested = build(
        &competition,
        &[alice],
        &cached(weather(scores, 1, true)),
        &players(),
        after,
    );
    assert_eq!(attested.phase, Phase::Scored);
    assert!(!attested.provisional);
    assert_eq!(attested.rows[0].picks[0].state, PickState::Final);
}

/// A competition cancelled mid-window says so, whatever the clock says.
#[test]
fn a_cancelled_competition_is_not_live() {
    let mut competition = competition();
    competition.cancelled_at = Some(start() + time::Duration::hours(1));
    let board = build(
        &competition,
        &[],
        &cached(weather(HashMap::new(), 0, false)),
        &players(),
        start() + time::Duration::hours(2),
    );
    assert_eq!(board.phase, Phase::Cancelled);
}

#[test]
fn a_missing_oracle_baseline_does_not_reuse_an_early_forecast() {
    let mut weather = weather(HashMap::new(), 1, false);
    weather.early_forecasts = EarlyForecastsState::Ready(EarlyForecasts {
        readings: vec![reading("KPWM", "temp_high", 66.0, None)],
        computed_at: start(),
        start: start(),
    });
    weather.event.readings[0].baseline = None;
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), None);

    // Only an event without an authoritative reading uses the early forecast.
    weather.event.readings.clear();
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), Some(66.0));
    assert!(!weather.forecasts_unavailable());
    weather.early_forecasts = EarlyForecastsState::Unavailable;
    assert!(weather.forecasts_unavailable());
    weather.early_forecasts = EarlyForecastsState::NotApplicable;
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), None);
    assert!(!weather.forecasts_unavailable());
}

#[test]
fn early_forecasts_are_recomputed_hourly_and_once_the_window_opens() {
    let computed = |at: OffsetDateTime| EarlyForecasts {
        readings: vec![],
        computed_at: at,
        start: start(),
    };
    let minute = time::Duration::MINUTE;
    let before = computed(start() - 30 * minute);
    assert!(!before.due(start(), start() - 5 * minute));
    assert!(before.due(start(), start() + minute), "the window opened");
    assert!(before.due(start() + 2 * time::Duration::HOUR, start() + 31 * minute));
    let after = computed(start() + minute);
    assert!(!after.due(start(), start() + 50 * minute));
    assert!(after.due(start(), start() + 62 * minute));
}

/// A stand-in for the oracle's public API that counts each endpoint's requests.
struct FakeOracle {
    url: String,
    forecasts: Arc<AtomicUsize>,
    observations: Arc<AtomicUsize>,
    events: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl FakeOracle {
    /// `forecasts` answers `/stations/forecasts`: rows, or `None` for a server error.
    async fn start(forecasts: Option<serde_json::Value>) -> Self {
        Self::start_with_event(forecasts, None).await
    }

    /// `event` answers `/oracle/events/{id}`: JSON payload, or `None` for 404 Not Found.
    async fn start_with_event(
        forecasts: Option<serde_json::Value>,
        event: Option<serde_json::Value>,
    ) -> Self {
        use axum::{http::StatusCode, response::IntoResponse, routing::get, Json, Router};
        let forecast_calls = Arc::new(AtomicUsize::new(0));
        let observation_calls = Arc::new(AtomicUsize::new(0));
        let event_calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/stations/forecasts",
                get({
                    let calls = forecast_calls.clone();
                    move || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        match forecasts {
                            Some(rows) => Json(rows).into_response(),
                            None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        }
                    }
                }),
            )
            .route(
                "/stations/observations",
                get({
                    let calls = observation_calls.clone();
                    move || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!([]))
                    }
                }),
            )
            .route(
                "/oracle/events/{id}",
                get({
                    let calls = event_calls.clone();
                    move || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        match event {
                            Some(body) => Json(body).into_response(),
                            // The coordinator creates the oracle's event once entries are in.
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            forecasts: forecast_calls,
            observations: observation_calls,
            events: event_calls,
            server,
        }
    }
}

impl Drop for FakeOracle {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A competition whose window opens `hours` from now.
fn upcoming(hours: i64) -> Competition {
    let mut competition = competition();
    let start = OffsetDateTime::now_utc() + time::Duration::hours(hours);
    competition.event_submission.start_observation_date = start;
    competition.event_submission.end_observation_date = start + time::Duration::hours(18);
    competition
}

/// A forecast failure is not data: it is retried within 30 s, not kept for ten minutes.
#[tokio::test]
async fn failed_forecasts_are_retried_soon() {
    let oracle = FakeOracle::start(None).await;
    let cache = WeatherCache::new(&oracle.url).unwrap();
    let competition = upcoming(2);
    let read = cache.weather(&competition, Duration::from_secs(5)).await;
    let weather = read.value().expect("the event and observations were read");
    assert!(weather.forecasts_unavailable());
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), None);
    assert_eq!(cache.weather_fetch(&competition).0, RETRY_AFTER);
    assert_eq!(oracle.forecasts.load(Ordering::SeqCst), 1);
    assert_eq!(oracle.observations.load(Ordering::SeqCst), 0);
}

/// Beyond the forecast horizon the oracle has no forecasts yet. That answer is kept like any
/// other, not asked for again on every refresh.
#[tokio::test]
async fn an_empty_forecast_answer_is_kept() {
    let oracle = FakeOracle::start(Some(serde_json::json!([]))).await;
    let cache = WeatherCache::new(&oracle.url).unwrap();
    let competition = upcoming(24 * 10);
    let read = cache.weather(&competition, Duration::from_secs(5)).await;
    let weather = read.value().unwrap();
    assert!(!weather.forecasts_unavailable());
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), None);
    assert_eq!(cache.weather_fetch(&competition).0, UPCOMING_TTL);

    // The next refresh reads the event again but keeps the forecasts it has.
    let (_, fetch) = cache.weather_fetch(&competition);
    let refreshed = fetch().await.unwrap();
    assert!(matches!(
        refreshed.early_forecasts,
        EarlyForecastsState::Ready(_)
    ));
    assert_eq!(oracle.events.load(Ordering::SeqCst), 2);
    assert_eq!(oracle.forecasts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn early_forecasts_fill_in_for_an_event_the_oracle_has_not_read_yet() {
    let today = OffsetDateTime::now_utc() + time::Duration::hours(2);
    let tomorrow = today + time::Duration::DAY;
    let rows: Vec<serde_json::Value> = [today, tomorrow]
        .into_iter()
        .flat_map(|day| {
            ["KPWM", "KBTV"].map(|station| {
                serde_json::json!({
                    "station_id": station,
                    "date": format!("{} 00:00:00", day.date()),
                    "temp_high": 70.0,
                    "temp_low": 50.0,
                    "wind_speed": 8.0,
                })
            })
        })
        .collect();
    let oracle = FakeOracle::start(Some(serde_json::Value::Array(rows))).await;
    let cache = WeatherCache::new(&oracle.url).unwrap();
    let read = cache.weather(&upcoming(2), Duration::from_secs(5)).await;
    let weather = read.value().unwrap();
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), Some(70.0));
    assert_eq!(weather.forecast("KBTV", Metric::WindSpeed), Some(8.0));
}

/// A lines competition scores the unrounded miss against the event's bands, 10 a right pick, and
/// a pick's state follows which side of the band the running value is on.
#[test]
fn lines_competitions_score_picks_against_the_event_bands() {
    let mut competition = competition();
    competition.event_submission.scoring_rules = Some(ScoringRules::Lines);
    let bands = [
        ("temp_high", -2.5, 1.5),
        ("temp_low", -0.5, 0.5),
        ("wind_speed", -1.5, 1.5),
    ];
    let mut with_lines = weather(HashMap::new(), 0, false);
    with_lines.event.lines = bands
        .iter()
        .map(|&(metric, lower, upper)| EventLine {
            target: "KPWM".into(),
            metric: metric.into(),
            lower,
            upper,
        })
        .collect();
    // Misses three hours in: high -5.6, low -1, wind +3.
    let entries = [
        entry(
            competition.id,
            &"aa".repeat(32),
            vec![picks("KPWM", Some(Under), Some(Under), Some(Over))],
        ),
        entry(
            competition.id,
            &"bb".repeat(32),
            vec![picks("KPWM", Some(Par), Some(Par), Some(Par))],
        ),
    ];
    let now = start() + time::Duration::hours(3);
    let board = build(
        &competition,
        &entries,
        &cached(with_lines),
        &HashMap::new(),
        now,
    );
    assert_eq!(board.rows[0].standing.score, 30);
    let states: Vec<PickState> = board.rows[0].picks.iter().map(|pick| pick.state).collect();
    assert_eq!(
        states,
        [PickState::OnTrack, PickState::LockedIn, PickState::LockedIn]
    );
    assert!(board.rows[0]
        .picks
        .iter()
        .all(|pick| matches!(pick.rule, Some(Rule::Line { .. }))));
    assert_eq!(board.rows[1].standing.score, 0);

    // Until the oracle's event gives the bands, a lines pick scores nothing and waits.
    let board = build(
        &competition,
        &entries,
        &cached(weather(HashMap::new(), 0, false)),
        &HashMap::new(),
        now,
    );
    assert!(board.rows.iter().all(|row| row.standing.score == 0));
    assert!(board.rows[0]
        .picks
        .iter()
        .all(|pick| pick.state == PickState::Pending && pick.rule.is_none()));
}

/// The entry form needs a forecast on as many lines as an entry has picks. Weather that never
/// arrived counts once its fetch has failed, not while the first fetch is still running.
#[test]
fn an_entry_form_without_enough_forecasts_is_unavailable() {
    // Two stations with three metrics each; the oracle has forecasts for KPWM only.
    let mut competition = competition();
    let half = weather(HashMap::new(), 0, false);
    competition.event_submission.number_of_values_per_entry = 6;
    assert_eq!(
        entry_form_unavailable(&competition, &cached(half.clone())),
        Some(true)
    );
    competition.event_submission.number_of_values_per_entry = 3;
    assert_eq!(
        entry_form_unavailable(&competition, &cached(half)),
        Some(false)
    );

    let loading = Cached {
        latest: None,
        refreshing: true,
    };
    assert_eq!(entry_form_unavailable(&competition, &loading), None);
    let failed = Cached {
        latest: None,
        refreshing: false,
    };
    assert_eq!(entry_form_unavailable(&competition, &failed), Some(true));

    // Neither the oracle's readings nor forecasts computed ahead of them.
    let mut none = weather(HashMap::new(), 0, false);
    none.event.readings.clear();
    assert_eq!(
        entry_form_unavailable(&competition, &cached(none)),
        Some(true)
    );
}

#[test]
fn a_full_competition_and_a_pool_offer_no_entry_form() {
    let mut competition = competition();
    assert!(!takes_entries(&competition), "every seat is taken");
    competition.total_entries = 1;
    assert!(takes_entries(&competition));
    competition.kind = CompetitionKind::Pool;
    assert!(!takes_entries(&competition));
    competition.kind = CompetitionKind::Queued;
    competition.total_entries = 40;
    assert!(takes_entries(&competition));
}

/// Streak competitions take no upfront picks, so their entry form is never unavailable for
/// missing forecasts — regardless of cache state or `number_of_values_per_entry`.
#[test]
fn a_streak_entry_form_is_never_unavailable_for_missing_forecasts() {
    let mut competition = competition();
    competition.event_submission.scoring_rules = Some(ScoringRules::Streak);
    competition.event_submission.number_of_values_per_entry = 1;

    let mut no_forecasts = weather(HashMap::new(), 0, false);
    no_forecasts.event.readings.clear();
    assert_eq!(
        entry_form_unavailable(&competition, &cached(no_forecasts)),
        Some(false)
    );
    let loading = Cached {
        latest: None,
        refreshing: true,
    };
    assert_eq!(entry_form_unavailable(&competition, &loading), Some(false));
    let failed = Cached {
        latest: None,
        refreshing: false,
    };
    assert_eq!(entry_form_unavailable(&competition, &failed), Some(false));
}

/// A Streak season is picked one round at a time: the round open for picks, else Round 1 before
/// the season starts or the round being observed. A settled season has none.
#[test]
fn a_streak_season_is_picked_on_its_open_round() {
    use StreakRoundStatus::{Locked, Open, Settled, Upcoming};
    let picked = |statuses: &[StreakRoundStatus]| {
        PickRound::of(&season(statuses, vec![])).map(|round| round.number)
    };
    assert_eq!(picked(&[Upcoming, Upcoming]), Some(1));
    assert_eq!(picked(&[Locked, Upcoming]), Some(1));
    assert_eq!(
        picked(&[Locked, Open, Upcoming]),
        Some(2),
        "the next round opens while the last one waits for its result"
    );
    assert_eq!(picked(&[Settled, Open]), Some(2));
    assert_eq!(picked(&[Settled, Settled]), None);
}

/// A Streak pick is judged on its round's day and lines. The event's readings are the last
/// observed round's, so they don't stand in for the round being picked.
#[test]
fn a_streak_round_has_its_own_forecasts_and_lines() {
    let line = OracleLine {
        target: "KPWM".into(),
        metric: "temp_high".into(),
        lower: -2.0,
        upper: 1.0,
        window_hours: 24,
    };
    let mut weather = weather(HashMap::new(), 1, false);
    weather.round = PickRound::of(&season(&[StreakRoundStatus::Open], vec![line]));
    weather.early_forecasts = EarlyForecastsState::Ready(EarlyForecasts {
        readings: vec![reading("KPWM", "temp_high", 50.0, None)],
        computed_at: start(),
        start: start(),
    });
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), Some(50.0));
    assert_eq!(weather.forecast("KPWM", Metric::TempLow), None);
    assert_eq!(
        weather.rule(ScoringRules::Streak, "KPWM", Metric::TempHigh),
        Some(Rule::Line {
            lower: -2.0,
            upper: 1.0
        })
    );
    assert_eq!(
        weather.rule(ScoringRules::Streak, "KPWM", Metric::WindSpeed),
        None
    );
    assert!(!weather.forecasts_unavailable());
    weather.early_forecasts = EarlyForecastsState::Unavailable;
    assert!(
        weather.forecasts_unavailable(),
        "the event's readings are another round's"
    );
}

/// A multi-month Streak season never asks the oracle for season-wide `/stations/forecasts` or
/// `/stations/observations` (which reject ranges over 31 days), and uses normal cache TTLs
/// rather than falling into `RETRY_AFTER`.
#[tokio::test]
async fn streak_weather_skips_season_wide_forecasts_and_observations() {
    let oracle = FakeOracle::start(None).await;
    let cache = WeatherCache::new(&oracle.url).unwrap();

    // Upcoming 12-week Streak competition (84 days > oracle's 31-day cap).
    let mut upcoming_streak = upcoming(12);
    upcoming_streak.event_submission.scoring_rules = Some(ScoringRules::Streak);
    upcoming_streak.event_submission.number_of_values_per_entry = 1;
    upcoming_streak.event_submission.end_observation_date =
        upcoming_streak.event_submission.start_observation_date + time::Duration::days(84);

    let read = cache
        .weather(&upcoming_streak, Duration::from_secs(5))
        .await;
    let value = read.value().expect("event readings were fetched");
    assert!(!value.forecasts_unavailable());
    assert_eq!(entry_form_unavailable(&upcoming_streak, &read), Some(false));
    assert_eq!(oracle.events.load(Ordering::SeqCst), 1);
    assert_eq!(oracle.forecasts.load(Ordering::SeqCst), 0);
    assert_eq!(oracle.observations.load(Ordering::SeqCst), 0);
    assert_eq!(cache.weather_fetch(&upcoming_streak).0, UPCOMING_TTL);

    // Cached entry is treated as usable and not re-fetched on immediate follow-up reads.
    let second = cache
        .weather(&upcoming_streak, Duration::from_secs(5))
        .await;
    assert!(second.value().is_some());
    assert_eq!(oracle.events.load(Ordering::SeqCst), 1);
    assert_eq!(oracle.forecasts.load(Ordering::SeqCst), 0);

    // Live 12-week Streak competition also skips season-wide observations and forecasts.
    let mut live_streak = upcoming(-2);
    live_streak.id = Uuid::now_v7();
    live_streak.event_submission.id = live_streak.id;
    live_streak.event_submission.scoring_rules = Some(ScoringRules::Streak);
    live_streak.event_submission.number_of_values_per_entry = 1;
    live_streak.event_submission.end_observation_date =
        live_streak.event_submission.start_observation_date + time::Duration::days(84);

    let live_read = cache.weather(&live_streak, Duration::from_secs(5)).await;
    let live_value = live_read.value().expect("live event readings were fetched");
    assert!(!live_value.forecasts_unavailable());
    assert_eq!(oracle.events.load(Ordering::SeqCst), 2);
    assert_eq!(oracle.forecasts.load(Ordering::SeqCst), 0);
    assert_eq!(oracle.observations.load(Ordering::SeqCst), 0);
    assert_eq!(cache.weather_fetch(&live_streak).0, LIVE_TTL);
}

/// Once the oracle stores readings for a non-Streak event, early forecasts are not fetched.
#[tokio::test]
async fn event_with_oracle_readings_skips_early_forecasts() {
    let event_body = serde_json::json!({
        "readings": [
            { "target": "KPWM", "metric": "temp_high", "baseline": 68.0, "observed": null }
        ],
        "entries": [],
        "lines": [],
    });
    let oracle = FakeOracle::start_with_event(None, Some(event_body)).await;
    let cache = WeatherCache::new(&oracle.url).unwrap();
    let competition = upcoming(2);

    let read = cache.weather(&competition, Duration::from_secs(5)).await;
    let weather = read.value().expect("event readings fetched");
    assert!(!weather.forecasts_unavailable());
    assert_eq!(weather.forecast("KPWM", Metric::TempHigh), Some(68.0));
    assert_eq!(oracle.events.load(Ordering::SeqCst), 1);
    assert_eq!(oracle.forecasts.load(Ordering::SeqCst), 0);
    assert_eq!(oracle.observations.load(Ordering::SeqCst), 0);
    assert_eq!(cache.weather_fetch(&competition).0, UPCOMING_TTL);
}

/// A Streak season whose rounds stand as `statuses`, a day apart, each with `lines`.
fn season(statuses: &[StreakRoundStatus], lines: Vec<OracleLine>) -> EventRoundsResponse {
    EventRoundsResponse {
        event_id: Uuid::now_v7(),
        streak: coordinator_infra::oracle::StreakConfig {
            total_rounds: statuses.len() as u32,
            round_interval_secs: 86_400,
            observation_window_secs: 86_400,
            strikes_allowed: 1,
            pick_mode: Default::default(),
        },
        current_round: None,
        standings: vec![],
        rounds: (1..)
            .zip(statuses)
            .map(
                |(number, status)| coordinator_infra::oracle::StreakRoundView {
                    round_number: number,
                    status: *status,
                    open_at: start() + time::Duration::days(i64::from(number) - 1),
                    start_observation_date: start() + time::Duration::days(i64::from(number) - 1),
                    end_observation_date: start() + time::Duration::days(i64::from(number)),
                    settled_at: None,
                    lines: lines.clone(),
                    readings: vec![],
                    picks: vec![],
                },
            )
            .collect(),
    }
}
