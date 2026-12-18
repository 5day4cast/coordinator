use maud::{html, Markup};
use serde::Serialize;
use time::OffsetDateTime;

use crate::{
    assets::{AVATARS, HLS_JS, USA_MAP_SVG},
    components::{avatar_image, spoken},
    fragments::leaderboard::lock,
};
use coordinator_core::{satellite::sector_for, watch_videos::WatchLoops};

mod cams;
pub use cams::{CityCam, CITY_CAMS, CITY_CAM_MEDIA};

/// A city a monitor can be tuned to, where WeatherStar reads its weather.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TuningCity {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    /// The region NOAA loops around it, which the Satellite channel plays.
    pub region: Option<&'static str>,
    /// The station whose weather is the city's now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub station: Option<String>,
    /// What names a contest city in the chat after a `#`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

impl TuningCity {
    /// `name` ends with its state, as in `Buffalo, NY`.
    pub fn new(name: impl Into<String>, lat: f64, lon: f64) -> Self {
        let name = name.into();
        let region = name
            .rsplit_once(", ")
            .and_then(|(_, state)| sector_for(state, lon));
        Self {
            name,
            lat,
            lon,
            region,
            station: None,
            tag: None,
        }
    }
}

/// Who is in the room. Anyone can watch; chatting takes an account.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Viewer {
    SignedOut,
    /// An account with neither a leaderboard name nor a username.
    Unnamed,
    Named,
}

/// Major cities spread across the lower 48, which the tuner offers whatever is being played.
/// Each sits where the oracle's station for it does, so a contest's city lines up with it.
const AROUND_THE_COUNTRY: [(&str, &str, f64, f64); 15] = [
    ("Atlanta, GA", "KATL", 33.6297, -84.4422),
    ("Boston, MA", "KBOS", 42.3606, -71.0097),
    ("Chicago, IL", "KORD", 41.9602, -87.9316),
    ("Dallas, TX", "KDFW", 32.8974, -97.022),
    ("Denver, CO", "KDEN", 39.8466, -104.6562),
    ("Kansas City, MO", "KMCI", 39.2975, -94.7309),
    ("Los Angeles, CA", "KLAX", 33.9382, -118.3866),
    ("Miami, FL", "KMIA", 25.7881, -80.3169),
    ("Minneapolis, MN", "KMSP", 44.8852, -93.2313),
    ("New Orleans, LA", "KMSY", 29.9974, -90.2777),
    ("New York, NY", "KNYC", 40.779, -73.9692),
    ("Phoenix, AZ", "KPHX", 33.4278, -112.0037),
    ("Salt Lake City, UT", "KSLC", 40.7707, -111.965),
    ("San Francisco, CA", "KSFO", 37.6196, -122.3656),
    ("Seattle, WA", "KSEA", 47.4447, -122.3144),
];

/// A running contest, which the bar's list, the Cities panel and the tuner offer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WatchContest {
    pub id: String,
    /// The queue it is a pool of. A browser that saved the queue before it split finds its pool.
    pub queue: Option<String>,
    pub label: String,
    /// A Survivor season, with one pick a week.
    pub weekly: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub start: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end: OffsetDateTime,
    pub entries: u64,
    /// The ones the player picked first.
    pub cities: Vec<TuningCity>,
    /// How many of `cities`, from the first, the player picked.
    pub picked: usize,
    /// The ids of the player's own entries, in the order they made them.
    pub mine: Vec<String>,
}

/// A camera's city, as the tuner offers it.
#[derive(Serialize)]
struct CamCity {
    #[serde(flatten)]
    city: TuningCity,
    place: &'static str,
    source: &'static str,
    url: &'static str,
}

/// The Watch party page: a room of up to four WeatherStar 4000+ monitors beside a panel with two
/// tabs, a contest's cities and the players' chat, which the chat relay carries.
///
/// The monitors frame this site's own WeatherStar (`/weatherstar/`). `watch.js` sets each one's
/// address from its tuner: a city and a channel, which is the set of WeatherStar screens it loops
/// through. The tuner is one popup, which opens over the monitor it changes. It offers the
/// contest's cities and `AROUND_THE_COUNTRY`, and its search finds any city the oracle has a
/// station in (`/watch/cities`). The bar's contest list tunes every screen shown at once, and
/// turns the Cities panel to that contest. How many monitors show and in what order, the contest
/// picked, the scan lines, the live line, theater mode, what the panel shows and each tuning are
/// kept in the player's browser.
///
/// Under each monitor that shows a city, `live.js` writes its weather, warnings and time of day,
/// from the National Weather Service.
///
/// The Cities panel (`cities.js`) shows the cities of any entry in any of `contests`, with how
/// each pick is doing, from the leaderboard's own data
/// (`/api/v1/competitions/{id}/board`, `/api/v1/entries/{id}/progress`), which holds picks back
/// until the contest starts.
///
/// `watch.js` opens the relay the page shell names in `data-chat-relay`, shows the messages
/// the relay holds for `room`, and publishes each message the player signs. The room reaches
/// the script through `data-room`, so a per-competition room needs no new page.
///
/// A `#` and a contest city's name in a message is a button that tunes the reader's own screen to it
/// (`tags.js`).
///
/// A name above a message comes from the coordinator, not from the relay: the script asks
/// `/api/v1/users/names` for the authors on screen. That name is the leaderboard name each
/// player chose, else their username, which is this site's public handle. The leaderboard
/// shows the same name, so one name identifies a player in both places.
///
/// A signed-out visitor sees the room and the messages, with a log-in prompt in place of the
/// form, and `watch.js` swaps the two when they log in. An [`Viewer::Unnamed`] account, which a
/// Nostr-extension sign-up is, shows as a shortened `npub`. The page then says so and links to
/// where a name is set, because an npub tells nobody who is playing.
pub fn watch_page(
    room: &str,
    viewer: Viewer,
    contests: &[WatchContest],
    loops: &WatchLoops,
) -> Markup {
    let country = AROUND_THE_COUNTRY.map(|(name, station, lat, lon)| TuningCity {
        station: Some(station.to_owned()),
        ..TuningCity::new(name, lat, lon)
    });
    let cams: Vec<CamCity> = CITY_CAMS
        .iter()
        .map(|cam| CamCity {
            city: TuningCity::new(cam.city, cam.lat, cam.lon),
            place: cam.place,
            source: cam.source,
            url: cam.url,
        })
        .collect();
    html! {
        div id="watch" class="account-page watch-page" data-room=(room) {
            h1 class="is-sr-only" { "Watch" }

            @if viewer == Viewer::Unnamed {
                p class="watch-anonymous" {
                    "Everyone here sees you as your npub. "
                    a href="/payouts" hx-get="/payouts" hx-target="#main-content"
                      hx-push-url="true" { "Pick a leaderboard name" }
                    " so the other players know who they are up against."
                }
            }

            // What goes fullscreen: the bar, the monitors and, unless the player hides it, the
            // panel beside them.
            // `data-loops` is what the satellite channels play, and each is offered when it has
            // loops. `data-hls` is hls.js, which the Street Level channel imports to play its
            // cameras' streams.
            div id="watchRoom" data-hls=(HLS_JS.url) data-loops=(json(loops))
                data-contests=(json(contests)) data-country=(json(&country))
                data-cams=(json(&cams)) {
                div class="room-bar" {
                    // Full screen centers the music between these and the buttons after it.
                    span class="bar-settings" {
                        span {
                            span class="bar-label" { "Screens" }
                            span class="segmented" {
                                @for screens in [1, 2, 4] {
                                    button type="button" data-set-screens=(screens)
                                           aria-pressed=(screens == 1) { (screens) }
                                }
                            }
                        }
                        // watch.js lists the player's own contests, else the ones being played, and
                        // hides this while there are none.
                        label class="room-contest" hidden {
                            span class="bar-label" { "Contest" }
                            select id="roomContest" {}
                        }
                        label class="switch" {
                            input type="checkbox" id="roomScanLines";
                            " CRT scan lines"
                        }
                        label class="switch" {
                            input type="checkbox" id="roomLive" checked;
                            " Live weather"
                        }
                    }
                    span class="bar-actions" {
                        // The site's music, which the header's player plays (components/music).
                        span class="room-music" {
                            span class="music-song" {}
                            button type="button" class="bar-toggle music-play" aria-pressed="false"
                                   aria-label="Play music" {
                                svg viewBox="0 0 24 24" aria-hidden="true" {
                                    path class="icon-play" d="M7 4v16l13-8z" {}
                                    path class="icon-pause" d="M6 4h4v16H6zM14 4h4v16h-4z" {}
                                }
                            }
                            button type="button" class="bar-toggle music-restart"
                                   aria-label="Restart song" {
                                svg viewBox="0 0 24 24" aria-hidden="true" {
                                    path d="M5.07 8A8 8 0 1 0 12 4" fill="none" stroke="currentColor"
                                         stroke-width="3" {}
                                    path d="M8 4l5.5-4v8z" {}
                                }
                            }
                            button type="button" class="bar-toggle music-next"
                                   aria-label="Next song" {
                                svg viewBox="0 0 24 24" aria-hidden="true" {
                                    path d="M4 4v16l11-8zM16 4h4v16h-4z" {}
                                }
                            }
                        }
                        span class="bar-buttons" {
                            button type="button" class="bar-toggle" id="roomChatShow" hidden {
                                "Show cities and chat" span class="chat-unread" hidden {}
                            }
                            button type="button" class="bar-button" id="roomMap" data-map hidden
                                   aria-haspopup="dialog" { "Map" }
                            button type="button" class="bar-button" id="roomTheater"
                                   data-theater hidden {
                                span class="theater-label" { "Theater" }
                            }
                            button type="button" class="bar-button" id="roomFullscreen"
                                   data-fullscreen hidden {
                                span class="fullscreen-label" { "Fullscreen" }
                            }
                        }
                    }
                }

                section class="wall" data-screens="1" aria-label="Monitors" {
                    @for channel in 1..=4 {
                        (monitor(channel))
                    }
                }

                // Theater with one or four screens hides the monitors' plates, and tunes them from
                // here instead: a tile for each screen, where it sits on the wall. A tile drags
                // onto another to swap their screens.
                section class="master-tuner" aria-label="Tuners" {
                    @for _ in 0..4 {
                        div class="master-tile" {
                            (grip())
                            span class="master-city" {}
                            span class="master-channel" {}
                            button type="button" class="tune master-tune" aria-expanded="false"
                                   aria-controls="tuner" {
                                "Tune" (tv_icon())
                            }
                        }
                    }
                }

                section class="watch-card chat" aria-label="Cities and chat" {
                    div class="side-tabs" {
                        button type="button" data-side-tab="cities" aria-pressed="true" { "Cities" }
                        button type="button" data-side-tab="chat" aria-pressed="false" {
                            "Chat" span class="chat-unread" hidden {}
                        }
                        button type="button" id="roomChatHide" title="Hide cities and chat"
                               aria-label="Hide cities and chat" { (close_icon()) }
                    }
                    // cities.js fills this.
                    div id="watchCities" class="cities" {}
                    // On a pick that is won or lost for good.
                    template id="watchLock" { (lock()) }
                    div id="watchChat" class="chat-tab" hidden {
                        // The script replaces this text as the relay connects, reconnects or fails.
                        p id="watchStatus" class="watch-status" role="status" aria-live="polite" {
                            "Connecting to the chat relay…"
                        }

                        // Oldest first, so new messages arrive at the bottom.
                        ol id="watchMessages" class="watch-messages" aria-label="Chat messages" {}

                        form id="watchForm" class="watch-form" autocomplete="off"
                             hidden[viewer == Viewer::SignedOut] {
                            label class="is-sr-only" for="watchMessage" { "Your message" }
                            div class="watch-compose" {
                                textarea id="watchMessage" name="message" class="textarea watch-input"
                                         rows="2" placeholder="Banter here" enterkeyhint="send"
                                         aria-autocomplete="list" aria-controls="watchTags"
                                         required {}
                                // tags.js lists the cities a # could name.
                                ul id="watchTags" class="watch-tags" role="listbox"
                                   aria-label="Cities and channels" hidden {}
                                (emoji_picker())
                            }
                            div class="watch-form-actions" {
                                span id="watchRemaining" class="watch-remaining" aria-live="polite" {}
                                button id="watchSend" type="submit" class="button is-primary" {
                                    "Send"
                                }
                            }
                        }

                        div id="watchSignIn" class="watch-sign-in"
                            hidden[viewer != Viewer::SignedOut] {
                            p { "Log in to chat." }
                            div class="buttons" {
                                button type="button" class="button is-primary"
                                       data-open-modal="loginModal" { "Log in" }
                                button type="button" class="button is-light"
                                       data-open-modal="registerModal" { "Sign up" }
                            }
                        }
                    }
                }
                (tuner())
                // board.js fills this.
                dialog id="watchBoard" class="room-dialog" aria-labelledby="watchBoardTitle" {
                    (dialog_head("watchBoardTitle", "", ""))
                    p class="room-key" {
                        @for (mark, meaning) in [
                            ("is-right", "Won"),
                            ("is-leaning-right", "Winning so far"),
                            ("is-leaning-wrong", "Losing so far"),
                            ("is-wrong", "Lost"),
                        ] {
                            span { span class={ "board-box " (mark) } {} (meaning) }
                        }
                        @for (stat, meaning) in PICK_STATS {
                            span { (pick_icon(stat)) (meaning) }
                        }
                    }
                    template id="watchPickIcons" {
                        @for (stat, _) in PICK_STATS { (pick_icon(stat)) }
                    }
                    // A contest can have 50 cities, so they scroll between the columns beside them.
                    div class="board-scroll" tabindex="0" role="region" aria-label="Entries" {
                        table class="board-table" {
                            thead { tr {} }
                            tbody {}
                        }
                    }
                    p class="room-note" aria-hidden="true" hidden {}
                }
                (map())
            }
        }
    }
}

fn dialog_head(id: &str, title: &str, about: &str) -> Markup {
    html! {
        div class="room-head" {
            div {
                h2 id=(id) { (title) }
                p class="room-about" { (about) }
            }
            button type="button" class="room-close" aria-label="Close" { (close_icon()) }
        }
    }
}

/// The map of the cities contests can be held in, which map.js fills with its points: a path for
/// each kind.
fn map() -> Markup {
    html! {
        dialog id="watchMap" class="room-dialog" aria-labelledby="watchMapTitle" {
            (dialog_head(
                "watchMapTitle",
                "Pick a city",
                "Every city a contest can be held in. Press one to choose what to watch there.",
            ))
            p class="room-key" {
                label { "Show" select {} }
                span { i class="map-dot is-cam" {} "Has a street camera" }
                span { i class="map-dot" {} "Other cities" }
                span { i class="map-dot is-on" {} "On a screen now" }
            }
            div class="map-stage" {
                svg role="img" aria-label="Map of the cities. Tune and Change city finds them by name." {
                    use class="map-land" href={ (USA_MAP_SVG.url) "#Layer_1" } {}
                    @for kind in ["on", "other", "cam", "found"] {
                        path class={ "map-" (kind) } {}
                    }
                    g class="map-names" {}
                }
                div class="map-zoom" {
                    button type="button" data-zoom="in" aria-label="Zoom in" { "+" }
                    button type="button" data-zoom="out" aria-label="Zoom out" { "−" }
                }
            }
            p class="room-about" {
                "Looking for another city? Press Tune on a screen, then Change city."
            }
            p class="room-note" aria-hidden="true" hidden {}
        }
    }
}

fn json<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// The avatars as emoji for a message, opened from the smiley in the message box. `watch.js`
/// writes a pick into the message as `:id:`, and shows each `:id:` in a message as a copy of its
/// picture here, so signed-out visitors, whose form is hidden, see them too. Its images load only
/// once it is opened.
fn emoji_picker() -> Markup {
    html! {
        details class="watch-emoji" {
            summary class="watch-emoji-open" title="Weather emoji" aria-label="Weather emoji" {
                svg viewBox="0 0 24 24" aria-hidden="true" {
                    circle class="smiley-line" cx="12" cy="12" r="9" {}
                    circle cx="9" cy="10" r="1.3" {}
                    circle cx="15" cy="10" r="1.3" {}
                    path class="smiley-line" d="M8 14.2a4.6 4.6 0 0 0 8 0" {}
                }
            }
            div class="watch-emoji-choices" {
                @for avatar in AVATARS {
                    @let name = spoken(avatar.id);
                    button type="button" data-emoji=(avatar.id) title=(name) {
                        (avatar_image(avatar, &name))
                    }
                }
            }
        }
    }
}

/// Monitor `channel` of four: its plate with the tuner's button, the WeatherStar frame, and the live
/// line. Only the first shows until the player picks more screens.
fn monitor(channel: usize) -> Markup {
    html! {
        figure class="monitor" hidden[channel > 1] {
            figcaption class="plate" {
                (grip())
                span class="plate-city" {}
                span class="plate-channel" {}
                button type="button" class="tune" aria-expanded="false"
                       aria-controls="tuner" { "Tune" (tv_icon()) }
                button type="button" class="plate-map" data-map aria-haspopup="dialog" {
                    (map_icon())
                    span class="map-label" { "Map" }
                }
                button type="button" class="plate-theater" data-theater {
                    (theater_icon())
                    span class="theater-label" { "Theater" }
                }
                button type="button" class="plate-fullscreen" data-fullscreen {
                    (fullscreen_icon())
                    span class="fullscreen-label" { "Fullscreen" }
                }
            }
            div class="screen" {
                iframe title={ "WeatherStar monitor " (channel) } loading="lazy" tabindex="-1" {}
                // The satellite loops channel plays here instead of WeatherStar, captioned with
                // each loop's description.
                div class="loop" hidden {
                    video muted playsinline loop {}
                    (screen_loading())
                    p class="loop-caption" {
                        span class="loop-title" {}
                        small class="loop-about" {}
                    }
                }
                // The Street Level channel plays a live camera here, captioned with where it looks.
                div class="cam" hidden {
                    video muted playsinline {}
                    (screen_loading())
                    p class="loop-caption" {
                        span class="loop-title" {}
                        small class="loop-about" {}
                    }
                }
                // WeatherStar runs as a kiosk, so taps and clicks land here: a tap shows the
                // theater and fullscreen buttons, a double tap goes fullscreen.
                div class="screen-tap" aria-hidden="true" {}
                button type="button" class="screen-theater" data-theater {
                    (theater_icon())
                    span class="theater-label is-sr-only" { "Theater" }
                }
                button type="button" class="screen-fullscreen" data-fullscreen {
                    (fullscreen_icon())
                    span class="fullscreen-label is-sr-only" { "Fullscreen" }
                }
            }
            (live_line())
        }
    }
}

/// The weather now in the city a monitor shows, which live.js fills.
fn live_line() -> Markup {
    html! { p class="live" hidden {} }
}

/// The tuner, which `watch.js` moves into the monitor it opens over. A press on a channel tunes
/// that monitor to it.
fn tuner() -> Markup {
    let channel = |id: &str, name: &str| {
        html! { button type="button" data-channel=(id) aria-pressed="false" { (name) } }
    };
    let quick = |id: &str, name: &str, about: &str, icon: Markup| {
        html! {
            button type="button" data-channel=(id) aria-pressed="false" {
                (icon)
                strong { (name) }
                small { (about) }
            }
        }
    };
    html! {
        div id="tuner" class="tuner" role="dialog" aria-labelledby="tunerCity" tabindex="-1" hidden {
            div class="tuner-head" {
                h2 { span id="tunerCity" {} " " span id="tunerNow" class="city-now" {} }
                button type="button" id="tunerChange" { "Change city" }
                button type="button" id="tunerClose" aria-label="Close" { (close_icon()) }
            }
            div id="tunerScreens" role="group" aria-label="Put it on screen" {
                span class="tuner-title" { "Put it on screen" }
                @for screen in 1..=4 {
                    button type="button" data-screen=(screen) aria-pressed="false"
                           aria-label={ "Screen " (screen) } { (screen) }
                }
            }
            div id="tunerChannels" {
                div class="tuner-quick" {
                    (quick("city", "Nowcast", "Right now", html! {
                        svg viewBox="0 0 24 24" aria-hidden="true" {
                            path d="M7 15a4 4 0 0 1 .6-7.9A5.5 5.5 0 0 1 18 8.6 3.3 3.3 0 0 1 17.5 15z" {}
                            path d="M8.5 18.5l-1 2M12.5 18.5l-1 2M16.5 18.5l-1 2" {}
                        }
                    }))
                    (quick("cam", "Street Level", "Live camera", html! {
                        svg viewBox="0 0 24 24" aria-hidden="true" {
                            path d="M3 8.5l12-4 2 6-12 4z" {}
                            path d="M17 8l3.5 1-1 3-2.5-.8M9 13.5V20M5.5 20h7" {}
                        }
                    }))
                    (quick("satellite", "Satellite", "Last few hours", orbit_icon()))
                }
                h3 class="tuner-title" { "More channels" }
                div class="tuner-choices" {
                    (channel("full", "Full forecast"))
                    (channel("current", "Current conditions"))
                    (channel("extended", "Extended forecast"))
                    (channel("hourly", "Hourly forecast"))
                    (channel("regional", "Regional and travel"))
                    (channel("loops", "Orbit Today"))
                    (channel("highlights", "Satellite Classics"))
                }
                div id="tunerContest" {
                    label class="tuner-title" { "Contest" select {} }
                    div class="tuner-choices" {
                        (channel("desk", "Contest Desk"))
                        (channel("standings", "Standings"))
                        (channel("entry", "Pick tracker"))
                    }
                }
            }
            div id="tunerCities" hidden {
                label class="tuner-title" {
                    "Search"
                    input type="search" name="search" placeholder="City or state, like Boise"
                          autocomplete="off" spellcheck="false";
                }
                button type="button" id="tunerCams" aria-pressed="false" {
                    "Only the " (CITY_CAMS.len()) " cities with Street Level"
                }
                div id="tunerFound" {}
            }
        }
    }
}

/// Over a black screen until its first picture. `watch.js` says what is loading.
fn screen_loading() -> Markup {
    html! {
        p class="screen-loading" role="status" {
            span class="spinner" aria-hidden="true" {}
            span class="loading-text" {}
        }
    }
}

/// Six dots, on what drags a monitor to swap it with another.
fn grip() -> Markup {
    html! {
        span class="plate-grip" title="Drag to swap screens" aria-hidden="true" {
            svg viewBox="0 0 10 16" {
                @for cy in [3, 8, 13] {
                    circle cx="2.5" cy=(cy) r="1.5" {}
                    circle cx="7.5" cy=(cy) r="1.5" {}
                }
            }
        }
    }
}

/// What a pick is on, by the oracle's metric id.
const PICK_STATS: [(&str, &str); 3] = [
    ("temp_high", "High temperature"),
    ("temp_low", "Low temperature"),
    ("wind_speed", "Wind"),
];

/// A full thermometer rising for a high, a near empty one falling for a low, or a gust of wind.
fn pick_icon(stat: &str) -> Markup {
    let thermometer = |mercury: &str, arrow: &str| {
        html! {
            path d="M6 3.5a2.5 2.5 0 0 1 5 0v9.3a4.2 4.2 0 1 1-5 0z" {}
            circle cx="8.5" cy="16.2" r="1.2" {}
            path d=(mercury) {}
            path d=(arrow) {}
        }
    };
    html! {
        svg class="pick-icon" data-stat=(stat) viewBox="0 0 22 22" aria-hidden="true" {
            @match stat {
                "temp_high" => { (thermometer("M8.5 16V4.5", "M16.5 12V4M13.5 7l3-3 3 3")) }
                "temp_low" => { (thermometer("M8.5 16V13", "M16.5 4v8M13.5 9l3 3 3-3")) }
                _ => {
                    path d="M2 8h10.5a2.8 2.8 0 1 0-2.7-3.6M2 12h15.5a3 3 0 1 1-2.9 3.8M2 16h8a2.4 2.4 0 1 1-2.3 3" {}
                }
            }
        }
    }
}

/// The Earth, and a satellite on its orbit: a body between two pairs of solar panels.
fn orbit_icon() -> Markup {
    html! {
        svg class="orbit-icon" viewBox="0 0 32 28" aria-hidden="true" {
            circle cx="9.5" cy="18.5" r="6" {}
            path d="M3.8 16.8c2.4 1 3.6-.6 5.2.2s.6 2.6 2.2 3.2 2.6-.6 4-.2" {}
            path d="M8.5 6.5A12.5 12.5 0 0 1 12.6 6.5M21.6 15.2a12.5 12.5 0 0 1 .2 5" {}
            g transform="translate(20.2 8.6) rotate(45) scale(.95)" {
                rect x="-2.3" y="-3" width="4.6" height="6" rx=".8" {}
                rect x="-4.4" y="-.5" width="8.8" height="1" {}
                @for x in ["-10", "-6.8", "4.2", "7.4"] {
                    rect x=(x) y="-2.4" width="2.6" height="4.8" {}
                }
            }
        }
    }
}

fn close_icon() -> Markup {
    html! {
        svg class="close-icon" viewBox="0 0 16 16" aria-hidden="true" {
            path d="M3 3l10 10M13 3L3 13" {}
        }
    }
}

/// An old TV set: rabbit ears, the screen, and two knobs.
fn tv_icon() -> Markup {
    html! {
        svg class="tv-icon" viewBox="0 0 28 24" aria-hidden="true" {
            path class="tv-ears" d="M9 1.5l4 5M19 1.5l-4 5" {}
            rect x="1.5" y="6.5" width="25" height="16" rx="2.5" {}
            rect class="tv-cutout" x="4" y="9" width="14.5" height="11" rx="2" {}
            circle class="tv-cutout" cx="22.3" cy="11.8" r="2" {}
            circle class="tv-cutout" cx="22.3" cy="17.4" r="2" {}
        }
    }
}

/// A folded map.
fn map_icon() -> Markup {
    html! {
        svg class="fs-icon" viewBox="0 0 24 24" aria-hidden="true" {
            path d="M3 6.5L9 4l6 2.5L21 4v13.5L15 20l-6-2.5L3 20zM9 4v13.5M15 6.5V20" {}
        }
    }
}

/// A wide screen.
fn theater_icon() -> Markup {
    html! {
        svg class="fs-icon" viewBox="0 0 24 24" aria-hidden="true" {
            rect x="2" y="6" width="20" height="12" rx="1" {}
        }
    }
}

/// Four corners out, or in once fullscreen.
fn fullscreen_icon() -> Markup {
    html! {
        svg class="fs-icon" viewBox="0 0 24 24" aria-hidden="true" {
            path class="icon-enter" d="M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5" {}
            path class="icon-exit" d="M9 4v5H4M20 9h-5V4M15 20v-5h5M4 15h5v5" {}
        }
    }
}

#[cfg(test)]
mod tests {
    use coordinator_core::watch_videos::WatchLoopItem;

    use super::*;

    #[test]
    fn the_watch_party_offers_a_name_to_a_player_without_one() {
        let anonymous =
            watch_page("lobby", Viewer::Unnamed, &[], &WatchLoops::default()).into_string();
        assert!(anonymous.contains("Everyone here sees you as your npub."));
        // The way to fix it, loaded by htmx like every other navigation.
        assert!(anonymous.contains(r#"href="/payouts""#));
        assert!(anonymous.contains("Pick a leaderboard name"));

        let named = watch_page("lobby", Viewer::Named, &[], &WatchLoops::default()).into_string();
        assert!(!named.contains("Everyone here sees you as your npub."));
        assert!(!named.contains("Pick a leaderboard name"));
    }

    #[test]
    fn a_signed_out_visitor_watches_and_is_asked_to_log_in_to_chat() {
        let html =
            watch_page("lobby", Viewer::SignedOut, &[], &WatchLoops::default()).into_string();
        assert!(html.contains(r#"id="watchRoom""#));
        assert!(
            html.contains(r#"<form id="watchForm" class="watch-form" autocomplete="off" hidden>"#)
        );
        assert!(html.contains(r#"<div id="watchSignIn" class="watch-sign-in">"#));
        assert!(!html.contains("Everyone here sees you as your npub."));

        let html = watch_page("lobby", Viewer::Named, &[], &WatchLoops::default()).into_string();
        assert!(html.contains(r#"<div id="watchSignIn" class="watch-sign-in" hidden>"#));
        assert!(!html.contains(r#"autocomplete="off" hidden"#));
    }

    #[test]
    fn every_avatar_is_an_emoji_and_signed_out_visitors_see_them_too() {
        // Messages copy each emoji's picture from the picker, so it is there without a form.
        let html =
            watch_page("lobby", Viewer::SignedOut, &[], &WatchLoops::default()).into_string();
        for avatar in AVATARS {
            assert!(
                html.contains(&format!(r#"data-emoji="{}""#, avatar.id)),
                "{}",
                avatar.id
            );
        }
    }

    /// The JSON `watch.js` reads from the room's `name` attribute.
    fn data(html: &str, name: &str) -> serde_json::Value {
        let (_, rest) = html.split_once(&format!(r#"{name}=""#)).unwrap();
        let value = rest.split('"').next().unwrap();
        serde_json::from_str(&value.replace("&quot;", "\"").replace("&amp;", "&")).unwrap()
    }

    #[test]
    fn the_room_hands_the_script_its_loops_contests_and_cities() {
        let loops = WatchLoops {
            highlights: vec![WatchLoopItem {
                url: "https://media.example/Satellite%20loops/2019-06-24%20Raikoke.mp4".to_owned(),
                title: "Raikoke".to_owned(),
                about: "2019-06-24 · CSU/CIRA & NOAA".to_owned(),
            }],
            ..WatchLoops::default()
        };
        let contest = WatchContest {
            id: "0193f3a0".into(),
            queue: None,
            label: "Lake Effect".into(),
            weekly: false,
            start: OffsetDateTime::UNIX_EPOCH,
            end: OffsetDateTime::UNIX_EPOCH,
            entries: 2,
            cities: vec![TuningCity::new("Buffalo, NY", 42.94, -78.73)],
            picked: 1,
            mine: vec!["0193f3a1".into()],
        };
        let html = watch_page("lobby", Viewer::Named, &[contest], &loops).into_string();
        assert_eq!(
            data(&html, "data-loops")["highlights"][0]["about"],
            "2019-06-24 · CSU/CIRA & NOAA"
        );
        let contest = &data(&html, "data-contests")[0];
        assert_eq!(contest["start"], "1970-01-01T00:00:00Z");
        assert_eq!(contest["mine"][0], "0193f3a1");
        assert_eq!(
            contest["cities"][0],
            serde_json::json!({ "name": "Buffalo, NY", "lat": 42.94, "lon": -78.73, "region": "ne" })
        );
        // Every city across the country has a region for the Satellite channel.
        let country = data(&html, "data-country");
        assert_eq!(country.as_array().unwrap().len(), AROUND_THE_COUNTRY.len());
        assert!(country
            .as_array()
            .unwrap()
            .iter()
            .all(|city| city["region"].is_string()));
        // Each monitor has its own players, so screens show different loops and cameras.
        assert_eq!(
            html.matches(r#"<div class="loop" hidden><video muted playsinline loop>"#)
                .count(),
            4
        );
    }

    #[test]
    fn one_tuner_offers_every_channel_and_every_city_camera() {
        let html =
            watch_page("lobby", Viewer::SignedOut, &[], &WatchLoops::default()).into_string();
        assert_eq!(html.matches(r#"id="tuner""#).count(), 1);
        for channel in [
            "city",
            "cam",
            "satellite",
            "full",
            "current",
            "extended",
            "hourly",
            "regional",
            "loops",
            "highlights",
            "desk",
            "standings",
            "entry",
        ] {
            let button = format!(r#"data-channel="{channel}""#);
            assert_eq!(html.matches(&button).count(), 1, "{channel}");
        }
        assert!(html.contains(&format!(r#"data-hls="{}""#, HLS_JS.url)));
        let cams = data(&html, "data-cams");
        assert_eq!(cams.as_array().unwrap().len(), CITY_CAMS.len());
        for (cam, offered) in CITY_CAMS.iter().zip(cams.as_array().unwrap()) {
            assert!(cam.url.starts_with("https://"), "{}", cam.city);
            assert_eq!(offered["name"], cam.city);
            assert_eq!(offered["url"], cam.url);
        }
        // The tuner picks a camera by its city, so no city has two.
        let mut cities: Vec<_> = CITY_CAMS.iter().map(|cam| cam.city).collect();
        cities.sort();
        cities.dedup();
        assert_eq!(cities.len(), CITY_CAMS.len());
    }

    #[test]
    fn the_room_reaches_the_script_and_nothing_is_an_inline_handler() {
        let html = watch_page(
            "competition:0193f3a0",
            Viewer::Named,
            &[],
            &WatchLoops::default(),
        )
        .into_string();
        assert!(html.contains(r#"data-room="competition:0193f3a0""#));
        // The page's CSP allows no inline script, handlers included.
        assert!(!html.contains("onclick"));
        assert!(!html.contains("onsubmit"));
        // The script finds these by id.
        for id in [
            "watchStatus",
            "watchMessages",
            "watchForm",
            "watchMessage",
            "watchTags",
            "watchSend",
            "watchRemaining",
            "watchSignIn",
            "watchRoom",
            "roomContest",
            "roomScanLines",
            "roomLive",
            "roomChatShow",
            "roomChatHide",
            "roomTheater",
            "roomFullscreen",
            "watchCities",
            "watchChat",
            "tuner",
            "tunerCity",
            "tunerNow",
            "tunerChange",
            "tunerClose",
            "tunerScreens",
            "tunerChannels",
            "tunerContest",
            "tunerCities",
            "tunerCams",
            "tunerFound",
            "watchBoard",
            "watchMap",
            "roomMap",
        ] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "{id} is missing");
        }
    }
}
