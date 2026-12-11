//! `/recover`: the recovery page. It needs nothing from the coordinator but this shell and the
//! WASM module, so the same page works hosted anywhere once the coordinator is gone.
//!
//! `/recover/5day4cast-recovery.html`: downloadable single-file offline copy embedding the CSS,
//! hand-written JS, and base64-encoded recovery-only WASM module with its SHA-256 CSP.

use std::{path::Path, sync::Arc};

use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use sha2::{Digest, Sha256};

use crate::{
    startup::AppState,
    templates::pages::{recover_page, RecoverConfig},
};

const STANDALONE_TEMPLATE: &str =
    include_str!("../../../../../coordinator-recover-wasm/page/template.html");
const STANDALONE_CSS: &str =
    include_str!("../../../../../coordinator-recover-wasm/page/recover.css");
const STANDALONE_JS: &str = include_str!("../../../../../coordinator-recover-wasm/page/recover.js");

pub async fn recover_page_handler(State(state): State<Arc<AppState>>) -> Response {
    let network = state.bitcoin.get_network().to_string();
    let page = recover_page(&RecoverConfig {
        network: &network,
        oracle_base: &state.oracle_url,
        wasm_version: &state.wasm_version,
        google_drive_client_id: state.google_drive_client_id.as_deref(),
        google_drive_oauth_url: state.google_drive_oauth_url.as_deref(),
        google_drive_api_url: state.google_drive_api_url.as_deref(),
    });
    let mut response = Html(page.into_string()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Assemble the single-file offline `5day4cast-recovery.html` using the same placeholders and
/// SHA-256 script CSP as `scripts/assemble-recover-page.py`.
pub fn assemble_standalone_recovery_html(wasm_bytes: &[u8]) -> Result<String, &'static str> {
    if wasm_bytes.is_empty() {
        return Err("empty recovery WASM binary");
    }
    let wasm_b64 = BASE64.encode(wasm_bytes);
    if !STANDALONE_JS.contains("__WASM_BASE64__") {
        return Err("missing __WASM_BASE64__ placeholder");
    }
    let script = STANDALONE_JS.replacen("__WASM_BASE64__", &wasm_b64, 1);
    let script_sha256 = BASE64.encode(Sha256::digest(script.as_bytes()));
    let html = STANDALONE_TEMPLATE
        .replacen("__SCRIPT_SHA256__", &script_sha256, 1)
        .replacen("__CSS__", STANDALONE_CSS.trim(), 1)
        .replacen("__VERSION__", env!("CARGO_PKG_VERSION"), 1)
        .replacen("__COMMIT__", "coordinator", 1)
        .replacen("__SCRIPT__", &script, 1);
    Ok(html)
}

/// Serves `5day4cast-recovery.html` as a downloadable standalone file. Uses a prebuilt file in
/// `ui_dir` when present, otherwise assembles it from `ui_dir/pkg/coordinator_recover_wasm.wasm`.
pub async fn recover_download_handler(State(state): State<Arc<AppState>>) -> Response {
    let ui_dir = Path::new(&state.ui_dir);
    let prebuilt = ui_dir.join("5day4cast-recovery.html");
    let body = if let Ok(bytes) = tokio::fs::read(&prebuilt).await {
        bytes
    } else {
        let wasm_path = ui_dir.join("pkg").join("coordinator_recover_wasm.wasm");
        let Ok(wasm_bytes) = tokio::fs::read(&wasm_path).await else {
            return (
                StatusCode::NOT_FOUND,
                "Offline recovery tool is not built on this server yet.",
            )
                .into_response();
        };
        match assemble_standalone_recovery_html(&wasm_bytes) {
            Ok(html) => html.into_bytes(),
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not assemble offline recovery tool.",
                )
                    .into_response();
            }
        }
    };
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static(r#"attachment; filename="5day4cast-recovery.html""#),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}
