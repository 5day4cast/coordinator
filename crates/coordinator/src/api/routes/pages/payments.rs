//! Operator Payments & Refunds Andon board handler (`/admin/payments`).

use std::sync::Arc;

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
    api::admin_auth::AdminCsrf, domain::admin_payments::PaymentsWindow, startup::AppState,
    templates::admin::payments::payments_page,
};

#[derive(Debug, Default, Deserialize)]
pub struct PaymentsQuery {
    #[serde(default)]
    window: String,
}

pub async fn payments_page_handler(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    Query(query): Query<PaymentsQuery>,
    headers: HeaderMap,
) -> Html<String> {
    let window = PaymentsWindow::parse(&query.window).unwrap_or_default();
    let content = match state.coordinator.admin_payments_report(window).await {
        Ok(report) => payments_page(&report),
        Err(error) => {
            log::error!("Failed to load operator payments report: {error}");
            html! {
                main.admin-workspace {
                    p.eyebrow { "Money flow · Andon" }
                    h1 { "Payments & refunds" }
                    p.notice { "Payment and refund records could not be loaded. Retry shortly." }
                }
            }
        }
    };
    render_admin_fragment(
        &headers,
        &state,
        &csrf,
        "Payments & refunds",
        crate::templates::layouts::admin::AdminNav::Payments,
        content,
    )
}
