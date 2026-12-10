use maud::{html, Markup, DOCTYPE};
use serde_json::json;

use crate::{
    api::admin_auth::CSRF_HEADER,
    templates::assets::{ADMIN_THEME_JS, BULMA_CSS, HTMX_JS, STYLES_CSS},
};

pub struct AdminPageConfig<'a> {
    pub title: &'a str,
    pub api_base: &'a str,
    pub oracle_base: &'a str,
    pub explorer_url: &'a str,
    pub network: &'a str,
    /// Echoed by HTMX on every request; required for cookie-session state changes.
    pub csrf_token: Option<&'a str>,
}

pub fn admin_base(config: &AdminPageConfig, content: Markup) -> Markup {
    let csrf_headers = config
        .csrf_token
        .map(|token| json!({ CSRF_HEADER: token }).to_string());
    html! {
        (DOCTYPE)
        html lang="en" data-theme="dark" {
            head {
                meta charset="UTF-8";
                meta name="viewport" content="width=device-width, initial-scale=1.0";
                title { (config.title) }

                script src=(ADMIN_THEME_JS.url) {}
                link rel="stylesheet" href=(BULMA_CSS.url);
                link rel="stylesheet" href=(STYLES_CSS.url);

                script src=(HTMX_JS.url) defer {}

                style {
                    r#"
                        pre { background-color: #f4f4f4; padding: 10px; border-radius: 5px; overflow-x: auto; white-space: pre-wrap; font-family: monospace; outline: none; }
                        .invalid { border: 2px solid red; }
                        .is-hidden { display: none; }
                        .send-form { max-width: 500px; }
                        .notification { transition: all 0.3s ease-in-out; }
                        .notification.is-hidden { opacity: 0; transform: translateY(-10px); }
                    "#
                }
            }
            body.admin-shell data-api-base=(config.api_base)
                 data-oracle-base=(config.oracle_base)
                 data-explorer-url=(config.explorer_url)
                 data-network=(config.network)
                 // Every htmx request on the page carries the CSRF token.
                 hx-headers:inherited=[csrf_headers] {
                nav.admin-nav aria-label="Administration" {
                    strong { "5day4cast / Admin" }
                    a href="/admin/operations" aria-current=[config.title.starts_with("Competition").then_some("page")] { "Operations" }
                    a href="/admin/payments" aria-current=[config.title.starts_with("Payments").then_some("page")] { "Payments" }
                    a href="/admin/scorecard" aria-current=[(config.title == "Scorecard").then_some("page")] { "Scorecard" }
                    a href="/admin/stats" aria-current=[(config.title == "Stats").then_some("page")] { "Stats" }
                    a href="/admin/funds" aria-current=[config.title.starts_with("Funds").then_some("page")] { "Find customer funds" }
                    a href="/admin/competition" aria-current=[config.title.starts_with("Weather").then_some("page")] { "Discover games" }
                    a href="/admin/wallet" aria-current=[config.title.starts_with("Node").then_some("page")] { "Node & wallets" }
                    a href="/admin/keymeld" aria-current=[config.title.starts_with("Keymeld").then_some("page")] { "Keymeld" }
                    a href="/admin/services" aria-current=[(config.title == "Services").then_some("page")] { "Services" }
                    a href="/admin/watch-videos" aria-current=[(config.title == "Watch videos").then_some("page")] { "Watch videos" }
                    a href="/admin/visitors" aria-current=[(config.title == "Visitors").then_some("page")] { "Visitors" }
                    // The unread count loads after the page, so no page waits for it.
                    a href="/admin/mainnet-signups" aria-current=[(config.title == "Mainnet signups").then_some("page")] { "Mainnet signups" }
                    a href="/admin/feedback" aria-current=[(config.title == "Feedback").then_some("page")] {
                        "Feedback"
                        span hx-get="/admin/feedback/unread" hx-trigger="load" hx-swap="innerHTML" {}
                    }
                    label.admin-appearance hidden { "Appearance"
                        select id="admin-theme" {
                            option value="light" { "Light" }
                            option value="dark" selected { "Dark" }
                        }
                    }
                }

                div id="admin-content" {
                    (content)
                }
            }
        }
    }
}
