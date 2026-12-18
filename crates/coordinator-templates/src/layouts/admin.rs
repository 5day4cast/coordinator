use maud::{html, Markup, DOCTYPE};
use serde_json::json;

use coordinator_core::competition::CSRF_HEADER;

use crate::assets::{ADMIN_THEME_JS, BULMA_CSS, HTMX_JS, STYLES_CSS};

/// htmx 4 settings for the admin console: same-origin requests only, 15 s
/// timeout, and no inline indicator style tag.
pub const ADMIN_HTMX_CONFIG: &str =
    r#"{"mode":"same-origin","defaultTimeout":15000,"includeIndicatorCSS":false}"#;

/// Explicit navigation section for reliable `aria-current="page"` state across
/// every admin route, including detail views and standalone sub-pages like
/// `/admin/competition/map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminNav {
    Operations,
    Payments,
    Scorecard,
    Stats,
    Funds,
    Discover,
    WatchVideos,
    Wallet,
    Keymeld,
    Services,
    Visitors,
    MainnetSignups,
    Feedback,
}

impl AdminNav {
    /// Fallback inference from page title when callers omit an explicit section
    /// (for example synthetic offline previews).
    pub fn from_title(title: &str) -> Option<Self> {
        if title.starts_with("Competition") || title.starts_with("Refund timing") {
            Some(Self::Operations)
        } else if title.starts_with("Payments") {
            Some(Self::Payments)
        } else if title.starts_with("Scorecard") {
            Some(Self::Scorecard)
        } else if title.starts_with("Stats") {
            Some(Self::Stats)
        } else if title.starts_with("Funds") {
            Some(Self::Funds)
        } else if title.starts_with("Weather") || title.starts_with("Station map") {
            Some(Self::Discover)
        } else if title.starts_with("Watch videos") {
            Some(Self::WatchVideos)
        } else if title.starts_with("Node") {
            Some(Self::Wallet)
        } else if title.starts_with("Keymeld") {
            Some(Self::Keymeld)
        } else if title == "Services" {
            Some(Self::Services)
        } else if title.starts_with("Visitors") {
            Some(Self::Visitors)
        } else if title.starts_with("Mainnet signups") {
            Some(Self::MainnetSignups)
        } else if title.starts_with("Feedback") {
            Some(Self::Feedback)
        } else {
            None
        }
    }
}

pub struct AdminPageConfig<'a> {
    pub title: &'a str,
    pub active: Option<AdminNav>,
    pub api_base: &'a str,
    pub oracle_base: &'a str,
    pub explorer_url: &'a str,
    pub network: &'a str,
    /// Echoed by HTMX on every request; required for cookie-session state changes.
    pub csrf_token: Option<&'a str>,
}

fn nav_link(active: Option<AdminNav>, item: AdminNav, href: &str, label: &str) -> Markup {
    html! {
        a href=(href) aria-current=[(active == Some(item)).then_some("page")] { (label) }
    }
}

pub fn admin_base(config: &AdminPageConfig, content: Markup) -> Markup {
    let active = config.active.or_else(|| AdminNav::from_title(config.title));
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
                meta name="htmx-config" content=(ADMIN_HTMX_CONFIG);

                script src=(ADMIN_THEME_JS.url) {}
                link rel="stylesheet" href=(BULMA_CSS.url);
                link rel="stylesheet" href=(STYLES_CSS.url);

                script src=(HTMX_JS.url) defer {}
            }
            body.admin-shell data-api-base=(config.api_base)
                 data-oracle-base=(config.oracle_base)
                 data-explorer-url=(config.explorer_url)
                 data-network=(config.network)
                 // Every htmx request on the page carries the CSRF token.
                 hx-headers:inherited=[csrf_headers] {
                a.skip-link href="#admin-content" { "Skip to main content" }
                nav.admin-nav aria-label="Administration" {
                    strong.admin-nav-brand { "5day4cast / Admin" }
                    div.admin-nav-groups {
                        div.admin-nav-group {
                            span.admin-nav-label aria-hidden="true" { "Floor" }
                            (nav_link(active, AdminNav::Operations, "/admin/operations", "Operations"))
                            (nav_link(active, AdminNav::Payments, "/admin/payments", "Payments"))
                            (nav_link(active, AdminNav::Scorecard, "/admin/scorecard", "Scorecard"))
                            (nav_link(active, AdminNav::Stats, "/admin/stats", "Stats"))
                            (nav_link(active, AdminNav::Funds, "/admin/funds", "Find customer funds"))
                        }
                        div.admin-nav-group {
                            span.admin-nav-label aria-hidden="true" { "Games" }
                            (nav_link(active, AdminNav::Discover, "/admin/competition", "Discover games"))
                            (nav_link(active, AdminNav::WatchVideos, "/admin/watch-videos", "Watch videos"))
                        }
                        div.admin-nav-group {
                            span.admin-nav-label aria-hidden="true" { "Systems" }
                            (nav_link(active, AdminNav::Wallet, "/admin/wallet", "Node & wallets"))
                            (nav_link(active, AdminNav::Keymeld, "/admin/keymeld", "Keymeld"))
                            (nav_link(active, AdminNav::Services, "/admin/services", "Services"))
                        }
                        div.admin-nav-group {
                            span.admin-nav-label aria-hidden="true" { "Players" }
                            (nav_link(active, AdminNav::Visitors, "/admin/visitors", "Visitors"))
                            (nav_link(active, AdminNav::MainnetSignups, "/admin/mainnet-signups", "Mainnet signups"))
                            // The unread count loads after the page, so no page waits for it.
                            a href="/admin/feedback" aria-current=[(active == Some(AdminNav::Feedback)).then_some("page")] {
                                "Feedback"
                                span hx-get="/admin/feedback/unread" hx-trigger="load" hx-swap="innerHTML" {}
                            }
                        }
                    }
                    label.admin-appearance hidden { "Appearance"
                        select id="admin-theme" {
                            option value="light" { "Light" }
                            option value="dark" selected { "Dark" }
                        }
                    }
                }

                div id="admin-htmx-error" class="admin-htmx-banner" role="alert" hidden {}

                div id="admin-content" tabindex="-1" {
                    (content)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_shell_has_skip_link_grouped_nav_htmx_config_and_no_inline_style() {
        let html = admin_base(
            &AdminPageConfig {
                title: "Station map",
                active: Some(AdminNav::Discover),
                api_base: "",
                oracle_base: "",
                explorer_url: "",
                network: "signet",
                csrf_token: Some("tok"),
            },
            html! { main.admin-workspace { h1 { "Map" } } },
        )
        .into_string();

        assert!(
            !html.contains("<style>"),
            "inline <style> must not be emitted"
        );
        assert!(html.contains(r##"class="skip-link" href="#admin-content""##));
        assert!(html.contains(r#"name="htmx-config""#));
        assert!(html.contains(r#"id="admin-htmx-error""#));
        assert!(html.contains(r#"href="/admin/competition" aria-current="page""#));
        assert!(!html.contains(r#"href="/admin/operations" aria-current="page""#));
    }
}
