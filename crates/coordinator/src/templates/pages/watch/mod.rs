use maud::{html, Markup};

/// A city a monitor can be tuned to, where WeatherStar reads its weather.
#[derive(Debug, Clone, PartialEq)]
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

/// One competition's cities, listed together in each monitor's tuner.
#[derive(Debug, Clone, PartialEq)]
pub struct TuningGroup {
    pub label: String,
    pub cities: Vec<TuningCity>,
}

/// The Watch party page: a room of up to four WeatherStar 4000+ monitors beside the players'
/// chat, which the chat relay carries.
///
/// The monitors frame this site's own WeatherStar (`/weatherstar/`). `watch.js` sets each one's
/// address from its tuner: a city from `cities` and a channel, which is the set of WeatherStar
/// screens it loops through. How many monitors show, the scan lines, whether the chat shows and
/// each tuning are kept in the player's browser.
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
pub fn watch_page(room: &str, viewer: Viewer, cities: &[TuningGroup]) -> Markup {
    // With no competition running, or the oracle's stations not read in time, the monitors
    // show the city the lobby's WeatherStar opens on.
    let fallback;
    let cities = if cities.is_empty() {
        fallback = [TuningGroup {
            label: "No contest running".into(),
            cities: vec![TuningCity {
                name: "Chicago, IL".into(),
                lat: 41.9,
                lon: -87.6,
            }],
        }];
        &fallback[..]
    } else {
        cities
    };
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
            div id="watchRoom" {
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
                    label class="switch" {
                        input type="checkbox" id="roomScanLines";
                        " CRT scan lines"
                    }
                    span class="bar-actions" {
                        button type="button" class="bar-toggle" id="roomChatShow" hidden {
                            "Show chat"
                        }
                        button type="button" class="bar-button" id="roomFullscreen"
                               data-fullscreen hidden {
                            span class="fullscreen-label" { "Fullscreen" }
                        }
                    }
                }

                section class="wall" data-screens="1" aria-label="Monitors" {
                    @for channel in 1..=4 {
                        (monitor(channel, cities))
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
                        textarea id="watchMessage" name="message" class="textarea watch-input"
                                 rows="2" placeholder="Banter here"
                                 required {}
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

/// Monitor `channel` of four: its plate with the tuner's button, the WeatherStar frame, and the
/// tuner. Only the first shows until the player picks more screens.
fn monitor(channel: usize, cities: &[TuningGroup]) -> Markup {
    html! {
        figure class="monitor" hidden[channel > 1] {
            figcaption class="plate" {
                span class="plate-ch" { "CH " (channel) }
                span class="plate-city" {}
                span class="plate-channel" {}
                button type="button" class="tune" aria-expanded="false" { "Tune" }
                button type="button" class="plate-fullscreen" data-fullscreen {
                    (fullscreen_icon())
                    span class="fullscreen-label" { "Fullscreen" }
                }
            }
            div class="screen" {
                iframe title={ "WeatherStar monitor " (channel) } loading="lazy" tabindex="-1" {}
                // WeatherStar runs as a kiosk, so taps and clicks land here: a tap shows the
                // fullscreen button, a double tap goes fullscreen.
                div class="screen-tap" aria-hidden="true" {}
                button type="button" class="screen-fullscreen" data-fullscreen {
                    (fullscreen_icon())
                    span class="fullscreen-label is-sr-only" { "Fullscreen" }
                }
            }
            form class="tuner" hidden {
                label {
                    "City"
                    select name="city" {
                        @for group in cities {
                            optgroup label=(group.label) {
                                @for city in &group.cities {
                                    option value=(city.name) data-lat=(city.lat)
                                           data-lon=(city.lon) { (city.name) }
                                }
                            }
                        }
                    }
                }
                // watch.js lists the channels, beside the screens each one shows.
                label { "Showing" select name="channel" {} }
                button type="submit" { "Tune in" }
            }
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
        let anonymous = watch_page("lobby", Viewer::Unnamed, &[]).into_string();
        assert!(anonymous.contains("Everyone here sees you as your npub."));
        // The way to fix it, loaded by htmx like every other navigation.
        assert!(anonymous.contains(r#"href="/payouts""#));
        assert!(anonymous.contains("Pick a leaderboard name"));

        let named = watch_page("lobby", Viewer::Named, &[]).into_string();
        assert!(!named.contains("Everyone here sees you as your npub."));
        assert!(!named.contains("Pick a leaderboard name"));
    }

    #[test]
    fn a_signed_out_visitor_watches_and_is_asked_to_log_in_to_chat() {
        let html = watch_page("lobby", Viewer::SignedOut, &[]).into_string();
        assert!(html.contains(r#"id="watchRoom""#));
        assert!(
            html.contains(r#"<form id="watchForm" class="watch-form" autocomplete="off" hidden>"#)
        );
        assert!(html.contains(r#"<div id="watchSignIn" class="watch-sign-in">"#));
        assert!(!html.contains("Everyone here sees you as your npub."));

        let html = watch_page("lobby", Viewer::Named, &[]).into_string();
        assert!(html.contains(r#"<div id="watchSignIn" class="watch-sign-in" hidden>"#));
        assert!(!html.contains(r#"autocomplete="off" hidden"#));
    }

    #[test]
    fn the_room_reaches_the_script_and_nothing_is_an_inline_handler() {
        let html = watch_page("competition:0193f3a0", Viewer::Named, &[]).into_string();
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
            "roomFullscreen",
        ] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "{id} is missing");
        }
    }

    #[test]
    fn the_tuners_list_each_competitions_cities_and_fall_back_to_one() {
        let cities = [TuningGroup {
            label: "Lake Effect".into(),
            cities: vec![TuningCity {
                name: "Buffalo, NY".into(),
                lat: 42.94,
                lon: -78.73,
            }],
        }];
        let html = watch_page("lobby", Viewer::Named, &cities).into_string();
        // One tuner per monitor, each with the competition's cities and where they are.
        assert_eq!(html.matches(r#"<optgroup label="Lake Effect">"#).count(), 4);
        assert!(html.contains(r#"value="Buffalo, NY" data-lat="42.94" data-lon="-78.73""#));
        assert!(!html.contains("Chicago, IL"));

        let html = watch_page("lobby", Viewer::Named, &[]).into_string();
        assert!(html.contains(r#"value="Chicago, IL""#));
    }
}
