use maud::{html, Markup};

/// The Watch party page: players' chat about the forecasts, carried by the chat relay.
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
/// `has_name` is false only for an account with neither, which a Nostr-extension sign-up has:
/// it shows as a shortened `npub`. The page then says so and links to where a name is set,
/// because an npub tells nobody who is playing.
pub fn watch_page(room: &str, has_name: bool) -> Markup {
    html! {
        div id="watch" class="account-page watch-page" data-room=(room) {
            div {
                h1 class="title page-title" { "Watch party" }
                p class="watch-lead" {
                    "Talk about the forecasts with the other players. Every message is signed \
                     with your account's key and carried by the 5day4cast chat relay."
                }

                @if !has_name {
                    p class="watch-anonymous" {
                        "Everyone here sees you as your npub. "
                        a href="/payouts" hx-get="/payouts" hx-target="#main-content"
                          hx-push-url="true" { "Pick a leaderboard name" }
                        " so the other players know who they are up against."
                    }
                }

                section class="watch-card" {
                    h2 class="striped-title" { "Chat" }

                    // The script replaces this text as the relay connects, reconnects or fails.
                    p id="watchStatus" class="watch-status" role="status" aria-live="polite" {
                        "Connecting to the chat relay…"
                    }

                    // Oldest first, so new messages arrive at the bottom.
                    ol id="watchMessages" class="watch-messages" aria-label="Chat messages" {}

                    form id="watchForm" class="watch-form" autocomplete="off" {
                        label class="is-sr-only" for="watchMessage" { "Your message" }
                        textarea id="watchMessage" name="message" class="textarea watch-input"
                                 rows="2" placeholder="Say something about the forecast…"
                                 required {}
                        div class="watch-form-actions" {
                            span id="watchRemaining" class="watch-remaining" aria-live="polite" {}
                            button id="watchSend" type="submit" class="button is-primary" {
                                "Send"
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
    fn the_watch_party_offers_a_name_to_a_player_without_one() {
        let anonymous = watch_page("lobby", false).into_string();
        assert!(anonymous.contains("Everyone here sees you as your npub."));
        // The way to fix it, loaded by htmx like every other navigation.
        assert!(anonymous.contains(r#"href="/payouts""#));
        assert!(anonymous.contains("Pick a leaderboard name"));

        let named = watch_page("lobby", true).into_string();
        assert!(!named.contains("Everyone here sees you as your npub."));
        assert!(!named.contains("Pick a leaderboard name"));
    }

    #[test]
    fn the_room_reaches_the_script_and_nothing_is_an_inline_handler() {
        let html = watch_page("competition:0193f3a0", true).into_string();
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
        ] {
            assert!(html.contains(&format!(r#"id="{id}""#)), "{id} is missing");
        }
    }
}
