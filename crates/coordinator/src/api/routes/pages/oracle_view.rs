//! The oracle's stations as the public pages show them: by id, with the
//! names players know, pinned on the map, and with their forecasts.

use std::collections::{HashMap, HashSet};

use crate::domain::leaderboard::{CompetitionWeather, Metric};
use crate::infra::admin_weather::Candidate;
use crate::infra::oracle::ScoringRules;
use crate::infra::oracle_weather::Station;
use crate::infra::satellite_manifest::SatelliteManifest;
use crate::templates::{
    format::city_name,
    fragments::entry_form::{SatelliteLoop, StationForecast},
    pages::watch::TuningCity,
    shared_map::{lat_lon_to_svg, HeatPoint, StationPin},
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
    satellite_manifest: Option<&SatelliteManifest>,
) -> Vec<StationForecast> {
    locations
        .iter()
        .map(|station_id| StationForecast {
            station_id: station_id.clone(),
            station_name: station_name(stations, station_id),
            satellite_loop: stations.get(station_id).and_then(|station| {
                let sector = crate::api::satellite::sector_for(&station.state, station.longitude)?;
                let mut view_urls = HashMap::new();
                if let Some(manifest) = satellite_manifest {
                    for &(view, ..) in crate::api::satellite::VIEWS {
                        if let Some(url) = manifest.sector_view_url(sector, view) {
                            view_urls.insert(view, url);
                        }
                    }
                }
                Some(SatelliteLoop {
                    fallback_prefix: format!("/satellite/{sector}"),
                    view_urls,
                })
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

/// Each station's high where it is on the map: what colours the land.
pub fn heat_points(highs: &[(String, f64)], stations: &StationsById) -> Vec<HeatPoint> {
    highs
        .iter()
        .filter_map(|(station_id, high)| {
            let station = stations.get(station_id)?;
            let (svg_x, svg_y) = lat_lon_to_svg(station.latitude, station.longitude)?;
            Some(HeatPoint {
                svg_x,
                svg_y,
                high: *high,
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

/// Each city the oracle has a station in, once, by city then state: what the Watch party's tuners
/// search. A city with several stations sits at one with an airline code, which a bigger airport
/// has.
pub fn station_cities(stations: &[Station]) -> Vec<TuningCity> {
    // By the name alone, `Denver City, TX` would come before `Denver, CO`.
    fn city_then_state(name: &str) -> (&str, &str) {
        name.rsplit_once(", ").unwrap_or((name, ""))
    }
    let mut cities: Vec<_> = stations
        .iter()
        .filter_map(|station| {
            let name = city_name(&spelled_out(station)?);
            Some((name, station.iata_id.trim().is_empty(), station))
        })
        .collect();
    cities.sort_by(|a, b| (city_then_state(&a.0), a.1).cmp(&(city_then_state(&b.0), b.1)));
    cities.dedup_by(|later, first| later.0 == first.0);
    cities
        .into_iter()
        .map(|(name, _, station)| TuningCity {
            station: Some(station.station_id.clone()),
            ..TuningCity::new(name, station.latitude, station.longitude)
        })
        .collect()
}

/// The stations the oracle has listed as eligible for a contest (`/stations/eligible`). That list
/// looks back three days and a bad day for NOAA empties most of it, so this one only grows: a tag in
/// the chat must not come and go, nor gain and lose its state.
const CONTEST_STATIONS: &str = include_str!("contest_stations.txt");

/// [`station_cities`], with a tag for each a contest can be held in: its name as one word, with its
/// state when a contest city in another state has the same one.
pub fn tagged_cities(stations: &[Station]) -> Vec<TuningCity> {
    fn word(name: &str) -> String {
        name.to_lowercase()
            .replace(['\'', '.'], "")
            .split(|c: char| !c.is_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-")
    }
    fn city_word(name: &str) -> String {
        word(name.rsplit_once(", ").map_or(name, |(city, _)| city))
    }
    let eligible: HashSet<&str> = CONTEST_STATIONS.lines().collect();
    let contest: HashSet<String> = stations
        .iter()
        .filter(|station| eligible.contains(station.station_id.as_str()))
        .filter_map(|station| Some(city_name(&spelled_out(station)?)))
        .collect();
    let mut sharing: HashMap<String, usize> = HashMap::new();
    for name in &contest {
        *sharing.entry(city_word(name)).or_default() += 1;
    }
    let mut cities = station_cities(stations);
    for city in &mut cities {
        if contest.contains(&city.name) {
            let short = city_word(&city.name);
            city.tag = Some(if sharing[&short] > 1 {
                word(&city.name)
            } else {
                short
            });
        }
    }
    cities
}

/// The cities a competition can be created on, as [`station_cities`] names them.
pub fn eligible_cities(candidates: &[Candidate]) -> Vec<TuningCity> {
    let stations: Vec<Station> = candidates
        .iter()
        .map(|candidate| candidate.eligible.station.clone())
        .collect();
    station_cities(&stations)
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
    fn each_city_is_searchable_once_at_its_main_airport() {
        let station = |name: &str, state: &str, iata: &str, latitude: f64| Station {
            station_id: format!("K{iata}"),
            station_name: name.into(),
            state: state.into(),
            iata_id: iata.into(),
            elevation_m: None,
            latitude,
            longitude: 0.0,
        };
        let cities = station_cities(&[
            station("Portland Intl", "OR", "PDX", 45.6),
            station("Chicago/Lansing Muni", "IL", "", 41.5),
            station("Denver City", "TX", "", 33.0),
            station("Chicago/O'Hare Intl", "IL", "ORD", 41.9),
            station("Denver Intl", "CO", "DEN", 39.8),
            station("Portland Intl", "ME", "PWM", 43.6),
        ]);
        let found: Vec<_> = cities
            .iter()
            .map(|city| (city.name.as_str(), city.lat))
            .collect();
        assert_eq!(
            found,
            [
                ("Chicago, IL", 41.9),
                ("Denver, CO", 39.8),
                ("Denver City, TX", 33.0),
                ("Portland, ME", 43.6),
                ("Portland, OR", 45.6)
            ]
        );
        assert_eq!(cities[0].station.as_deref(), Some("KORD"));
    }

    #[test]
    fn a_contest_city_is_tagged_with_its_state_only_when_it_shares_its_name() {
        let station = |id: &str, name: &str, state: &str| Station {
            station_id: id.into(),
            station_name: name.into(),
            state: state.into(),
            iata_id: String::new(),
            elevation_m: None,
            latitude: 0.0,
            longitude: 0.0,
        };
        let cities = tagged_cities(&[
            station("KBML", "Berlin Rgnl", "NH"),
            station("KPWM", "Portland Intl", "ME"),
            station("KPDX", "Portland Intl", "OR"),
            station("KDFW", "Dallas-Ft Worth Intl", "TX"),
            // No contest can be held here, so Berlin is still the only one.
            station("XXXX", "Berlin Muni", "WI"),
        ]);
        let tags: Vec<_> = cities
            .iter()
            .map(|city| (city.name.as_str(), city.tag.as_deref()))
            .collect();
        assert_eq!(
            tags,
            [
                ("Berlin, NH", Some("berlin")),
                ("Berlin, WI", None),
                ("Dallas-Ft Worth, TX", Some("dallas-ft-worth")),
                ("Portland, ME", Some("portland-me")),
                ("Portland, OR", Some("portland-or")),
            ]
        );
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
