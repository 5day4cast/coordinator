use maud::{html, Markup, DOCTYPE};

use crate::{
    assets::{
        APPLE_TOUCH_ICON_PNG, APP_JS, BULMA_CSS, FAVICON_ICO, FAVICON_SVG, HTMX_JS,
        LOGIN_WORKER_JS, STYLES_CSS,
    },
    components::{
        auth_modals,
        feedback::{feedback_link, feedback_modal},
        github_icon,
        mainnet_signup::{mainnet_signup_link, mainnet_signup_modal},
        navbar, RecoveryHelp,
    },
};

/// htmx 4 settings for the public pages, stated in full so they hold whatever
/// htmx's defaults become:
/// - requests only to this site (`mode`), each given up after 10 s; the
///   server answers within 400 ms even when the oracle is slow (fragments
///   say "still loading" and ask again instead);
/// - attributes apply to the element they are on, never to its children;
/// - error responses (4xx/5xx) are not swapped into the page unless the
///   element asks for its status with `hx-status:<code>`;
/// - history stores nothing: Back fetches the page from the server again
///   (htmx 4 keeps no snapshots, so account pages never sit in storage);
/// - no inline indicator styles (base.css has them);
/// - only this site's own htmx extensions may register: the NIP-98 signer
///   and the Trusted Types policy (shared/htmx_auth.js, htmx_security.js).
pub const HTMX_CONFIG: &str = r#"{"mode":"same-origin","defaultTimeout":10000,"implicitInheritance":false,"noSwap":[204,304,"4xx","5xx"],"history":true,"includeIndicatorCSS":false,"extensions":"fw-auth, fw-security"}"#;

/// Where players reach the people running the site.
pub const CONTACT_EMAIL: &str = "5day4cast@protonmail.com";

pub struct PageConfig<'a> {
    pub title: &'a str,
    pub api_base: &'a str,
    pub oracle_base: &'a str,
    pub network: &'a str,
    /// Hash of the WASM package on disk; versions its URLs so browsers can cache it.
    pub wasm_version: &'a str,
    /// What the sign-up dialog says about the recovery key.
    pub recovery: RecoveryHelp,
    /// Origin of the Satchel test-network wallet, when configured: the payment dialog and
    /// account menu link to it, and `shared/satchel.js` signs the player in there.
    pub satchel_url: Option<&'a str>,
    /// Address of the watch party's chat relay, when configured: the navbar shows the Watch
    /// party tab, and `pages/watch.js` opens this relay from the page.
    pub chat_relay: Option<&'a str>,
    /// Relays a Nostr-extension sign-up reads its own profile from
    /// (`shared/nostr_profile.js`). Empty reads no profile.
    pub profile_relays: &'a [String],
    /// The footer links to the feedback form, when it is on.
    pub feedback: bool,
    pub mainnet_signup: bool,
    /// Addresses of the songs the music button plays; no button without any.
    pub songs: &'a [String],
    /// Address of the CONUS satellite loop behind the page (immutable CDN URL when configured,
    /// otherwise `/satellite.mp4`).
    pub satellite_url: &'a str,
    /// Optional Google OAuth client ID for browser-only Google Drive recovery key backups.
    pub google_drive_client_id: Option<&'a str>,
    /// Optional Google OAuth authorization endpoint override.
    pub google_drive_oauth_url: Option<&'a str>,
    /// Optional Google Drive API origin override.
    pub google_drive_api_url: Option<&'a str>,
    /// Current request id joining browser telemetry to the server log.
    pub request_id: Option<&'a str>,
    /// Whether browser telemetry is enabled for this deployment.
    pub telemetry_enabled: bool,
}

pub fn base(config: &PageConfig, content: Markup) -> Markup {
    html! {
        (DOCTYPE)
        // One dark theme on every public page (static/styles.css, `.site`).
        html lang="en" data-theme="dark" class="site" {
            head {
                meta charset="UTF-8";
                meta name="viewport" content="width=device-width, initial-scale=1.0";
                meta name="theme-color" content="#081230";
                meta name="htmx-config" content=(HTMX_CONFIG);
                // The page's request id joins the browser's telemetry to the server's log.
                @if let Some(rid) = config.request_id {
                    meta name="request-id" content=(rid);
                }
                @if config.telemetry_enabled {
                    meta name="telemetry" content="on";
                }
                title { (config.title) }
                link rel="icon" href=(FAVICON_ICO.url) sizes="32x32";
                link rel="icon" href=(FAVICON_SVG.url) type="image/svg+xml";
                link rel="apple-touch-icon" href=(APPLE_TOUCH_ICON_PNG.url);

                link rel="stylesheet" href=(BULMA_CSS.url);
                link rel="stylesheet" href=(STYLES_CSS.url);

                script src=(HTMX_JS.url) defer {}
                script src=(APP_JS.url) defer {}
            }
            body data-api-base=(config.api_base) data-oracle-base=(config.oracle_base)
                 data-network=(config.network) data-wasm-version=(config.wasm_version)
                 data-login-worker=(LOGIN_WORKER_JS.url) data-satchel-url=[config.satchel_url]
                 data-chat-relay=[config.chat_relay]
                 data-recovery-enabled=(if config.recovery != RecoveryHelp::Off { "true" } else { "false" })
                 data-profile-relays=(config.profile_relays.join(" "))
                 data-google-drive-client-id=[config.google_drive_client_id]
                 data-google-drive-oauth-url=[config.google_drive_oauth_url]
                 data-google-drive-api-url=[config.google_drive_api_url] {
                a class="skip-link" href="#main-content" { "Skip to main content" }
                // Shown while a navigation is loading (see base.css).
                div class="page-loading" aria-hidden="true" {}
                // NOAA's satellite loop behind the page; shared/page.js starts it.
                video class="satellite" data-src=(config.satellite_url) muted loop playsinline
                      disableremoteplayback aria-hidden="true" {}
                (navbar(
                    config.network,
                    config.satchel_url,
                    config.songs,
                    config.chat_relay.is_some(),
                    config.feedback,
                ))

                section class="section site-main" {
                    // Back swaps in only the page content, fetched again
                    // (see HTMX_CONFIG); the navbar and dialogs keep their
                    // state and listeners.
                    main class="container" id="main-content" tabindex="-1" hx-history-elt {
                        (content)
                    }
                }

                footer class="site-footer" {
                    p {
                        a href="/help" hx-get="/help" hx-target="#main-content" hx-push-url="true" { "How to play" }
                        " · "
                        a href="/recover" { "Recover funds" }
                        " · Contact "
                        a href=(format!("mailto:{CONTACT_EMAIL}")) { (CONTACT_EMAIL) }
                        @if config.feedback {
                            " · "
                            (feedback_link())
                        }
                        @if config.mainnet_signup { " · " (mainnet_signup_link()) }
                    }
                    p class="site-footer-credits" {
                        "Results signed by the "
                        a href="https://www.4casttruth.win/" target="_blank" rel="noopener" { "4cast Truth Oracle" }
                        " · Satellite loop from "
                        a href="https://www.star.nesdis.noaa.gov/GOES/" target="_blank" rel="noopener" { "NOAA GOES-19" }
                        " · "
                        a href="https://github.com/5day4cast/coordinator" target="_blank" rel="noopener" {
                            (github_icon()) " Source"
                        }
                    }
                }

                (auth_modals(config.recovery, config.satchel_url))
                @if config.feedback {
                    (feedback_modal())
                }
                @if config.mainnet_signup { (mainnet_signup_modal()) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coordinator_core::satellite::SATELLITE_PATH;

    fn page() -> String {
        page_with(None)
    }

    fn base_config(satchel_url: Option<&str>) -> PageConfig<'_> {
        PageConfig {
            title: "Fantasy Weather",
            api_base: "https://5day4cast.com",
            oracle_base: "https://4casttruth.win",
            network: "signet",
            wasm_version: "abc123",
            recovery: RecoveryHelp::FileAndRelays,
            satchel_url,
            chat_relay: None,
            profile_relays: &[],
            feedback: false,
            mainnet_signup: true,
            songs: &[],
            satellite_url: SATELLITE_PATH,
            google_drive_client_id: None,
            google_drive_oauth_url: None,
            google_drive_api_url: None,
            request_id: None,
            telemetry_enabled: false,
        }
    }

    fn page_with(satchel_url: Option<&str>) -> String {
        let config = base_config(satchel_url);
        base(&config, html! { p { "content" } }).into_string()
    }

    /// Satchel's buttons, beside Zeus in the payment dialog and in the account menu, are on the
    /// page only when it is configured.
    #[test]
    fn satchel_is_offered_only_when_configured() {
        let html = page();
        assert!(html.contains(r#"id="walletLinkZeus""#));
        assert!(html.contains(r#"id="copyInvoiceButton""#));
        assert!(!html.contains("Satchel"));
        assert!(!html.contains("data-satchel"));

        let html = page_with(Some("https://wallet.5day4cast.com"));
        assert!(html.contains(r#"data-satchel-url="https://wallet.5day4cast.com""#));
        let zeus = html.find(r#"id="walletLinkZeus""#).unwrap();
        let pay = html.find(r#"id="walletLinkSatchel""#).unwrap();
        assert!(pay > zeus && html[zeus..pay].contains("Pay with Zeus"));
        assert!(html[pay..].contains("Pay with Satchel"));
        let menu = html.find(r#"id="logoutContainer""#).unwrap();
        let open = html.find(r#"id="openSatchelNavClick""#).unwrap();
        assert!(open > menu);
        assert!(html.contains(r#"href="https://wallet.5day4cast.com/wallet""#));
        assert!(html.contains(r#"data-satchel-next="/wallet""#));
        assert!(html[open..].contains("<span>Satchel</span>"));
    }

    #[test]
    fn pages_name_their_request_and_telemetry_only_when_on() {
        let html = page();
        assert!(!html.contains(r#"name="request-id""#));
        assert!(!html.contains(r#"name="telemetry""#));

        let mut config = base_config(None);
        config.request_id = Some("0192f1e0-aaaa-7bbb-8ccc-123456789abc");
        config.telemetry_enabled = true;
        let html = base(&config, html! { p { "content" } }).into_string();
        assert!(html.contains(
            r#"<meta name="request-id" content="0192f1e0-aaaa-7bbb-8ccc-123456789abc">"#
        ));
        assert!(html.contains(r#"<meta name="telemetry" content="on">"#));
    }

    #[test]
    fn the_footer_links_to_feedback_beside_contact_only_when_it_is_on() {
        let html = page();
        assert!(!html.contains("data-feedback-open"));
        assert!(!html.contains(r#"id="feedbackModal""#));

        let mut config = base_config(None);
        config.feedback = true;
        let html = base(&config, html! { p { "content" } }).into_string();
        let footer = &html[html.find(r#"<footer class="site-footer">"#).unwrap()..];
        let contact = footer.find("mailto:").unwrap();
        let link = footer
            .find(r#"<a href="/feedback" data-feedback-open"#)
            .unwrap();
        assert!(link > contact && footer[..footer.find("</footer>").unwrap()].contains("Feedback"));
        assert!(html.contains(r#"id="feedbackModal""#));
        let header = &html[..html.find("</header>").unwrap()];
        assert_eq!(
            header.matches("data-feedback-open").count(),
            2,
            "the header's Feedback, logged in and out"
        );
        // Still no inline style.
        assert!(!html.contains(" style="));
    }

    #[test]
    fn every_page_has_the_contact_email_in_its_footer() {
        let html = page();
        let footer = html.find(r#"<footer class="site-footer">"#).unwrap();
        assert!(html[footer..].contains(r#"href="mailto:5day4cast@protonmail.com""#));
    }

    #[test]
    fn every_page_links_to_recover_funds_in_its_footer_without_htmx() {
        let html = page();
        let footer = &html[html.find(r#"<footer class="site-footer">"#).unwrap()..];
        assert!(footer.contains(r#"<a href="/recover">Recover funds</a>"#));
        assert!(!footer.contains(r#"hx-get="/recover""#));
    }

    #[test]
    fn the_page_has_no_inline_script_or_style() {
        let html = page();
        for script in html.split("<script").skip(1) {
            assert!(
                script.starts_with(" src=\"/assets/"),
                "inline script: <script{script}"
            );
        }
        assert!(!html.contains("<style"));
        assert!(!html.contains(" style="));
        assert!(!html.contains(" onclick="));
        assert!(!html.contains("<base"), "base-uri 'none' forbids it");
    }

    #[test]
    fn htmx_sends_only_to_this_site_and_swaps_no_errors() {
        let config: serde_json::Value = serde_json::from_str(HTMX_CONFIG).unwrap();
        assert_eq!(config["mode"], "same-origin");
        assert_eq!(config["implicitInheritance"], false);
        assert_eq!(config["defaultTimeout"], 10_000);
        assert_eq!(
            config["noSwap"],
            serde_json::json!([204, 304, "4xx", "5xx"])
        );
        assert_eq!(config["includeIndicatorCSS"], false);
        assert!(page().contains(
            r#"<meta name="htmx-config" content="{&quot;mode&quot;:&quot;same-origin&quot;"#
        ));
    }

    /// On a touch screen Copy takes a tap at least 44 px tall and wide, centred on it: an inset
    /// around the button left 42. It is 46 px, since 44 between whole pixels covered only 43.
    #[test]
    fn copy_takes_a_44_px_tap_on_a_touch_screen() {
        use crate::css_check::{rule, value};
        let base = include_str!("base.css");
        let touch = &base[base.find("@media (pointer: coarse)").unwrap()..];
        let tap = rule(touch, ".copy-button::before");
        assert_eq!(value(tap, "height"), "46px");
        assert_eq!(value(tap, "width"), "max(calc(100% + 8px), 46px)");
    }

    /// Phone tables shrink small buttons to 32 px (styles.css); on a touch screen Picks keeps
    /// 44 px with a selector that outranks that one.
    #[test]
    fn picks_stays_44_px_tall_in_a_phone_table() {
        use crate::css_check::{rule, value};
        let site = include_str!("../../static/styles.css");
        let base = include_str!("base.css");
        assert_eq!(
            value(
                rule(site, ".table:not(.is-card-mobile) .button.is-small"),
                "min-height"
            ),
            "32px"
        );
        let touch = &base[base.find("@media (pointer: coarse)").unwrap()..];
        assert_eq!(
            value(
                rule(
                    touch,
                    ".table:not(.is-card-mobile) .button.is-small.picks-button"
                ),
                "min-height"
            ),
            "44px"
        );
    }
}
