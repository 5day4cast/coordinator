//! Operator Competition Scorecard handler (`/admin/scorecard`).

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::Html,
    Extension,
};
use maud::html;
use serde::Deserialize;

use super::admin::render_admin_fragment;
use crate::{
    api::admin_auth::AdminCsrf, domain::admin_scorecard::ScorecardWindow, startup::AppState,
    templates::admin::scorecard::scorecard_page,
};

#[derive(Debug, Default, Deserialize)]
pub struct ScorecardQuery {
    #[serde(default)]
    window: String,
}

pub async fn scorecard_page_handler(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    Query(query): Query<ScorecardQuery>,
    headers: HeaderMap,
) -> Html<String> {
    let window = ScorecardWindow::parse(&query.window).unwrap_or_default();
    // Read already-cached station names with zero wait so the scorecard never blocks on the oracle.
    let stations = state.leaderboards.stations(Duration::ZERO).await;
    let content = match state
        .coordinator
        .admin_scorecard_report(window, stations.value().map(Vec::as_slice))
        .await
    {
        Ok(report) => scorecard_page(&report),
        Err(error) => {
            log::error!("Failed to load operator competition scorecard: {error}");
            html! {
                main.admin-workspace {
                    p.eyebrow { "Competition health · Andon" }
                    h1 { "Competition scorecard" }
                    p.notice { "Competition scorecard data could not be loaded. Retry shortly." }
                }
            }
        }
    };
    render_admin_fragment(
        &headers,
        &state,
        &csrf,
        "Scorecard",
        crate::templates::layouts::admin::AdminNav::Scorecard,
        content,
    )
}
