use super::*;
use serde_json::json;

fn active() -> Outlook {
    Outlook {
        wind: Some(Wind {
            knots: 14,
            from_degrees: None,
        }),
        liquid_inches: Some(0.1),
        rain_inches: None,
        snow_inches: Some(0.5),
    }
}

#[test]
fn only_common_weather_with_oracle_evidence_is_scored() {
    let draft = Draft::assess(
        &Policy::default(),
        [
            ("calm".into(), Outlook::default()),
            ("a".into(), active()),
            ("b".into(), active()),
        ],
    );
    assert_eq!(draft.requested(), ["precip_amt", "snow_amt"]);
    let report: WindowCompatibilityReport = serde_json::from_value(json!({
        "forecasts": [
            {"station_id":"a","metric":"precip_amt","baseline_available":true},
            {"station_id":"b","metric":"precip_amt","baseline_available":true},
            {"station_id":"a","metric":"snow_amt","baseline_available":true},
            {"station_id":"b","metric":"snow_amt","baseline_available":true}],
        "stations":[{"station_id":"a","mrms_precipitation_source":"recently_observed","climate_snow_source":"recently_observed"},
        {"station_id":"b","mrms_precipitation_source":"recently_observed"}]
    })).unwrap();
    let slate = draft.confirm(Some(&report)).recommend(2).unwrap();
    assert!(slate.admits("a") && slate.admits("b") && !slate.admits("calm"));
    assert_eq!(
        slate.fields(),
        ["temp_high", "temp_low", "wind_speed", "precip_amt"]
    );
}

#[test]
fn rain_has_its_own_baseline_and_can_use_fixed_hour_reports() {
    let draft = || {
        Draft::assess(
            &Policy::default(),
            [(
                "a".into(),
                Outlook {
                    rain_inches: Some(0.1),
                    ..active()
                },
            )],
        )
    };
    assert_eq!(draft().requested(), ["precip_amt", "rain_amt", "snow_amt"]);
    let fields = |station: serde_json::Value, rain_available: bool| {
        let report: WindowCompatibilityReport = serde_json::from_value(json!({
            "forecasts": [
                {"station_id":"a","metric":"precip_amt","baseline_available":true},
                {"station_id":"a","metric":"rain_amt","baseline_available":rain_available},
                {"station_id":"a","metric":"snow_amt","baseline_available":true}],
            "stations": [station]
        }))
        .unwrap();
        draft()
            .confirm(Some(&report))
            .recommend(1)
            .unwrap()
            .fields()
    };
    let all = json!({"station_id":"a", "mrms_precipitation_source":"recently_observed",
        "climate_snow_source":"recently_observed"});
    assert_eq!(
        fields(all.clone(), true),
        [
            "temp_high",
            "temp_low",
            "wind_speed",
            "precip_amt",
            "rain_amt",
            "snow_amt"
        ]
    );
    assert_eq!(
        fields(all, false),
        [
            "temp_high",
            "temp_low",
            "wind_speed",
            "precip_amt",
            "snow_amt"
        ]
    );
    let fixed = json!({"station_id":"a", "fixed_hour_precipitation_source":"recently_observed"});
    assert_eq!(
        fields(fixed, true),
        ["temp_high", "temp_low", "wind_speed", "rain_amt"]
    );
    assert_eq!(
        draft().confirm(None).recommend(1).unwrap().fields(),
        ["temp_high", "temp_low", "wind_speed"]
    );
}

#[test]
fn bad_forecasts_and_duplicates_cannot_fill_a_group() {
    let draft = || {
        Draft::assess(
            &Policy::default(),
            [
                (
                    "a".into(),
                    Outlook {
                        wind: Some(Wind {
                            knots: 13,
                            from_degrees: None,
                        }),
                        liquid_inches: Some(f64::INFINITY),
                        rain_inches: Some(0.099),
                        snow_inches: Some(0.49),
                    },
                ),
                ("a".into(), active()),
            ],
        )
    };
    assert!(draft().requested().is_empty());
    assert!(draft().confirm(None).recommend(2).is_none());
    assert!(draft().confirm(None).recommend(0).is_none());
    assert_eq!(
        draft().confirm(None).recommend(1).unwrap().fields(),
        ["temp_high", "temp_low"]
    );
}

#[test]
fn early_daily_open_requires_a_matching_forecast_cutoff() {
    let snapshot = |hours: i64| {
        serde_json::to_vec(&json!({
            "version": 1, "trained_at": 1000, "lead_hours": hours,
            "wind": {"estimator": "logistic", "probabilities": vec![0.7; 101]}
        }))
        .unwrap()
    };
    // The keep-open check at 05:26 UTC targets 06:00 UTC the next day.
    let early = 24 * 3600 + 34 * 60;
    assert!(Policy::load(&snapshot(25), 1001, early).is_ok());
    assert!(Policy::load(&snapshot(24), 1001, early).is_err());
    assert!(Policy::load(&snapshot(25), 1001, 25 * 3600 - 1801).is_err());
    assert!(Policy::load(&snapshot(26), 1001, 26 * 3600).is_err());
}

#[test]
fn loaded_curve_can_suppress_but_never_manufacture_weather() {
    let mut probabilities = vec![1.0; 101];
    probabilities[14] = 0.49;
    let mut model = json!({"version":1,"lead_hours":12,"trained_at":1000,"wind":{"estimator":"logistic","probabilities":probabilities}});
    let bytes = |v: &serde_json::Value| serde_json::to_vec(v).unwrap();
    let policy = Policy::load(&bytes(&model), 1001, 43200).unwrap();
    for (wind, expected) in [(None, 2), (Some(2.), 2), (Some(14.), 2), (Some(15.), 3)] {
        let draft = Draft::assess(
            &policy,
            [(
                "x".into(),
                Outlook {
                    wind: wind.map(|value| Wind {
                        knots: value as i64,
                        from_degrees: None,
                    }),
                    ..active()
                },
            )],
        );
        assert_eq!(
            draft.confirm(None).recommend(1).unwrap().fields().len(),
            expected
        );
    }
    assert!(Policy::load(&bytes(&model), 999, 43200).is_err());
    assert!(Policy::load(&bytes(&model), 605801, 43200).is_err());
    assert!(Policy::load(&bytes(&model), 1000, 7200).is_err());
    model["wind"]["probabilities"][0] = json!(1.1);
    assert!(Policy::load(&bytes(&model), 1000, 43200).is_err());
    model["wind"]["probabilities"] = json!([]);
    assert!(Policy::load(&bytes(&model), 1000, 43200).is_err());
}

fn snow_station<'a>(id: &'a str, state: &'a str, location: (f64, f64)) -> regional::Station<'a> {
    regional::Station {
        id,
        state,
        location,
        high_f: 32,
        low_f: 16,
        outlook: Outlook {
            wind: Some(Wind {
                knots: 20,
                from_degrees: None,
            }),
            snow_inches: Some(3.),
            liquid_inches: None,
            rain_inches: None,
        },
    }
}

#[test]
fn wind_and_snow_requires_a_local_group_and_confirmed_snow_at_every_station() {
    let detect = || {
        regional::RegionalDraft::detect(
            &Policy::default(),
            [
                snow_station("KDEN", "CO", (39.86, -104.67)),
                snow_station("KBOS", "MA", (42.36, -71.01)),
                snow_station("KPVD", "RI", (41.73, -71.43)),
                snow_station("KPWM", "ME", (43.65, -70.31)),
                snow_station("KBDL", "CT", (41.94, -72.68)),
            ],
            3,
            20,
            300.,
        )
        .unwrap()
    };
    assert_eq!(detect().ids(), ["KBOS", "KPVD", "KPWM", "KBDL"]);
    assert_eq!(detect().requested(), ["snow_amt"]);
    assert!(detect().confirm(None).is_none());
    let ids = ["KBOS", "KPVD", "KPWM"];
    let report: WindowCompatibilityReport = serde_json::from_value(json!({
        "forecasts":ids.map(|id|json!({"station_id":id,"metric":"snow_amt","baseline_available":true})),
        "stations":ids.map(|id|json!({"station_id":id,"climate_snow_source":"recently_observed"}))
    })).unwrap();
    let event = detect().confirm(Some(&report)).unwrap();
    assert_eq!(event.name, "New England Wind and Snow");
    assert_eq!(
        event.recommendation.fields(),
        ["temp_high", "temp_low", "wind_speed", "snow_amt"]
    );
    assert!(ids.iter().all(|id| event.recommendation.admits(id)));
    assert!(!event.recommendation.admits("KBDL"));
}

#[test]
fn nearby_airports_and_invalid_positions_cannot_invent_a_regional_event() {
    let points = [
        snow_station("a", "MA", (42., -71.)),
        snow_station("a", "MA", (43., -72.)),
        snow_station("b", "MA", (42.01, -71.)),
        snow_station("c", "NH", (43., -71.)),
        snow_station("d", "ME", (f64::NAN, -70.)),
        snow_station("e", "WA", (47., -122.)),
    ];
    assert!(regional::RegionalDraft::detect(&Policy::default(), points, 3, 20, 600.).is_none());
}

#[test]
fn heat_is_a_temperature_event_even_when_no_other_metric_is_usable() {
    let points = ["a", "b", "c"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| regional::Station {
            high_f: 100,
            low_f: 71,
            outlook: Outlook::default(),
            ..snow_station(id, "AZ", (33. + i as f64, -112.))
        });
    let event = regional::RegionalDraft::detect(&Policy::default(), points, 3, 20, 300.)
        .unwrap()
        .confirm(None)
        .unwrap();
    assert_eq!(event.name, "Southwest Heat");
    assert_eq!(event.recommendation.fields(), ["temp_high", "temp_low"]);
}

#[test]
fn peak_direction_never_comes_from_a_weaker_period_or_conflicting_maxima() {
    let ne = Wind {
        knots: 21,
        from_degrees: Some(45),
    };
    let west = Wind {
        knots: 26,
        from_degrees: Some(270),
    };
    assert_eq!(Wind::peak([ne, west]).unwrap().from_degrees, Some(270));
    assert_eq!(
        Wind::peak([ne, Wind { knots: 21, ..west }])
            .unwrap()
            .from_degrees,
        None
    );
    assert!(Wind::peak([Wind { knots: -1, ..west }]).is_none());
}

#[test]
fn coastal_signal_requires_northeast_winds_above_twenty_knots_and_scored_precipitation() {
    let ids = ["KBOS", "KPVD", "KPWM"];
    let report:WindowCompatibilityReport = serde_json::from_value(json!({
        "forecasts":ids.map(|id|json!({"station_id":id,"metric":"precip_amt","baseline_available":true})),
        "stations":ids.map(|id|json!({"station_id":id,"mrms_precipitation_source":"recently_observed"}))
    })).unwrap();
    let detect = |knots, from_degrees, state: &str| {
        let stations = ids
            .into_iter()
            .zip([(42.36, -71.01), (41.73, -71.43), (43.65, -70.31)])
            .map(|(id, location)| regional::Station {
                high_f: 47,
                low_f: 37,
                outlook: Outlook {
                    wind: Some(Wind {
                        knots,
                        from_degrees,
                    }),
                    liquid_inches: Some(0.8),
                    rain_inches: None,
                    snow_inches: None,
                },
                ..snow_station(id, state, location)
            });
        regional::RegionalDraft::detect(&Policy::default(), stations, 3, 20, 350.).unwrap()
    };
    for direction in [23, 45, 67] {
        let event = detect(21, Some(direction), "MA")
            .confirm(Some(&report))
            .unwrap();
        assert_eq!(event.name, "New England NE Winds and Precipitation");
        assert!(event.evidence.contains("Possible nor'easter"));
        assert_eq!(
            event.recommendation.fields(),
            ["temp_high", "temp_low", "wind_speed", "precip_amt"]
        );
    }
    for (speed, dir, state) in [
        (20, Some(45), "MA"),
        (21, None, "MA"),
        (21, Some(68), "MA"),
        (21, Some(22), "MA"),
        (21, Some(45), "CO"),
    ] {
        assert!(detect(speed, dir, state)
            .confirm(Some(&report))
            .unwrap()
            .evidence
            .is_empty());
    }
    assert!(detect(21, Some(45), "MA").confirm(None).is_none());
}

fn guidance_row(product: serde_json::Value) -> serde_json::Value {
    json!({
        "product": product, "issued": 990, "expires": 1100, "start": 2000, "end": 3000,
        "stations": {"KBOS": [42.36, -71.01], "KPVD": [41.73, -71.43], "KPWM": [43.65, -70.31]}
    })
}

fn guided(rows: Vec<serde_json::Value>) -> Option<regional::RegionalDraft> {
    let bytes = serde_json::to_vec(&json!({"version":1, "updated":1000, "rows":rows})).unwrap();
    let areas = regional::Bulletins::load(&bytes, 1001, 2000)?;
    let stations = [
        ("KBOS", (42.36, -71.01)),
        ("KPVD", (41.73, -71.43)),
        ("KPWM", (43.65, -70.31)),
    ]
    .map(|(id, at)| regional::Station {
        outlook: active(),
        ..snow_station(id, "MA", at)
    });
    regional::RegionalDraft::detect_with_bulletins(
        &Policy::default(),
        stations,
        3,
        20,
        350.,
        &areas,
    )
}

#[test]
fn official_guidance_is_scoped_to_its_area_time_and_forecast_fields() {
    let valid = guidance_row(json!({"nws":"Tropical Storm Watch"}));
    let event = guided(vec![json!(null), valid.clone()])
        .unwrap()
        .confirm(None)
        .unwrap();
    assert_eq!(event.name, "New England Wind");
    assert!(event.evidence.contains("NWS Tropical Storm Watch"));
    assert_eq!(
        event.recommendation.fields(),
        ["temp_high", "temp_low", "wind_speed"]
    );
    for (key, value) in [
        ("expires", 1001),
        ("start", 88400),
        ("end", 2000),
        ("issued", 1002),
    ] {
        let mut row = valid.clone();
        if key == "start" {
            row["end"] = json!(90400);
        }
        if key == "end" {
            row["start"] = json!(1500);
        }
        row[key] = json!(value);
        assert!(guided(vec![row]).is_none());
    }
    let mut moved = valid;
    moved["stations"]["KBOS"][0] = json!(42.4);
    assert!(guided(vec![moved]).is_none());
    for updated in [1002, -800] {
        let bytes =
            serde_json::to_vec(&json!({"version":1, "updated":updated, "rows":[]})).unwrap();
        assert!(regional::Bulletins::load(&bytes, 1001, 2000).is_none());
    }
}

#[test]
fn advisories_outlooks_and_warnings_remain_distinct_and_require_compatible_weather() {
    let advisory = guidance_row(json!({"nws":"Wind Advisory"}));
    let outlook = guidance_row(json!({"spc":{"layer":"tornado","level":5}}));
    let event = guided(vec![advisory, outlook.clone()])
        .unwrap()
        .confirm(None)
        .unwrap();
    assert!(event
        .evidence
        .contains("SPC 5% tornado risk within 25 miles"));
    assert!(!event.name.contains("Tornado"));
    let warning = guidance_row(json!({"nws":"Dust Storm Warning"}));
    let event = guided(vec![outlook, warning])
        .unwrap()
        .confirm(None)
        .unwrap();
    assert!(event.evidence.contains("Dust Storm Warning"));
    for event in [
        "Flood Watch",
        "Ice Storm Warning",
        "Blizzard Warning",
        "Snow Squall Warning",
        "Lake Effect Snow Warning",
        "Winter Storm Watch",
    ] {
        let draft = guided(vec![guidance_row(json!({"nws":event}))]).unwrap();
        assert!(draft.confirm(None).is_none());
    }
    for unknown in [
        json!({"nws":"Tornado Warning"}),
        json!({"nws":"Flash Flood Warning"}),
        json!({"nws":"Civil Emergency Message"}),
        json!({"spc":{"layer":"hail","level":255}}),
    ] {
        assert!(guided(vec![guidance_row(unknown)]).is_none());
    }
}
