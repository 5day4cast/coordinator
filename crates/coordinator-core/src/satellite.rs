//! NOAA GOES satellite loop catalog shared between the HTTP proxy, CDN sync, and
//! Watch party playlist curation.

use std::ops::Range;

pub const NOAA_BASE_URL: &str = "https://cdn.star.nesdis.noaa.gov";
pub const SATELLITE_PATH: &str = "/satellite.mp4";

/// Band 7, shortwave infrared, which shows clouds by day and night. About four hours of frames;
/// NOAA renews the file about hourly.
pub const SOURCE_PATH: &str = "/GOES19/ABI/CONUS/07/GOES19-CONUS-07-625x375.mp4";
pub const SOURCE: &str =
    "https://cdn.star.nesdis.noaa.gov/GOES19/ABI/CONUS/07/GOES19-CONUS-07-625x375.mp4";

/// Each view of a region a city's picks offer, in their order: its name in our address, and
/// NOAA's instrument and product. Lightning comes from the GLM camera, the rest from the ABI.
pub const VIEWS: &[(&str, &str, &str)] = &[
    ("geocolor", "ABI", "GEOCOLOR"),
    ("lightning", "GLM", "EXTENT3"),
    ("visible", "ABI", "02"),
    ("clean-ir", "ABI", "13"),
    ("air-mass", "ABI", "AirMass"),
    ("infrared", "ABI", "07"),
    ("vapor", "ABI", "08"),
    ("cloud-type", "ABI", "DayNightCloudMicroCombo"),
];

/// Each region NOAA loops, about four hours like [`SOURCE`]: the satellite over it, the size of
/// its picture, and the states it covers. A state two regions share goes to the one that shows
/// the most of it.
pub const SECTORS: &[(&str, &str, &str, &[&str])] = &[
    (
        "ne",
        "GOES19",
        "600x600",
        &[
            "CT", "DC", "DE", "MA", "MD", "ME", "NH", "NJ", "NY", "PA", "RI", "VA", "VT",
        ],
    ),
    ("se", "GOES19", "600x600", &["FL", "GA", "NC", "SC"]),
    (
        "cgl",
        "GOES19",
        "600x600",
        &["IL", "IN", "KY", "MI", "OH", "WI", "WV"],
    ),
    (
        "umv",
        "GOES19",
        "600x600",
        &["IA", "KS", "MN", "MO", "ND", "NE", "SD"],
    ),
    ("smv", "GOES19", "600x600", &["AL", "AR", "LA", "MS", "TN"]),
    ("sp", "GOES19", "600x600", &["OK", "TX"]),
    ("nr", "GOES19", "600x600", &["MT", "WY"]),
    ("sr", "GOES19", "600x600", &["AZ", "CO", "NM", "UT"]),
    ("pnw", "GOES18", "600x600", &["ID", "OR", "WA"]),
    ("psw", "GOES18", "600x600", &["CA", "NV"]),
    ("ak", "GOES18", "1000x1000", &["AK"]),
    ("hi", "GOES18", "600x600", &["HI"]),
];

/// The parts of a state past the edge of its region's picture, or close to it, by longitude, and
/// the region that shows them well inside.
pub const PAST_EDGE: &[(&str, Range<f64>, &str)] = &[
    ("CO", -102.8..0.0, "nr"),
    ("IL", -180.0..-90.6, "umv"),
    ("KS", -180.0..-100.5, "nr"),
    ("NE", -180.0..-102.5, "nr"),
    ("TN", -83.5..0.0, "cgl"),
    ("TX", -180.0..-104.0, "sr"),
    ("VA", -180.0..-81.5, "cgl"),
    ("WI", -180.0..-92.0, "umv"),
];

/// One NOAA loop mirrored by `sync-satellite` and served on demand as fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopSource {
    /// Manifest key: `"conus"` or `"{sector}/{view}"`.
    pub key: String,
    /// Object path slug under `v/`: `"conus"` or `"{sector}-{view}"`.
    pub slug: String,
    /// Path on `cdn.star.nesdis.noaa.gov` starting with `/`.
    pub noaa_path: String,
}

impl LoopSource {
    pub fn url(&self, base: &str) -> String {
        format!("{}{}", base.trim_end_matches('/'), self.noaa_path)
    }
}

/// Wide continental and ocean-basin NOAA GOES loops for the Watch party's "Orbit Today"
/// channel. Each entry is mirrored alongside the regional sector loops by `sync-satellite` and
/// served on demand at `/satellite/{sector}/{view}` when CDN mirroring is unconfigured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WideLoop {
    pub sector: &'static str,
    pub view: &'static str,
    pub region_name: &'static str,
    pub view_name: &'static str,
    pub satellite: &'static str,
    pub noaa_path: &'static str,
}

pub const WIDE_LOOPS: &[WideLoop] = &[
    WideLoop {
        sector: "conus",
        view: "geocolor",
        region_name: "Continental US",
        view_name: "GeoColor",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/CONUS/GEOCOLOR/GOES19-CONUS-GEOCOLOR-625x375.mp4",
    },
    WideLoop {
        sector: "conus",
        view: "lightning",
        region_name: "Continental US",
        view_name: "Lightning",
        satellite: "GOES-19",
        noaa_path: "/GOES19/GLM/CONUS/EXTENT3/GOES19-CONUS-EXTENT3-625x375.mp4",
    },
    WideLoop {
        sector: "conus",
        view: "air-mass",
        region_name: "Continental US",
        view_name: "Air Mass",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/CONUS/AirMass/GOES19-CONUS-AirMass-625x375.mp4",
    },
    WideLoop {
        sector: "conus",
        view: "vapor",
        region_name: "Continental US",
        view_name: "Water Vapor",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/CONUS/08/GOES19-CONUS-08-625x375.mp4",
    },
    WideLoop {
        sector: "conus-west",
        view: "geocolor",
        region_name: "Western US & Pacific",
        view_name: "GeoColor",
        satellite: "GOES-18",
        noaa_path: "/GOES18/ABI/CONUS/GEOCOLOR/GOES18-CONUS-GEOCOLOR-625x375.mp4",
    },
    WideLoop {
        sector: "eus",
        view: "geocolor",
        region_name: "Eastern US",
        view_name: "GeoColor",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/SECTOR/eus/GEOCOLOR/GOES19-EUS-GEOCOLOR-1000x1000.mp4",
    },
    WideLoop {
        sector: "eus",
        view: "lightning",
        region_name: "Eastern US",
        view_name: "Lightning",
        satellite: "GOES-19",
        noaa_path: "/GOES19/GLM/SECTOR/eus/EXTENT3/GOES19-EUS-EXTENT3-1000x1000.mp4",
    },
    WideLoop {
        sector: "wus",
        view: "geocolor",
        region_name: "Western US",
        view_name: "GeoColor",
        satellite: "GOES-18",
        noaa_path: "/GOES18/ABI/SECTOR/wus/GEOCOLOR/GOES18-WUS-GEOCOLOR-1000x1000.mp4",
    },
    WideLoop {
        sector: "wus",
        view: "lightning",
        region_name: "Western US",
        view_name: "Lightning",
        satellite: "GOES-18",
        noaa_path: "/GOES18/GLM/SECTOR/wus/EXTENT3/GOES18-WUS-EXTENT3-1000x1000.mp4",
    },
    WideLoop {
        sector: "taw",
        view: "geocolor",
        region_name: "Tropical Atlantic",
        view_name: "GeoColor",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/SECTOR/taw/GEOCOLOR/GOES19-TAW-GEOCOLOR-900x540.mp4",
    },
    WideLoop {
        sector: "tpw",
        view: "geocolor",
        region_name: "Tropical Pacific",
        view_name: "GeoColor",
        satellite: "GOES-18",
        noaa_path: "/GOES18/ABI/SECTOR/tpw/GEOCOLOR/GOES18-TPW-GEOCOLOR-900x540.mp4",
    },
    WideLoop {
        sector: "car",
        view: "geocolor",
        region_name: "Caribbean",
        view_name: "GeoColor",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/SECTOR/car/GEOCOLOR/GOES19-CAR-GEOCOLOR-1000x1000.mp4",
    },
    WideLoop {
        sector: "na",
        view: "geocolor",
        region_name: "North Atlantic",
        view_name: "GeoColor",
        satellite: "GOES-19",
        noaa_path: "/GOES19/ABI/SECTOR/na/GEOCOLOR/GOES19-NA-GEOCOLOR-900x540.mp4",
    },
    WideLoop {
        sector: "np",
        view: "geocolor",
        region_name: "North Pacific",
        view_name: "GeoColor",
        satellite: "GOES-18",
        noaa_path: "/GOES18/ABI/SECTOR/np/GEOCOLOR/GOES18-NP-GEOCOLOR-900x540.mp4",
    },
];

/// One live NOAA GOES loop selectable for the Watch party's "Orbit Today" channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveLoopOption {
    /// Manifest key (`"{sector}/{view}"`), e.g. `"conus/geocolor"` or `"ne/geocolor"`.
    pub key: String,
    pub sector: &'static str,
    pub view: &'static str,
    /// Section heading in the admin curation screen.
    pub group: &'static str,
    /// Human-readable title shown on Watch party captions and in Admin.
    pub title: String,
    /// Satellite name (`"GOES-19"` or `"GOES-18"`).
    pub satellite: &'static str,
    /// Whether this loop is part of the default live rotation when uncurated.
    pub default_enabled: bool,
}

fn sector_name(code: &str) -> &'static str {
    match code {
        "ne" => "Northeast",
        "se" => "Southeast",
        "cgl" => "Great Lakes",
        "umv" => "Upper Mississippi Valley",
        "smv" => "Southern Mississippi Valley",
        "sp" => "Southern Plains",
        "nr" => "Northern Rockies",
        "sr" => "Southern Rockies",
        "pnw" => "Pacific Northwest",
        "psw" => "Pacific Southwest",
        "ak" => "Alaska",
        "hi" => "Hawaii",
        _ => "US Region",
    }
}

fn view_name(code: &str) -> &'static str {
    match code {
        "geocolor" => "GeoColor",
        "lightning" => "Lightning",
        "visible" => "Visible",
        "clean-ir" => "Clean IR",
        "air-mass" => "Air Mass",
        "infrared" => "Infrared",
        "vapor" => "Water Vapor",
        "cloud-type" => "Cloud Type",
        _ => "Satellite",
    }
}

fn satellite_label(code: &str) -> &'static str {
    match code {
        "GOES19" => "GOES-19",
        "GOES18" => "GOES-18",
        _ => "GOES",
    }
}

/// How many hours a loop covers. NOAA makes Alaska's, Hawaii's, the Western US GeoColor and the
/// ocean views from an image every 10 minutes, about 8 hours of them. The rest, and every
/// lightning view, come from an image every 5 minutes, about 4 hours.
pub fn loop_hours(sector: &str, view: &str) -> u8 {
    let every_ten_minutes = view != "lightning"
        && matches!(
            sector,
            "ak" | "hi" | "wus" | "taw" | "tpw" | "car" | "na" | "np"
        );
    if every_ten_minutes {
        8
    } else {
        4
    }
}

/// Every live NOAA GOES loop the Watch party can play: wide views first, then regional sectors.
pub fn live_loop_options() -> Vec<LiveLoopOption> {
    let mut options = Vec::with_capacity(WIDE_LOOPS.len() + SECTORS.len() * VIEWS.len());
    for wide in WIDE_LOOPS {
        options.push(LiveLoopOption {
            key: format!("{}/{}", wide.sector, wide.view),
            sector: wide.sector,
            view: wide.view,
            group: "Wide & Continental",
            title: format!("{} — {}", wide.region_name, wide.view_name),
            satellite: wide.satellite,
            default_enabled: true,
        });
    }
    for &(sector, satellite, _, _) in SECTORS {
        let region = sector_name(sector);
        let sat = satellite_label(satellite);
        for &(view, _, _) in VIEWS {
            options.push(LiveLoopOption {
                key: format!("{sector}/{view}"),
                sector,
                view,
                group: "Regional Sectors",
                title: format!("{region} — {}", view_name(view)),
                satellite: sat,
                default_enabled: matches!(view, "geocolor" | "lightning"),
            });
        }
    }
    options
}

/// Every NOAA GOES loop the site uses: the public background, wide Watch party views, and each
/// regional sector and view.
pub fn all_sources() -> Vec<LoopSource> {
    let mut sources = Vec::with_capacity(1 + WIDE_LOOPS.len() + SECTORS.len() * VIEWS.len());
    sources.push(LoopSource {
        key: "conus".to_owned(),
        slug: "conus".to_owned(),
        noaa_path: SOURCE_PATH.to_owned(),
    });
    for wide in WIDE_LOOPS {
        sources.push(LoopSource {
            key: format!("{}/{}", wide.sector, wide.view),
            slug: format!("{}-{}", wide.sector, wide.view),
            noaa_path: wide.noaa_path.to_owned(),
        });
    }
    for &(sector, satellite, size, _) in SECTORS {
        let region = sector.to_uppercase();
        for &(view, instrument, product) in VIEWS {
            sources.push(LoopSource {
                key: format!("{sector}/{view}"),
                slug: format!("{sector}-{view}"),
                noaa_path: format!(
                    "/{satellite}/{instrument}/SECTOR/{sector}/{product}/\
                     {satellite}-{region}-{product}-{size}.mp4"
                ),
            });
        }
    }
    sources
}

/// The NOAA sector code covering a station at `longitude` in `state`, if any.
pub fn sector_for(state: &str, longitude: f64) -> Option<&'static str> {
    let past_edge = PAST_EDGE
        .iter()
        .find(|(of, longitudes, _)| *of == state && longitudes.contains(&longitude))
        .map(|(.., sector)| *sector);
    past_edge.or_else(|| {
        SECTORS
            .iter()
            .find(|(.., states)| states.contains(&state))
            .map(|(sector, ..)| *sector)
    })
}

/// Where the page plays the region around a station at `longitude` in `state`, if NOAA loops
/// it: each of [`VIEWS`] is at this address followed by `/` and the view's name.
pub fn sector_loop(state: &str, longitude: f64) -> Option<String> {
    let sector = sector_for(state, longitude)?;
    Some(format!("/satellite/{sector}"))
}

/// NOAA's loop of `view` over `sector`, when both are ours (wide or regional).
pub fn sector_source(sector: &str, view: &str) -> Option<String> {
    let view = view.strip_suffix(".mp4").unwrap_or(view);
    if let Some(wide) = WIDE_LOOPS
        .iter()
        .find(|wide| wide.sector == sector && wide.view == view)
    {
        return Some(format!("{NOAA_BASE_URL}{}", wide.noaa_path));
    }
    let (_, satellite, size, _) = SECTORS.iter().find(|(code, ..)| *code == sector)?;
    let (_, instrument, product) = VIEWS.iter().find(|(name, ..)| *name == view)?;
    let region = sector.to_uppercase();
    Some(format!(
        "{NOAA_BASE_URL}/{satellite}/{instrument}/SECTOR/{sector}/{product}/\
         {satellite}-{region}-{product}-{size}.mp4"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_hours_reflects_cadence_by_sector_and_view() {
        assert_eq!(loop_hours("ak", "geocolor"), 8);
        assert_eq!(loop_hours("ak", "lightning"), 4);
        assert_eq!(loop_hours("ne", "geocolor"), 4);
        assert_eq!(loop_hours("taw", "geocolor"), 8);
    }

    #[test]
    fn live_loop_options_have_unique_keys_and_matching_sources() {
        let options = live_loop_options();
        let sources = all_sources();
        assert_eq!(
            options.len(),
            WIDE_LOOPS.len() + SECTORS.len() * VIEWS.len()
        );
        let keys: std::collections::HashSet<&str> =
            sources.iter().map(|s| s.key.as_str()).collect();
        for option in &options {
            assert!(keys.contains(option.key.as_str()), "{}", option.key);
            assert!(sector_source(option.sector, option.view).is_some());
        }
    }
}
