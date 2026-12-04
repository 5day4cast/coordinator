use maud::{html, Markup};

/// The Watch party page: players' chat about the forecasts, carried by the chat relay.
///
/// `watch.js` opens the relay the page shell names in `data-chat-relay`, shows the messages
/// the relay holds for `room`, and publishes each message the player signs. The room reaches
/// the script through `data-room`, so a per-competition room needs no new page.
///
/// A name above a message comes from the coordinator, not from the relay: the script asks
/// `/api/v1/users/names` for the authors on screen. An author the coordinator knows no name
/// for shows as a shortened `npub`.
pub fn watch_page(room: &str) -> Markup {
    html! {
        div id="watch" class="account-page watch-page" data-room=(room) {
            div {
                h1 class="title page-title" { "Watch party" }
                p class="watch-lead" {
                    "Talk about the forecasts with the other players. Every message is signed \
                     with your account's key and carried by the 5day4cast chat relay."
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
