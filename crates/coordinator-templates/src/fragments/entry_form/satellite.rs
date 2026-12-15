//! A city's Satellite panel: a tab for each view of its region, the open view's loop, and an
//! About that says what the view shows, how much it helps each pick, and whether it goes dark
//! at night.

use std::collections::HashMap;

use maud::{html, Markup};

/// Video addresses for a station's regional satellite panel: immutable CDN URLs from the
/// manifest when available, with a local `/satellite/{sector}` fallback per view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SatelliteLoop {
    pub fallback_prefix: String,
    pub view_urls: HashMap<&'static str, String>,
}

impl SatelliteLoop {
    pub fn local(prefix: impl Into<String>) -> Self {
        Self {
            fallback_prefix: prefix.into(),
            view_urls: HashMap::new(),
        }
    }

    pub fn url(&self, view: &str) -> String {
        self.view_urls
            .get(view)
            .cloned()
            .unwrap_or_else(|| format!("{}/{view}", self.fallback_prefix))
    }
}

impl From<String> for SatelliteLoop {
    fn from(prefix: String) -> Self {
        Self::local(prefix)
    }
}

impl From<&str> for SatelliteLoop {
    fn from(prefix: &str) -> Self {
        Self::local(prefix)
    }
}

/// How much a view helps a player guess a pick.
#[derive(Debug, Clone, Copy)]
enum Help {
    Useful,
    Somewhat,
    Little,
}

impl Help {
    fn label(self) -> &'static str {
        match self {
            Help::Useful => "Useful",
            Help::Somewhat => "Some help",
            Help::Little => "Little help",
        }
    }

    fn class(self) -> &'static str {
        match self {
            Help::Useful => "satellite-help useful",
            Help::Somewhat => "satellite-help some",
            Help::Little => "satellite-help little",
        }
    }
}

struct View {
    /// Its name in the loop's address (`api::satellite::VIEWS`).
    path: &'static str,
    name: &'static str,
    /// Under the name on its tab.
    note: &'static str,
    shows: &'static str,
    /// How it helps the high, the low and the peak wind, and why.
    helps: [(Help, &'static str); 3],
    daytime_only: bool,
}

const PICKS: [(&str, &str); 3] = [("High", "high"), ("Low", "low"), ("Wind", "wind")];

/// In the order of `api::satellite::VIEWS`; the first is the one that opens.
const VIEWS: &[View] = &[
    View {
        path: "geocolor",
        name: "GeoColor",
        note: "true color",
        shows: "Looks like a photo by day. At night it shows infrared clouds over city lights.",
        helps: [
            (Help::Useful, "Shows the clouds over the city and what is moving in. Clouds hold a high down."),
            (Help::Useful, "Still shows clouds at night. Cloudy nights stay mild and clear ones get cold."),
            (Help::Somewhat, "Shows fronts and storm systems coming."),
        ],
        daytime_only: false,
    },
    View {
        path: "lightning",
        name: "Lightning",
        note: "GLM",
        shows: "Lightning flashes seen by the GOES lightning camera, drawn over the GeoColor view.",
        helps: [
            (Help::Little, "Storms can cool an afternoon, but only when they are close."),
            (Help::Little, "Little to say about lows."),
            (Help::Useful, "Lightning means thunderstorms, and storms make the strongest gusts. Mostly a summer thing."),
        ],
        daytime_only: false,
    },
    View {
        path: "visible",
        name: "Visible",
        note: "daytime",
        shows: "Sunlight off the clouds, band 2. The sharpest view of clouds.",
        helps: [
            (Help::Useful, "The best look at daytime clouds, and snow on the ground shows bright. Both keep highs down."),
            (Help::Little, "Black at night, when the low happens."),
            (Help::Somewhat, "Shows storms building in the afternoon, which can bring gusts."),
        ],
        daytime_only: true,
    },
    View {
        path: "clean-ir",
        name: "Clean IR",
        note: "band 13",
        shows: "Heat given off by clouds and the ground, band 13. Cold, high storm tops show bright and colored.",
        helps: [
            (Help::Somewhat, "Shows cloud cover any time of day."),
            (Help::Useful, "Shows clouds overnight, which keep a low from dropping."),
            (Help::Somewhat, "Very cold storm tops mean strong storms and gusts."),
        ],
        daytime_only: false,
    },
    View {
        path: "air-mass",
        name: "Air Mass",
        note: "blend",
        shows: "A blend of bands. Cold polar air shows blue and purple, warm moist air green, and dry sinking air red and orange.",
        helps: [
            (Help::Somewhat, "Shows cold air coming. It is high up, so the ground can lag behind."),
            (Help::Somewhat, "A cold air mass arriving drops lows too."),
            (Help::Useful, "The red and orange dry air often comes with strong storms and strong wind."),
        ],
        daytime_only: false,
    },
    View {
        path: "infrared",
        name: "Infrared",
        note: "band 7",
        shows: "Shortwave infrared, band 7. Clouds by day and night, and fires show as hot spots.",
        helps: [
            (Help::Somewhat, "Shows cloud cover, but it is harder to read than GeoColor."),
            (Help::Useful, "Spots fog and low clouds at night, which keep a low from dropping."),
            (Help::Little, "Little to say about wind."),
        ],
        daytime_only: false,
    },
    View {
        path: "vapor",
        name: "Vapor",
        note: "band 8",
        shows: "Moisture high in the sky, band 8. You can watch the jet stream and big swirls move. The ground doesn't show.",
        helps: [
            (Help::Somewhat, "Shows big weather systems coming that change the temperature a day out."),
            (Help::Little, "It sees high up, not the clouds near the ground."),
            (Help::Useful, "Shows the jet stream and strong storm systems. Tight swirls and dry slots often mean windy days."),
        ],
        daytime_only: false,
    },
    View {
        path: "cloud-type",
        name: "Cloud type",
        note: "fog at night",
        shows: "A blend that changes with the sun. By day it colors clouds by ice or water. By night it picks out fog and low clouds.",
        helps: [
            (Help::Somewhat, "By day it tells snow on the ground apart from clouds."),
            (Help::Useful, "The best way to see fog and low clouds at night, which decide how cold it gets."),
            (Help::Little, "Little to say about wind."),
        ],
        daytime_only: false,
    },
];

/// The panel `id` of the city whose region's views are in `loop_urls`. Only the open tab's loop
/// downloads, and only once the panel opens (`entry_form.js`).
pub(super) fn satellite_panel(id: &str, loop_urls: &SatelliteLoop, city: &str) -> Markup {
    let about = format!("{id}-about");
    let src = |view: &View| loop_urls.url(view.path);
    html! {
        figure class="station-loop" id=(id) hidden {
            div class="satellite-views" role="group" aria-label="Satellite view" {
                @for (i, view) in VIEWS.iter().enumerate() {
                    button type="button" data-view=(view.path) data-src=(src(view))
                        aria-pressed=(if i == 0 { "true" } else { "false" }) {
                        (view.name) small { (view.note) }
                    }
                }
            }
            video data-src=(src(&VIEWS[0])) muted loop playsinline preload="none"
                  aria-label=(format!("Satellite loop of the region around {city}")) {}
            figcaption {
                div class="satellite-foot" {
                    p {
                        @for (i, view) in VIEWS.iter().enumerate() {
                            span data-view=(view.path) hidden[i > 0] {
                                b { (view.name) } ", the last 4 hours · NOAA GOES"
                            }
                        }
                    }
                    button type="button" class="satellite-about-toggle" aria-expanded="false"
                        aria-controls=(about) {
                        span aria-hidden="true" { "i" } "About"
                    }
                }
                div class="satellite-about" id=(about) hidden {
                    @for (i, view) in VIEWS.iter().enumerate() {
                        div data-view=(view.path) hidden[i > 0] {
                            p { (view.shows) }
                            dl class="satellite-helps" {
                                @for ((pick, class), (help, why)) in PICKS.iter().zip(view.helps) {
                                    dt class=(class) { (pick) }
                                    dd { span class=(help.class()) { (help.label()) } " " (why) }
                                }
                            }
                            p class="satellite-night" {
                                @if view.daytime_only {
                                    strong { "Daytime only." }
                                    " It turns black after sunset, so try GeoColor or Cloud type at night."
                                } @else {
                                    strong { "Works day and night." }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_view_has_a_loop_and_only_the_first_shows_until_a_tab_is_picked() {
        let paths: Vec<_> = VIEWS.iter().map(|view| view.path).collect();
        let served: Vec<_> = coordinator_core::satellite::VIEWS
            .iter()
            .map(|(path, ..)| *path)
            .collect();
        assert_eq!(paths, served);

        let html = satellite_panel(
            "loop-KPWM",
            &SatelliteLoop::local("/satellite/ne"),
            "Portland, ME",
        )
        .into_string();
        assert_eq!(html.matches(r#"aria-pressed="true""#).count(), 1);
        assert!(html.contains(r#"<video data-src="/satellite/ne/geocolor""#));
        assert!(html.contains(r#"data-src="/satellite/ne/cloud-type""#));
        assert!(!html.contains(" src="));
        assert!(html.contains(r#"<div class="satellite-about" id="loop-KPWM-about" hidden>"#));
        // Each caption and About but the first starts hidden.
        assert_eq!(html.matches(r#"data-view="visible" hidden"#).count(), 2);
        assert_eq!(html.matches(r#"data-view="geocolor" hidden"#).count(), 0);
        assert_eq!(html.matches("Daytime only.").count(), 1);
    }
}
