use maud::{html, Markup};

use crate::templates::assets::{Avatar, AVATARS};

/// The avatars as radio buttons named `name`, in the order players are offered them, after a
/// "None" choice. `picked` is checked. Images load lazily, so a picker in a closed `<details>`
/// downloads nothing until it is opened.
pub fn avatar_picker(name: &str, picked: Option<&str>) -> Markup {
    html! {
        fieldset class="avatar-picker" {
            legend class="is-sr-only" { "Avatar" }
            label class="avatar-choice" {
                input type="radio" name=(name) value="" checked[picked.is_none()];
                span class="avatar-none" { "None" }
            }
            @for avatar in AVATARS {
                label class="avatar-choice" {
                    input type="radio" name=(name) value=(avatar.id)
                          checked[picked == Some(avatar.id)];
                    (avatar_image(avatar, &spoken(avatar.id)))
                }
            }
        }
    }
}

/// An avatar, animated, or its first frame for players who ask for reduced motion. It loads
/// lazily, so one off screen or in a closed `<details>` downloads nothing.
pub fn avatar_image(avatar: &Avatar, alt: &str) -> Markup {
    html! {
        picture {
            source srcset=(avatar.still.url) media="(prefers-reduced-motion: reduce)";
            img src=(avatar.animated.url) alt=(alt) loading="lazy";
        }
    }
}

/// The weather an avatar shows, for screen readers: `ef1991-thunderstorms-4-91` reads as
/// "thunderstorms", without its set, the `cc`/`ef` panel it came from, or a date.
pub fn spoken(id: &str) -> String {
    id.split('-')
        .skip(1)
        .filter(|word| !matches!(*word, "cc" | "ef"))
        .map(|word| word.trim_end_matches(|c: char| c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_avatar_has_a_spoken_name() {
        for avatar in AVATARS {
            assert!(!spoken(avatar.id).is_empty(), "{}", avatar.id);
        }
        assert_eq!(spoken("ef1991-thunderstorms-4-91"), "thunderstorms");
        assert_eq!(spoken("ccef-cc-mostly-cloudy0"), "mostly cloudy");
    }
}
