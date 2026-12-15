//! Browser assets bundled by `coordinator-ui-assets` and embedded in the binary.

pub use coordinator_ui_assets::{
    avatar, find, Asset, Avatar, ADMIN_THEME_JS, ALL, APPLE_TOUCH_ICON_PNG, APP_JS, AVATARS,
    BULMA_CSS, FAVICON_ICO, FAVICON_SVG, HLS_JS, HTMX_JS, LOGIN_WORKER_JS, LOGO_SVG, POW_WORKER_JS,
    RECOVER_CSS, RECOVER_JS, STYLES_CSS, USA_MAP_SVG, WEATHER_MAP_JS,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_carry_a_content_hash() {
        for asset in ALL {
            let name = asset.url.strip_prefix("/assets/").unwrap();
            let hash = name.split('.').nth(1).unwrap();
            assert_eq!(hash.len(), 16, "{}", asset.url);
            assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }
}
