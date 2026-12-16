use maud::{html, Markup};
use serde::Serialize;

use crate::{
    assets::{AVATARS, HLS_JS},
    components::{avatar_image, spoken},
};
use coordinator_core::watch_videos::WatchLoopItem;

mod cams;
pub use cams::{CityCam, CITY_CAMS, CITY_CAM_MEDIA};

/// A city a monitor can be tuned to, where WeatherStar reads its weather.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TuningCity {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

/// Who is in the room. Anyone can watch; chatting takes an account.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Viewer {
    SignedOut,
    /// An account with neither a leaderboard name nor a username.
    Unnamed,
    Named,
}

/// Major cities spread across the lower 48, which every tuner offers whatever is being played.
/// Each sits where the oracle's station for it does, so a contest's city lines up with it.
const AROUND_THE_COUNTRY: [(&str, f64, f64); 15] = [
    ("Atlanta, GA", 33.6297, -84.4422),
    ("Boston, MA", 42.3606, -71.0097),
    ("Chicago, IL", 41.9602, -87.9316),
    ("Dallas, TX", 32.8974, -97.022),
    ("Denver, CO", 39.8466, -104.6562),
    ("Kansas City, MO", 39.2975, -94.7309),
    ("Los Angeles, CA", 33.9382, -118.3866),
    ("Miami, FL", 25.7881, -80.3169),
    ("Minneapolis, MN", 44.8852, -93.2313),
    ("New Orleans, LA", 29.9974, -90.2777),
    ("New York, NY", 40.779, -73.9692),
    ("Phoenix, AZ", 33.4278, -112.0037),
    ("Salt Lake City, UT", 40.7707, -111.965),
    ("San Francisco, CA", 37.6196, -122.3656),
    ("Seattle, WA", 47.4447, -122.3144),
];

/// One competition's cities, listed together in each monitor's tuner.
#[derive(Debug, Clone, PartialEq)]
pub struct TuningGroup {
    /// The competition's id.
    pub id: String,
    pub label: String,
    pub cities: Vec<TuningCity>,
    /// How many of `cities`, from the first, the player picked.
    pub picked: usize,
}

/// One of the player's running entries, which the Pick tracker channel follows. WeatherStar
/// still runs for a city, whose clock and crawl it shows: the first one the entry picked.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackedEntry {
    pub id: String,
    pub label: String,
    pub city: TuningCity,
}

/// The room's contest list. Picking a contest tunes the screens to its Contest Desk, its Standings,
/// then its cities, the player's own first, each set shuffled by `watch.js`.
#[derive(Debug, Clone, PartialEq)]
pub enum Contests {
    /// The player's own running contests, each with the cities they picked first, then its others.
    Picked(Vec<TuningGroup>),
    /// The contests being played.
    Live(Vec<TuningGroup>),
}

/// The Watch party page: a room of up to four WeatherStar 4000+ monitors beside the players'
/// chat, which the chat relay carries.
///
/// The monitors frame this site's own WeatherStar (`/weatherstar/`). `watch.js` sets each one's
/// address from its tuner: a city and a channel, which is the set of WeatherStar screens it loops
/// through. The tuner lists `cities` and `AROUND_THE_COUNTRY`, and its search finds any city
/// the oracle has a station in (`/watch/cities`). The bar's contest list ([`Contests`]) tunes
/// every screen shown at once, and puts that contest first in each tuner. How many monitors
/// show and in what order, the contest picked, the scan lines, theater mode, whether the chat
/// shows and each tuning are kept in the player's browser.
///
/// `watch.js` opens the relay the page shell names in `data-chat-relay`, shows the messages
/// the relay holds for `room`, and publishes each message the player signs. The room reaches
/// the script through `data-room`, so a per-competition room needs no new page.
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
    cities: &[TuningGroup],
    contests: &Contests,
    loops: &[WatchLoopItem],
    highlights: &[WatchLoopItem],
    entries: &[TrackedEntry],
) -> Markup {
    html! {
        div id="watch" class="account-page watch-page" data-room=(room) {
            h1 class="is-sr-only" { "Watch party" }

            @if viewer == Viewer::Unnamed {
                p class="watch-anonymous" {
                    "Everyone here sees you as your npub. "
                    a href="/payouts" hx-get="/payouts" hx-target="#main-content"
                      hx-push-url="true" { "Pick a leaderboard name" }
                    " so the other players know who they are up against."
                }
            }

            // What goes fullscreen: the bar, the monitors and, unless the player hides it, the
            // chat.
            // Each satellite channel is offered when it has loops to play: `data-loops` holds
            // auto-updating NOAA GOES views ("Orbit Today") and `data-highlights` holds
            // operator-curated clips ("Satellite Classics"). `data-hls` is hls.js, which the City
            // cam channel imports to play its cameras' streams.
            div id="watchRoom" data-hls=(HLS_JS.url)
                data-loops=[(!loops.is_empty()).then(|| serde_json::to_string(loops).unwrap_or_default())]
                data-highlights=[(!highlights.is_empty()).then(|| serde_json::to_string(highlights).unwrap_or_default())] {
                div class="room-bar" {
                    span {
                        span class="bar-label" { "Screens" }
                        span class="segmented" {
                            @for screens in [1, 2, 4] {
                                button type="button" data-set-screens=(screens)
                                       aria-pressed=(screens == 1) { (screens) }
                            }
                        }
                    }
                    (contest_list(contests))
                    label class="switch" {
                        input type="checkbox" id="roomScanLines";
                        " CRT scan lines"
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
                        button type="button" class="bar-toggle" id="roomChatShow" hidden {
                            "Show chat"
                        }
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

                section class="wall" data-screens="1" aria-label="Monitors" {
                    @for channel in 1..=4 {
                        (monitor(channel, cities, entries))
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
                            button type="button" class="tune master-tune" aria-expanded="false" {
                                "Tune" (tv_icon())
                            }
                        }
                    }
                }

                section class="watch-card chat" {
                    div class="chat-head" {
                        h2 class="striped-title" { "Chat" }
                        button type="button" class="bar-toggle" id="roomChatHide" { "Hide chat" }
                    }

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
                                     required {}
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
        }
    }
}

/// Nothing when there is no contest to watch.
fn contest_list(contests: &Contests) -> Markup {
    let (Contests::Picked(contests) | Contests::Live(contests)) = contests;
    html! {
        @if !contests.is_empty() {
            label class="room-contest" {
                span class="bar-label" { "Contest" }
                select id="roomContest" {
                    option value="" { "Pick a contest" }
                    @for contest in contests {
                        option value=(contest.id)
                               data-picked=[(contest.picked > 0).then_some(contest.picked)]
                               data-cities=(serde_json::to_string(&contest.cities)
                                   .unwrap_or_default()) {
                            (contest.label)
                        }
                    }
                }
            }
        }
    }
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

/// Monitor `channel` of four: its plate with the tuner's button, the WeatherStar frame, and the
/// tuner. Only the first shows until the player picks more screens.
fn monitor(channel: usize, cities: &[TuningGroup], entries: &[TrackedEntry]) -> Markup {
    html! {
        figure class="monitor" hidden[channel > 1] {
            figcaption class="plate" {
                (grip())
                span class="plate-city" {}
                span class="plate-channel" {}
                button type="button" class="tune" aria-expanded="false"
                       aria-controls={ "tuner" (channel) } { "Tune" (tv_icon()) }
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
                    p class="loop-caption" {
                        span class="loop-title" {}
                        small class="loop-about" {}
                    }
                }
                // The Street Level channel plays a live camera here, captioned with where it looks.
                div class="cam" hidden {
                    video muted playsinline {}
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
            form id={ "tuner" (channel) } class="tuner" hidden {
                // watch.js suggests the cities that match as the player types, and puts the one
                // they pick in the City list.
                div class="tuner-search" {
                    label {
                        "Search"
                        input type="search" name="search" placeholder="City or state, like Boise"
                              autocomplete="off" spellcheck="false" role="combobox"
                              aria-autocomplete="list" aria-expanded="false"
                              aria-controls={ "tunerSuggestions" (channel) };
                    }
                    ul id={ "tunerSuggestions" (channel) } class="tuner-suggestions"
                       role="listbox" aria-label="Matching cities" hidden {}
                }
                label class="tuner-city" {
                    "City"
                    select name="city" {
                        @for group in cities {
                            optgroup label=(group.label) data-contest=(group.id) {
                                @for city in &group.cities {
                                    option value=(city.name) data-lat=(city.lat)
                                           data-lon=(city.lon) { (city.name) }
                                }
                            }
                        }
                        optgroup label="Around the country" {
                            @for (name, lat, lon) in AROUND_THE_COUNTRY {
                                option value=(name) data-lat=(lat) data-lon=(lon) { (name) }
                            }
                        }
                    }
                }
                // watch.js lists the channels, beside the screens each one shows.
                label { "Showing" select name="channel" {} }
                // The Pick tracker channel follows an entry instead of a city.
                @if !entries.is_empty() {
                    label class="tuner-entry" hidden {
                        "Entry"
                        select name="entry" {
                            @for entry in entries {
                                option value=(entry.id) data-city=(entry.city.name)
                                       data-lat=(entry.city.lat) data-lon=(entry.city.lon) {
                                    (entry.label)
                                }
                            }
                        }
                    }
                }
                // The Standings channel follows a contest instead of a city.
                @if !cities.is_empty() {
                    label class="tuner-contest" hidden {
                        "Contest"
                        select name="contest" {
                            @for group in cities {
                                @if let Some(city) = group.cities.first() {
                                    option value=(group.id) data-city=(city.name)
                                           data-lat=(city.lat) data-lon=(city.lon) {
                                        (group.label)
                                    }
                                }
                            }
                        }
                    }
                }
                // The Street Level channel follows a camera instead of a city, from a list of only
                // the cities that have one.
                label class="tuner-cam" hidden {
                    "City"
                    select name="cam" {
                        option value="" disabled selected hidden { "Pick a city" }
                        @for cam in CITY_CAMS {
                            option value=(cam.city) data-city=(cam.city) data-lat=(cam.lat)
                                   data-lon=(cam.lon) data-url=(cam.url) data-place=(cam.place)
                                   data-source=(cam.source) { (cam.city) }
                        }
                    }
                }
                button type="submit" { "Tune in" }
            }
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
    use super::*;

    #[test]
    fn the_watch_party_offers_a_name_to_a_player_without_one() {
        let anonymous =
            watch_page("lobby", Viewer::Unnamed, &[], &NONE, &[], &[], &[]).into_string();
        assert!(anonymous.contains("Everyone here sees you as your npub."));
        // The way to fix it, loaded by htmx like every other navigation.
        assert!(anonymous.contains(r#"href="/payouts""#));
        assert!(anonymous.contains("Pick a leaderboard name"));

        let named = watch_page("lobby", Viewer::Named, &[], &NONE, &[], &[], &[]).into_string();
        assert!(!named.contains("Everyone here sees you as your npub."));
        assert!(!named.contains("Pick a leaderboard name"));
    }

    #[test]
    fn a_signed_out_visitor_watches_and_is_asked_to_log_in_to_chat() {
        let html = watch_page("lobby", Viewer::SignedOut, &[], &NONE, &[], &[], &[]).into_string();
        assert!(html.contains(r#"id="watchRoom""#));
        assert!(
            html.contains(r#"<form id="watchForm" class="watch-form" autocomplete="off" hidden>"#)
        );
        assert!(html.contains(r#"<div id="watchSignIn" class="watch-sign-in">"#));
        assert!(!html.contains("Everyone here sees you as your npub."));

        let html = watch_page("lobby", Viewer::Named, &[], &NONE, &[], &[], &[]).into_string();
        assert!(html.contains(r#"<div id="watchSignIn" class="watch-sign-in" hidden>"#));
        assert!(!html.contains(r#"autocomplete="off" hidden"#));
    }

    #[test]
    fn every_avatar_is_an_emoji_and_signed_out_visitors_see_them_too() {
        // Messages copy each emoji's picture from the picker, so it is there without a form.
        let html = watch_page("lobby", Viewer::SignedOut, &[], &NONE, &[], &[], &[]).into_string();
        for avatar in AVATARS {
            assert!(
                html.contains(&format!(r#"data-emoji="{}""#, avatar.id)),
                "{}",
                avatar.id
            );
        }
    }

    #[test]
    fn the_room_offers_satellite_loops_and_highlights_only_when_there_are_some() {
        let html = watch_page("lobby", Viewer::Named, &[], &NONE, &[], &[], &[]).into_string();
        assert!(!html.contains("data-loops"));
        assert!(!html.contains("data-highlights"));

        let loops = [WatchLoopItem {
            url: "/satellite/conus/geocolor".to_owned(),
            title: "Continental US — GeoColor".to_owned(),
            about: "GOES-19 · NOAA/NESDIS · Last 4 hours".to_owned(),
        }];
        let highlights = [WatchLoopItem {
            url: "https://media.example/Satellite%20loops/2019-06-24%20Raikoke.mp4".to_owned(),
            title: "Raikoke".to_owned(),
            about: "2019-06-24 · CSU/CIRA & NOAA".to_owned(),
        }];
        let html =
            watch_page("lobby", Viewer::Named, &[], &NONE, &loops, &highlights, &[]).into_string();
        assert!(html.contains("data-loops="));
        assert!(html.contains("/satellite/conus/geocolor"));
        assert!(html.contains("data-highlights="));
        assert!(html.contains("2019-06-24%20Raikoke.mp4"));
        // Each monitor has its own player, so screens show different loops.
        assert_eq!(
            html.matches(r#"<div class="loop" hidden><video muted playsinline loop>"#)
                .count(),
            4
        );
    }

    #[test]
    fn each_tuner_offers_the_players_entries_only_when_there_are_some() {
        let html = watch_page("lobby", Viewer::Named, &[], &NONE, &[], &[], &[]).into_string();
        assert!(!html.contains("tuner-entry"));

        let entry = TrackedEntry {
            id: "0193f3a0-0000-7000-8000-000000000007".into(),
            label: "Lake Effect".into(),
            city: TuningCity {
                name: "Buffalo, NY".into(),
                lat: 42.94,
                lon: -78.73,
            },
        };
        let html = watch_page("lobby", Viewer::Named, &[], &NONE, &[], &[], &[entry]).into_string();
        assert_eq!(
            html.matches(concat!(
                r#"<option value="0193f3a0-0000-7000-8000-000000000007" data-city="Buffalo, NY" "#,
                r#"data-lat="42.94" data-lon="-78.73">Lake Effect</option>"#
            ))
            .count(),
            4
        );
    }

    #[test]
    fn each_tuner_offers_every_city_camera_by_its_city() {
        let html = watch_page("lobby", Viewer::SignedOut, &[], &NONE, &[], &[], &[]).into_string();
        assert!(html.contains(&format!(r#"data-hls="{}""#, HLS_JS.url)));
        for cam in CITY_CAMS {
            assert!(cam.url.starts_with("https://"), "{}", cam.city);
            assert_eq!(
                html.matches(&format!(r#"data-url="{}""#, cam.url)).count(),
                4,
                "{}",
                cam.city
            );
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
            &NONE,
            &[],
            &[],
            &[],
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
            "watchSend",
            "watchRemaining",
            "watchSignIn",
            "watchRoom",
            "roomScanLines",
            "roomChatShow",
            "roomChatHide",
            "roomTheater",
            "roomFullscreen",
        ] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "{id} is missing");
        }
    }

    #[test]
    fn the_tuners_list_each_competitions_cities_then_cities_across_the_country() {
        let cities = [TuningGroup {
            id: "0193f3a0".into(),
            label: "Lake Effect".into(),
            cities: vec![TuningCity {
                name: "Buffalo, NY".into(),
                lat: 42.94,
                lon: -78.73,
            }],
            picked: 0,
        }];
        let html = watch_page("lobby", Viewer::Named, &cities, &NONE, &[], &[], &[]).into_string();
        // One tuner per monitor, each with the competition's cities and where they are.
        assert_eq!(
            html.matches(r#"<optgroup label="Lake Effect" data-contest="0193f3a0">"#)
                .count(),
            4
        );
        assert!(html.contains(r#"value="Buffalo, NY" data-lat="42.94" data-lon="-78.73""#));
        let country = r#"<optgroup label="Around the country">"#;
        assert_eq!(html.matches(country).count(), 4);
        assert!(html.find("Lake Effect") < html.find(country));
        // The Standings channel follows the competition, with WeatherStar at its first city.
        assert_eq!(
            html.matches(
                r#"<option value="0193f3a0" data-city="Buffalo, NY" data-lat="42.94" data-lon="-78.73">Lake Effect</option>"#
            )
            .count(),
            4
        );

        // With no contest running, the cities across the country are all there is.
        let html = watch_page("lobby", Viewer::Named, &[], &NONE, &[], &[], &[]).into_string();
        assert_eq!(html.matches("<optgroup").count(), 4);
        assert_eq!(html.matches(r#"value="Seattle, WA" data-lat"#).count(), 4);
        assert!(!html.contains("tuner-contest"));
    }

    #[test]
    fn the_contest_list_offers_a_players_picks_else_the_live_contests() {
        let contest = TuningGroup {
            id: "0193f3a0".into(),
            label: "Lake Effect".into(),
            cities: vec![TuningCity {
                name: "Buffalo, NY".into(),
                lat: 42.94,
                lon: -78.73,
            }],
            picked: 1,
        };
        let picked = Contests::Picked(vec![contest.clone()]);
        let html = watch_page("lobby", Viewer::Named, &[], &picked, &[], &[], &[]).into_string();
        assert!(html.contains(r#"<select id="roomContest">"#));
        assert!(html.contains(
            r#"<option value="0193f3a0" data-picked="1" data-cities="[{&quot;name&quot;:&quot;Buffalo, NY&quot;,&quot;lat&quot;:42.94,&quot;lon&quot;:-78.73}]">Lake Effect</option>"#
        ));

        let live = Contests::Live(vec![TuningGroup {
            picked: 0,
            ..contest
        }]);
        let html = watch_page("lobby", Viewer::SignedOut, &[], &live, &[], &[], &[]).into_string();
        assert!(html.contains(r#"<option value="0193f3a0" data-cities="#));

        let html = watch_page("lobby", Viewer::SignedOut, &[], &NONE, &[], &[], &[]).into_string();
        assert!(!html.contains("roomContest"));
    }

    const NONE: Contests = Contests::Live(Vec::new());
}
