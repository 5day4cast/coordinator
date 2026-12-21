//! Export the player pages (home, entry form, a queued competition's entry form, help, live
//! leaderboard, picks dialog, My entries) with synthetic data and the bundled assets, for offline
//! screenshots and browser QA.
//! cargo run -p coordinator --example player_ui_fixtures -- /tmp/player-ui
//! Serve the directory (python3 -m http.server) and open `<page>.html`. Scripts are left
//! out so nothing loads or rewrites the page: each file is exactly what the server renders.
use coordinator::{
    api::satellite::sector_loop,
    domain::{
        leaderboard::{Metric, Phase, PickProgress, PickState, Rule},
        watch_videos::WatchLoops,
        ContractFunding, EntryPayment, LedgerEntry, LedgerEscrow, LedgerPayout, LedgerTotals,
        PayoutState, RefundProgress, Returned,
    },
    infra::oracle::{ScoringRules, ValueOptions},
    templates::{
        assets,
        format::Explorers,
        fragments::{
            entry_form::{
                entry_form, Forecasts, NetworkFee, PaidNotice, PayoutDestination, StationForecast,
            },
            leaderboard::{
                leaderboard, leaderboard_scores, LeaderboardRow, LeaderboardView, Ownership,
                PickMark, PickSquare, StationReadings,
            },
            picks::{picks_detail, PickView},
        },
        layouts::base::{base, PageConfig},
        pages::{
            competitions::{
                lobby_page, CompetitionView, ListOptions, Lobby, PoolOf, Queue, QueueView, Tab,
            },
            entries::EntryRow,
            entries_page, help_page,
            watch::Viewer,
            watch_page,
        },
        shared_map::{lat_lon_to_svg, HeatPoint, StationPin},
    },
};
use maud::{html, Markup, PreEscaped};
use std::{error::Error, fs, path::PathBuf};
use time::{Duration, OffsetDateTime};

fn main() -> Result<(), Box<dyn Error>> {
    let output = PathBuf::from(std::env::args().nth(1).ok_or("expected output directory")?);
    fs::create_dir_all(output.join("assets"))?;
    for asset in assets::ALL {
        fs::write(output.join(asset.url.trim_start_matches('/')), asset.bytes)?;
    }
    let now = OffsetDateTime::now_utc();

    let open = competition("open", Phase::Upcoming, now + Duration::hours(5), 4);
    let mut queued = competition("queued", Phase::Upcoming, now + Duration::hours(9), 6);
    queued.queue = Queue::Queued(QueueView {
        min_players: Some(2),
        max_players: 25,
        entries: Some(6),
        max_entries: None,
        held: None,
        pools: vec![],
    });
    let mut live = competition("live", Phase::Live, now - Duration::hours(2), 6);
    live.paid_places = 2;
    live.name = Some("Lake Effect Cup".into());
    let finished = competition("done", Phase::Scored, now - Duration::days(2), 6);
    let mut weekly = competition("weekly", Phase::Upcoming, now + Duration::hours(30), 12);
    weekly.scoring_rules = ScoringRules::Streak;

    let stations = vec![
        station("KORD", "Chicago/O'Hare International, IL", 77.0, 55.0, 7.0),
        station(
            "KJFK",
            "New York/JF Kennedy International, NY",
            73.0,
            59.0,
            8.0,
        ),
    ];
    // The pins sit beside the stations' picks; a queued competition's form adds a "?" to
    // its Win and Entries.
    let pins = vec![
        pin(
            "KORD",
            "ORD",
            "Chicago/O'Hare International, IL",
            41.98,
            -87.90,
        ),
        pin(
            "KJFK",
            "JFK",
            "New York/JF Kennedy International, NY",
            40.64,
            -73.78,
        ),
    ];
    let heat = heat();
    let lobby = Lobby {
        cities: [("KORD", "Chicago, IL"), ("KJFK", "New York, NY")]
            .map(|(id, city)| (id.to_owned(), city.to_owned()))
            .into(),
        weather: ["open", "weekly"]
            .map(|id| {
                (
                    id.to_owned(),
                    (stations.clone(), pins.clone(), heat.clone()),
                )
            })
            .into(),
    };
    let pins_for_board = pins.clone();
    let heat_for_board = heat.clone();
    let forecasts = Forecasts::Ready {
        stations,
        pins,
        heat,
    };
    let payout = PayoutDestination::Address("player@lightning.example".into());
    let entry = entry_form(
        &open,
        &forecasts,
        None,
        &payout,
        NetworkFee::Estimate(437),
        None,
        PaidNotice::default(),
    );
    let entry_queued = entry_form(
        &queued,
        &forecasts,
        None,
        &payout,
        NetworkFee::Estimate(437),
        None,
        PaidNotice::default(),
    );

    let mut rows: Vec<LeaderboardRow> = [
        "npub1pg5z…wz89",
        "npub1v00n…7ef8",
        "npub1z4vy…v9un",
        "test1",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, player)| LeaderboardRow {
        rank: [1, 2, 2, 4][index],
        entry_id: format!("01a0d0f5-0000-7000-8000-00000000000{index}"),
        player: player.into(),
        avatar: [
            Some("rcrf-windy-sunny"),
            None,
            Some("moon-full-moon"),
            Some("ef1991-sunny"),
        ][index]
            .map(Into::into),
        owner: format!("owner-{index}"),
        // Ties at 2nd, across the line the prizes pay to.
        score: [40, 30, 30, 10][index],
        picks: ["RRRROW", "RRRWLO", "RRRWWO", "RWWLKO"][index]
            .chars()
            .zip([
                "Chicago, IL High · 74.0–76.4°F",
                "Chicago, IL Low · Under 56.0°F",
                "Chicago, IL Peak wind · Over 9.5 kt",
                "New York, NY High · Over 72.0°F",
                "New York, NY Low · 59.0–61.0°F",
                "New York, NY Peak wind · Under 8.5 kt",
            ])
            .map(|(mark, pick)| PickSquare {
                mark: match mark {
                    'R' => PickMark::Right,
                    'W' => PickMark::Wrong,
                    'L' => PickMark::LeaningRight,
                    'K' => PickMark::LeaningWrong,
                    _ => PickMark::Open,
                },
                pick: pick.into(),
                captain: false,
            })
            .collect(),
        max: Some([50, 50, 40, 30][index]),
    })
    .collect();
    // A long board, so only its top rows show until Show all; the viewer's is 20th.
    let last = rows[3].clone();
    rows.extend((4..24).map(|index| LeaderboardRow {
        rank: 5 + (index - 4) / 3 * 3,
        entry_id: format!("01a0d0f5-0000-7000-8000-{index:012}"),
        player: format!("player{index}"),
        avatar: None,
        owner: format!("owner-{index}"),
        score: 9 - (index as i32 - 4) / 3,
        ..last.clone()
    }));
    let mut board = LeaderboardView {
        rows,
        phase: Phase::Live,
        updated_at: Some(now - Duration::minutes(2)),
        any_readings: true,
        unverified: false,
        readings: vec![
            StationReadings {
                station_id: "KORD".into(),
                city: Some("Chicago, IL".into()),
                high: Some(74.0),
                low: Some(57.0),
                wind: Some(9.0),
            },
            StationReadings {
                station_id: "KJFK".into(),
                city: Some("New York, NY".into()),
                high: Some(71.0),
                low: Some(60.0),
                wind: Some(12.0),
            },
        ],
        pins: pins_for_board,
        heat: heat_for_board,
        ownership: vec![
            Ownership {
                station_id: "KORD".into(),
                city: Some("Chicago, IL".into()),
                metric: Metric::TempHigh,
                forecast: Some(77.0),
                observed: Some(74.0),
                rule: Some(line(-3.6, -1.0)),
                counts: [1, 2, 1],
                right: Some(1),
                locked: false,
            },
            Ownership {
                station_id: "KORD".into(),
                city: Some("Chicago, IL".into()),
                metric: Metric::TempLow,
                forecast: Some(58.0),
                observed: Some(60.0),
                rule: Some(line(-1.0, 1.0)),
                counts: [1, 1, 2],
                right: Some(2),
                locked: false,
            },
            Ownership {
                station_id: "KJFK".into(),
                city: Some("New York, NY".into()),
                metric: Metric::TempHigh,
                forecast: Some(72.0),
                observed: None,
                rule: Some(line(-1.0, 1.0)),
                counts: [2, 1, 1],
                right: None,
                locked: false,
            },
            Ownership {
                station_id: "KJFK".into(),
                city: Some("New York, NY".into()),
                metric: Metric::WindSpeed,
                forecast: Some(8.0),
                observed: Some(12.0),
                rule: Some(line(0.5, 2.5)),
                counts: [3, 0, 1],
                right: Some(2),
                locked: true,
            },
        ],
    };
    // Enough cities that pick ownership pages past its first six.
    let chicago = board.ownership[..2].to_vec();
    for (station_id, city) in [
        ("KDEN", "Denver, CO"),
        ("KMIA", "Miami, FL"),
        ("KSEA", "Seattle, WA"),
        ("KPHX", "Phoenix, AZ"),
        ("KBOS", "Boston, MA"),
        ("KATL", "Atlanta, GA"),
        ("KMSP", "Minneapolis, MN"),
    ] {
        board.ownership.extend(chicago.iter().map(|row| Ownership {
            station_id: station_id.into(),
            city: Some(city.into()),
            ..row.clone()
        }));
    }
    // Rows arrive after the page loads; here they are put where they land, the 20th
    // marked as the viewer's own as page.js would.
    let mut shown = live.clone();
    shown.total_entries = 0;
    let scores = leaderboard_scores(&live, &board, now)
        .into_string()
        .replace(
            r#"<tr class="is-clickable is-more" data-owner="owner-19""#,
            r#"<tr class="is-clickable is-more is-own" data-owner="owner-19""#,
        );
    let board_page = leaderboard(&shown, now).into_string().replace(
        r#"<p class="empty-state">No entries yet.</p>"#,
        &format!(r#"<input id="leaderboardShowAll" class="is-sr-only" type="checkbox">{scores}"#),
    );

    let picks: Vec<PickProgress> = vec![
        pick(
            "KDEN",
            Metric::TempHigh,
            ValueOptions::Over,
            66.0,
            (-3.6, -1.0),
            None,
        ),
        pick(
            "KDEN",
            Metric::TempLow,
            ValueOptions::Over,
            55.0,
            (0.4, 4.0),
            None,
        ),
        pick(
            "KDEN",
            Metric::WindSpeed,
            ValueOptions::Under,
            11.0,
            (0.5, 2.5),
            None,
        ),
        pick(
            "KJFK",
            Metric::TempHigh,
            ValueOptions::Under,
            73.0,
            (-3.6, -1.0),
            Some(71.0),
        ),
        pick(
            "KJFK",
            Metric::TempLow,
            ValueOptions::Par,
            59.0,
            (0.4, 4.0),
            Some(61.0),
        ),
    ];
    let views: Vec<PickView> = picks
        .iter()
        .map(|pick| PickView {
            pick,
            station_name: Some(match pick.station_id.as_str() {
                "KDEN" => "Denver International, CO".into(),
                _ => "New York/JF Kennedy International, NY".into(),
            }),
        })
        .collect();
    let dialog = html! {
        div class="modal is-active" {
            div class="modal-background" {}
            div class="modal-content" {
                div class="box" id="entryValues" {
                    (picks_detail("01a0d0f5-0000-7000-8000-000086708c73", &views, Phase::Live,
                        Some(now - Duration::minutes(1)), now))
                }
            }
        }
    };

    // Every status, and the longest notes the Returned column and the details hold.
    let mut pool = competition("pool", Phase::Live, now - Duration::hours(2), 6);
    pool.queue = Queue::Pool(PoolOf {
        parent_id: "queued".into(),
        index: Some(2),
    });
    let waiting = competition("waiting", Phase::AwaitingResult, now - Duration::days(1), 6);
    let expired = competition("expired", Phase::Expired, now - Duration::days(9), 6);
    let cancelled = competition("cancelled", Phase::Cancelled, now - Duration::days(3), 1);
    let won = LedgerPayout {
        id: "01a0d0f5-0000-7000-8000-0000000000aa".into(),
        sats: 120_000,
        initiated_at: Some(now),
        state: PayoutState::Settled(Some(now)),
    };
    let held = LedgerEscrow {
        sats: 5_587,
        opens_at: Some(now + Duration::hours(6)),
        spent_into_pool: false,
        written_off: false,
        refund: None,
        vtxo: Some(format!("{}:0", "e".repeat(64))),
    };
    let ledger: Vec<(LedgerEntry, &CompetitionView)> = vec![
        (ledger_entry(1, now), &open),
        (ledger_entry(2, now), &pool),
        (ledger_entry(3, now), &waiting),
        (
            LedgerEntry {
                payout: Some(won),
                funding: Some(ContractFunding {
                    txid: "f".repeat(64),
                    vout: 0,
                }),
                ..ledger_entry(4, now)
            },
            &finished,
        ),
        (ledger_entry(5, now), &expired),
        (
            LedgerEntry {
                escrow: Some(held),
                ..ledger_entry(6, now)
            },
            &cancelled,
        ),
    ];
    let returned: Vec<Returned> = ledger
        .iter()
        .map(|(entry, competition)| entry.returned(Some(competition.phase), now))
        .collect();
    let mut totals = LedgerTotals::default();
    let entry_rows: Vec<EntryRow> = ledger
        .iter()
        .zip(&returned)
        .map(|((entry, competition), returned)| {
            totals.add(entry, returned);
            EntryRow {
                entry,
                competition: Some(competition),
                cities: cities_of(competition),
                returned,
            }
        })
        .collect();
    let explorers = Explorers {
        chain: "https://mempool.example",
        ark: "https://ark.example",
    };
    let entries = entries_page(&entry_rows, &totals, 31, None, explorers, &[], &[]);

    let lobby_competitions = [
        open.clone(),
        queued.clone(),
        weekly,
        live.clone(),
        finished.clone(),
    ];
    let open_tab = ListOptions {
        tab: Tab::Open,
        ..Default::default()
    };
    let pages: [(&str, Markup); 9] = [
        (
            "home",
            lobby_page(&lobby_competitions, &ListOptions::default(), &lobby, now),
        ),
        (
            "home-open",
            lobby_page(&lobby_competitions, &open_tab, &lobby, now),
        ),
        ("entry", entry),
        ("entry-queued", entry_queued),
        ("help", help_page(false)),
        ("leaderboard", PreEscaped(board_page)),
        ("picks", html! { (PreEscaped(scores)) (dialog) }),
        ("entries", entries),
        (
            "watch",
            watch_page("lobby", Viewer::Unnamed, &[], &WatchLoops::default()),
        ),
    ];
    let config = PageConfig {
        title: "Offline player UI QA",
        api_base: "",
        oracle_base: "",
        network: "signet",
        wasm_version: "offline-fixture",
        recovery: coordinator::templates::components::RecoveryHelp::FileAndRelays,
        satchel_url: None,
        // Set, so the fixtures show the Watch party tab and its five-tab navbar.
        chat_relay: Some("wss://relay.example/chat-relay"),
        profile_relays: &[],
        feedback: false,
        mainnet_signup: true,
        songs: &["https://songs.example/Song.mp3".to_owned()],
        satellite_url: "/satellite.mp4",
        google_drive_client_id: None,
        google_drive_oauth_url: None,
        google_drive_api_url: None,
        request_id: None,
        telemetry_enabled: false,
    };
    for (name, content) in pages {
        let page = without_scripts(&base(&config, content).into_string());
        fs::write(output.join(format!("{name}.html")), page)?;
    }
    Ok(())
}

fn without_scripts(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    let mut rest = page;
    while let Some(start) = rest.find("<script") {
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find("</script>")
            .map_or(rest.len(), |end| start + end + "</script>".len());
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn competition(id: &str, phase: Phase, start: OffsetDateTime, entries: u64) -> CompetitionView {
    CompetitionView {
        id: id.into(),
        phase,
        start,
        end: start + Duration::DAY,
        signing: start + Duration::DAY + Duration::minutes(5),
        expiry: None,
        entry_fee: 5_000,
        ticket_price: 5_150,
        // What a ticket issued now adds, as the pages get it from the fee estimate.
        network_fee: Some(437),
        service_fee_percent: "3%".into(),
        total_pool: 30_000,
        total_entries: entries,
        total_allowed_entries: 6,
        paid_places: 1,
        can_enter: phase == Phase::Upcoming,
        number_of_values_per_entry: 6,
        max_entries_per_player: 1,
        name: Some("Jet Stream Tour".into()),
        locations: vec!["KORD".into(), "KJFK".into()],
        scoring_rules: ScoringRules::Lines,
        metrics: Metric::DEFAULT.to_vec(),
        window_shape: None,
        refunds: RefundProgress::default(),
        pot_refunded: false,
        refund_shares: None,
        queue: Queue::Single,
        unlisted: false,
        funding: None,
        streak: None,
    }
}

/// More than a row names for the pool's contest.
fn cities_of(competition: &CompetitionView) -> Vec<&'static str> {
    match competition.id.as_str() {
        "pool" => vec![
            "Winston-Salem, NC",
            "Truth or Consequences, NM",
            "Mount Washington, NH",
            "Saint Petersburg, FL",
            "Oklahoma City, OK",
        ],
        _ => vec!["Chicago, IL", "New York, NY"],
    }
}

fn ledger_entry(index: u8, now: OffsetDateTime) -> LedgerEntry {
    LedgerEntry {
        entry_id: format!("01a0d0f5-0000-7000-8000-00000000000{index}"),
        competition_id: "done".into(),
        start_time: String::new(),
        payment_hash: "a".repeat(64),
        payment: Some(EntryPayment {
            entry_fee_sats: 5_000,
            service_fee_sats: 150,
            network_fee_sats: 437,
            total_sats: 5_587,
            paid_at: Some(now - Duration::hours(4)),
        }),
        lightning_settled: true,
        lightning_released_at: None,
        escrow: None,
        payout: None,
        funding: None,
    }
}

fn station(id: &str, name: &str, high: f64, low: f64, wind: f64) -> StationForecast {
    StationForecast {
        station_id: id.into(),
        station_name: Some(name.into()),
        satellite_loop: name
            .rsplit(", ")
            .next()
            .and_then(|state| sector_loop(state, -87.9))
            .map(Into::into),
        forecasts: vec![
            (Metric::TempHigh, Some(high), Some(line(-3.6, -1.0))),
            (Metric::TempLow, Some(low), Some(line(0.4, 4.0))),
            (Metric::WindSpeed, Some(wind), Some(line(0.5, 2.5))),
        ],
    }
}

/// Late spring highs across the country, which colour the maps' land.
fn heat() -> Vec<HeatPoint> {
    [
        (47.45, -122.31, 64.0),
        (45.59, -122.6, 66.0),
        (37.62, -122.37, 68.0),
        (33.94, -118.41, 74.0),
        (33.43, -112.01, 96.0),
        (36.08, -115.15, 90.0),
        (43.56, -116.22, 72.0),
        (40.79, -111.97, 75.0),
        (45.81, -108.54, 70.0),
        (39.86, -104.67, 74.0),
        (35.04, -106.61, 82.0),
        (31.81, -106.38, 90.0),
        (46.77, -100.75, 66.0),
        (44.88, -93.22, 70.0),
        (41.3, -95.89, 75.0),
        (39.3, -94.71, 79.0),
        (35.39, -97.6, 84.0),
        (32.9, -97.04, 88.0),
        (29.98, -95.34, 89.0),
        (29.99, -90.25, 88.0),
        (35.04, -89.98, 85.0),
        (38.75, -90.37, 80.0),
        (33.64, -84.43, 84.0),
        (30.49, -81.69, 86.0),
        (25.8, -80.29, 88.0),
        (35.21, -80.94, 82.0),
        (38.85, -77.04, 76.0),
        (42.21, -83.35, 74.0),
        (42.94, -78.73, 68.0),
        (42.36, -71.01, 66.0),
        (43.65, -70.31, 62.0),
        (46.87, -68.02, 58.0),
    ]
    .into_iter()
    .filter_map(|(lat, lon, high)| {
        let (svg_x, svg_y) = lat_lon_to_svg(lat, lon)?;
        Some(HeatPoint { svg_x, svg_y, high })
    })
    .collect()
}

fn pin(id: &str, label: &str, name: &str, lat: f64, lon: f64) -> StationPin {
    let (svg_x, svg_y) = lat_lon_to_svg(lat, lon).expect("in the continental US");
    StationPin {
        station_id: id.into(),
        label: label.into(),
        name: name.into(),
        state: name.rsplit(", ").next().unwrap_or_default().into(),
        svg_x,
        svg_y,
    }
}

fn line(lower: f64, upper: f64) -> Rule {
    Rule::Line { lower, upper }
}

fn pick(
    station: &str,
    metric: Metric,
    choice: ValueOptions,
    forecast: f64,
    (lower, upper): (f64, f64),
    observed: Option<f64>,
) -> PickProgress {
    let hit = observed.is_some_and(|value| match choice {
        ValueOptions::Under => value < forecast + lower,
        ValueOptions::Par => (forecast + lower..=forecast + upper).contains(&value),
        ValueOptions::Over => value > forecast + upper,
        ValueOptions::Dry | ValueOptions::Rain | ValueOptions::Mix | ValueOptions::Snow => {
            ValueOptions::from_phase_code(value).as_ref() == Some(&choice)
        }
    });
    PickProgress {
        station_id: station.into(),
        metric,
        pick: choice,
        captain: false,
        rules: ScoringRules::Lines,
        rule: Some(line(lower, upper)),
        forecast: Some(forecast),
        observed,
        state: match (observed, hit) {
            (None, _) => PickState::Pending,
            (Some(_), true) => PickState::OnTrack,
            (Some(_), false) => PickState::OffTrack,
        },
        points: if hit { 10 } else { 0 },
        hit,
        hours_covered: 9.0,
        hours_total: 24.0,
    }
}
