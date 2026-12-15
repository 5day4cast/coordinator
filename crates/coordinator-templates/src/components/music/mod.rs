use maud::{html, Markup};

/// Turns the site's music on and off. A page may have several; `music.js` keeps them in step.
pub fn music_toggle() -> Markup {
    html! {
        button type="button" class="button is-small is-ghost-line music-toggle" aria-pressed="false" {
            span aria-hidden="true" { "♪" }
            span class="music-label" { "Music" }
        }
    }
}

/// The header's button and the player behind every button, when there are `songs`. The header
/// stays through navigations, so the music plays on.
pub fn music(songs: &[String]) -> Markup {
    html! {
        @if !songs.is_empty() {
            (music_toggle())
            audio id="music" preload="none"
                data-songs=(serde_json::to_string(songs).unwrap_or_default()) {}
        }
    }
}
