//! Operator Game & Player Stats handler (`/admin/stats`).

use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::Html,
    Extension,
};
use maud::html;
use nostr::ToBech32;
use serde::Deserialize;

use super::admin::render_admin_fragment;
use crate::{
    api::admin_auth::AdminCsrf,
    domain::admin_stats::{RulesFilter, StatsWindow},
    startup::AppState,
    templates::admin::stats::stats_page,
};

#[derive(Debug, Default, Deserialize)]
pub struct StatsQuery {
    #[serde(default)]
    window: String,
    #[serde(default)]
    rules: String,
}

pub async fn stats_page_handler(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    Query(query): Query<StatsQuery>,
    headers: HeaderMap,
) -> Html<String> {
    let window = StatsWindow::parse(&query.window).unwrap_or_default();
    let rules = RulesFilter::parse(&query.rules).unwrap_or_default();

    let content = match state
        .coordinator
        .admin_stats_report(window, rules, &HashMap::new())
        .await
    {
        Ok(mut report) => {
            // Resolve public display names / usernames only for repeat players on the board.
            for row in &mut report.skill.leaderboard {
                if let Ok(pk) = nostr::PublicKey::from_hex(&row.pubkey) {
                    let npub = pk.to_bech32().unwrap_or_else(|never| match never {});
                    if let Ok((Some(name), _)) =
                        state.users_info.name_and_avatar_by_pubkey(&npub).await
                    {
                        row.display_name = name;
                    }
                }
            }
            stats_page(&report)
        }
        Err(error) => {
            log::error!("Failed to load operator game stats: {error}");
            html! {
                main.admin-workspace {
                    p.eyebrow { "Game balance · Mieruka" }
                    h1 { "Game & player stats" }
                    p.notice { "Game and player statistics could not be loaded. Retry shortly." }
                }
            }
        }
    };
    render_admin_fragment(
        &headers,
        &state,
        &csrf,
        "Stats",
        crate::templates::layouts::admin::AdminNav::Stats,
        content,
    )
}
