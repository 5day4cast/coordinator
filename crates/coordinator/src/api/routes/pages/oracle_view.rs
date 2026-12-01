//! The oracle's stations as the public pages show them: by id, with the
//! names players know, pinned on the map, and with their forecasts.

use std::collections::{HashMap, HashSet};

use crate::domain::leaderboard::{CompetitionWeather, Metric};
use crate::infra::oracle::ScoringRules;
use crate::infra::oracle_weather::Station;
use crate::templates::{
    format::city_name,
    fragments::entry_form::StationForecast,
    shared_map::{lat_lon_to_svg, StationPin},
};

/// The oracle's stations by id.
pub type StationsById = HashMap<String, Station>;

pub fn stations_by_id(stations: &[Station]) -> StationsById {
    stations
        .iter()
        .map(|station| (station.station_id.clone(), station.clone()))
        .collect()
}

/// Each of `locations` with the forecasts the oracle compares picks with, and what each pick is
/// scored against under `rules`.
pub fn station_forecasts(
    locations: &[String],
    metrics: &[Metric],
    rules: ScoringRules,
    weather: &CompetitionWeather,
    stations: &StationsById,
) -> Vec<StationForecast> {
    locations
        .iter()
        .map(|station_id| StationForecast {
            station_id: station_id.clone(),
            station_name: station_name(stations, station_id),
            satellite_loop: stations.get(station_id).and_then(|station| {
                crate::api::satellite::sector_loop(&station.state, station.longitude)
            }),
            forecasts: metrics
                .iter()
                .map(|metric| {
                    (
                        *metric,
                        weather.forecast(station_id, *metric),
                        weather.rule(rules, station_id, *metric),
                    )
                })
                .collect(),
        })
        .collect()
}

/// Map pins for `locations` the oracle knows, named by their city.
pub fn station_pins(locations: &[String], stations: &StationsById) -> Vec<StationPin> {
    locations
        .iter()
        .filter_map(|station_id| {
            let station = stations.get(station_id)?;
            let (svg_x, svg_y) = lat_lon_to_svg(station.latitude, station.longitude)?;
            let label = if station.iata_id.trim().is_empty() {
                station_id.trim_start_matches('K').to_owned()
            } else {
                station.iata_id.trim().to_owned()
            };
            Some(StationPin {
                station_id: station_id.clone(),
                label,
                name: station_name(stations, station_id)
                    .map(|name| city_name(&name))
                    .unwrap_or_else(|| station_id.clone()),
                state: station.state.trim().to_owned(),
                svg_x,
                svg_y,
            })
        })
        .collect()
}

/// A station's name as players know it: `Portland International, ME`.
pub fn station_name(stations: &StationsById, station_id: &str) -> Option<String> {
    spelled_out(stations.get(station_id)?)
}

/// The stations whose code, name or city has `search` in it, ignoring case: what a search of
/// the competitions finds by station.
pub fn stations_named(stations: &[Station], search: &str) -> HashSet<String> {
    let search = search.to_lowercase();
    stations
        .iter()
        .filter(|station| {
            station.station_id.to_lowercase().contains(&search)
                || spelled_out(station).is_some_and(|name| {
                    name.to_lowercase().contains(&search)
                        || city_name(&name).to_lowercase().contains(&search)
                })
        })
        .map(|station| station.station_id.clone())
        .collect()
}

fn spelled_out(station: &Station) -> Option<String> {
    let name = station
        .station_name
        .split_whitespace()
        .map(|word| match word {
            "Intl" => "International",
            "Rgnl" => "Regional",
            "Muni" => "Municipal",
            "Fld" => "Field",
            "Arpt" => "Airport",
            word => word,
        })
        .collect::<Vec<_>>()
        .join(" ");
    if name.is_empty() {
        return None;
    }
    Some(match station.state.trim() {
        "" => name,
        state => format!("{name}, {state}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_names_are_spelled_out() {
        let station = Station {
            station_id: "KPWM".into(),
            station_name: "Portland Intl".into(),
            state: "ME".into(),
            iata_id: "PWM".into(),
            elevation_m: None,
            latitude: 43.6,
            longitude: -70.3,
        };
        let stations = stations_by_id(&[station]);
        assert_eq!(
            station_name(&stations, "KPWM").as_deref(),
            Some("Portland International, ME")
        );
        assert_eq!(station_name(&stations, "KXXX"), None);
    }

    #[test]
    fn stations_are_found_by_code_name_or_city() {
        let station = |id: &str, name: &str, state: &str| Station {
            station_id: id.into(),
            station_name: name.into(),
            state: state.into(),
            iata_id: String::new(),
            elevation_m: None,
            latitude: 0.0,
            longitude: 0.0,
        };
        let stations = [
            station("PANC", "Anchorage/Ted Stevens Intl", "AK"),
            station("KPWM", "Portland Intl", "ME"),
            station("KPDX", "Portland Intl", "OR"),
            station("KSJN", "St Johns Ind Arpt", "AZ"),
        ];
        let found = |search: &str| {
            let mut found: Vec<_> = stations_named(&stations, search).into_iter().collect();
            found.sort();
            found
        };
        assert_eq!(found("anchorage, ak"), ["PANC"]);
        assert_eq!(found("Ted Stevens"), ["PANC"]);
        assert_eq!(found("portland"), ["KPDX", "KPWM"]);
        assert_eq!(found("Portland, ME"), ["KPWM"]);
        assert_eq!(found("St Johns, AZ"), ["KSJN"]);
        assert_eq!(found("St Johns Ind"), ["KSJN"]);
        assert_eq!(found("portland international"), ["KPDX", "KPWM"]);
        assert_eq!(found("kpwm"), ["KPWM"]);
        assert!(found("Boston").is_empty());
    }
}
