//! Names for new competitions, from the region most of their stations are in.

use uuid::Uuid;

/// The most characters an operator's name for a competition may have, so it fits on a card.
pub use coordinator_core::competition::COMPETITION_NAME_LENGTH;

/// Each region's states (USPS codes, as the oracle gives them) and the names it can take.
const REGIONS: &[(&[&str], &[&str])] = &[
    (&["ME", "NH", "VT", "MA", "RI", "CT"], &["Chowda Fest"]),
    (
        &["NY", "NJ", "PA", "DE", "MD", "DC"],
        &[
            "Atlantic Seaboard",
            "I-95 Corridor",
            "Turnpike Tempest",
            "Boardwalk Breeze",
            "Brownstone Belt",
            "Big Apple Barometer",
        ],
    ),
    (
        &["VA", "NC", "SC", "GA"],
        &[
            "Carolina Coast",
            "Outer Banks Breakers",
            "Lowcountry Humidity",
            "Tidewater Tides",
            "Peach State Pressure",
            "Blue Ridge Run",
        ],
    ),
    (&["FL"], &["The Free State of Florida"]),
    (
        &["AL", "MS", "LA"],
        &[
            "Gulf Coast Steam",
            "Bayou Breeze",
            "Magnolia Muggy",
            "Crescent City Swelter",
            "Delta Drizzle",
        ],
    ),
    (
        &["TX"],
        &[
            "Lone Star Heat",
            "Blue Norther",
            "Hill Country Highs",
            "Panhandle Plains",
        ],
    ),
    (
        &["MI", "OH", "IN", "IL", "WI", "MN"],
        &[
            "Lake Effect",
            "Great Lakes Gauntlet",
            "Windy City Whirl",
            "Snowbelt",
            "Freshwater Coast",
            "Polar Vortex Express",
        ],
    ),
    (
        &["KY", "TN", "WV", "AR"],
        &[
            "Smoky Mountain Mist",
            "Bluegrass Breeze",
            "River Valley Fog",
            "Appalachian Trail",
        ],
    ),
    (
        &["ND", "SD", "NE", "KS", "OK", "IA", "MO"],
        &[
            "Tornado Alley",
            "Supercell Sweep",
            "Dryline Derby",
            "Prairie Wind",
            "Breadbasket Barometer",
            "Dust Bowl Dash",
        ],
    ),
    (
        &["MT", "WY", "CO", "UT", "ID"],
        &[
            "Continental Divide",
            "High Country",
            "Chinook Winds",
            "Thin Air",
            "Mile High Highs",
            "Front Range Flurries",
            "Powder Day",
        ],
    ),
    (
        &["AZ", "NM", "NV"],
        &[
            "Desert Heat",
            "Dry Heat",
            "Monsoon Season",
            "Four Corners",
            "Cactus Country",
            "Haboob Hustle",
        ],
    ),
    (
        &["CA"],
        &[
            "Marine Layer",
            "June Gloom",
            "Santa Ana Winds",
            "Fog City",
            "Golden State Gauge",
            "Left Coast",
        ],
    ),
    (
        &["WA", "OR"],
        &[
            "Drizzle Belt",
            "Cascade Run",
            "Rain Shadow",
            "Pineapple Express",
            "Evergreen Showers",
            "Puget Sound Pour",
        ],
    ),
    (&["AK"], &["Midnight Sun", "Last Frontier Freeze"]),
    (&["HI"], &["Trade Winds", "Island Showers"]),
];

/// For stations that no one region holds most of.
const SPREAD_OUT: &[&str] = &[
    "Coast to Coast",
    "Cross Country",
    "Sea to Shining Sea",
    "Jet Stream Tour",
    "Cold Front Express",
    "Interstate Isobars",
    "Barometer Blitz",
    "Weather Map Roulette",
];

/// A name for the competition `id` whose stations are in `states`: one of the names of the
/// region holding more than half of them, else a cross-country one. `id` picks among them, so
/// the same competition always gets the same name.
pub fn competition_name(id: Uuid, states: &[&str]) -> &'static str {
    let names = REGIONS
        .iter()
        .find(|(region, _)| {
            2 * states
                .iter()
                .filter(|state| region.contains(*state))
                .count()
                > states.len()
        })
        .map_or(SPREAD_OUT, |(_, names)| *names);
    names[(id.as_u128() % names.len() as u128) as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competitions_are_named_for_the_region_most_of_their_stations_are_in() {
        let id = Uuid::now_v7();
        assert_eq!(competition_name(id, &["MA", "ME", "RI"]), "Chowda Fest");
        assert_eq!(
            competition_name(id, &["FL", "FL", "GA"]),
            "The Free State of Florida"
        );
        // Boston, New York and Philadelphia: two of three on the corridor.
        assert!(REGIONS[1]
            .1
            .contains(&competition_name(id, &["MA", "NY", "PA"])));
        // Denver, New York and Chicago: no region holds most of them.
        assert!(SPREAD_OUT.contains(&competition_name(id, &["CO", "NY", "IL"])));
        assert!(SPREAD_OUT.contains(&competition_name(id, &["", "FL"])));
    }
}
