//! Operator routes for curating the Watch party's satellite video channels ("Orbit Today"
//! NOAA GOES loops and "Satellite Classics" media-folder clips).

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use axum::{
    extract::State,
    http::HeaderMap,
    response::{Html, IntoResponse, Response},
    Extension,
};
use axum_extra::extract::Form;
use log::error;
use serde::Deserialize;
use time::OffsetDateTime;

use super::admin::render_admin_fragment;
use crate::{
    api::{
        admin_auth::AdminCsrf,
        satellite::{live_loop_options, LiveLoopOption},
    },
    domain::watch_videos::{
        parse_highlight_option, resolve_live_option, ChannelSelection, ChannelState,
        HighlightOption, WatchVideoChannel,
    },
    startup::AppState,
    templates::admin::watch_videos::{
        highlights_form_response, live_form_response, watch_videos_page, AdminLiveOption,
        HighlightsSection, LiveSection,
    },
};

/// How long `/admin/watch-videos` waits on a cold start for the first S3/manifest fetch.
const ADMIN_MEDIA_WAIT: Duration = Duration::from_secs(3);
const MAX_ITEM_KEY_LEN: usize = 512;

#[derive(Debug, Default, Deserialize)]
pub struct VideoCurationForm {
    #[serde(default)]
    pub items: Vec<String>,
}

async fn load_highlights_context(
    state: &AppState,
) -> (Vec<HighlightOption>, ChannelState, Vec<String>) {
    let urls = match &state.loops {
        Some(folder) => folder.files_wait(ADMIN_MEDIA_WAIT).await,
        None => Vec::new(),
    };
    let options: Vec<HighlightOption> =
        urls.iter().map(|url| parse_highlight_option(url)).collect();
    let known: BTreeSet<&str> = options.iter().map(|opt| opt.key.as_str()).collect();
    let channel_state = state
        .watch_videos
        .get(WatchVideoChannel::Highlights)
        .await
        .inspect_err(|err| error!("Failed to load watch highlights curation: {err}"))
        .unwrap_or_default();
    let missing_keys = match &channel_state.selection {
        ChannelSelection::Curated(keys) => keys
            .iter()
            .filter(|key| !known.contains(key.as_str()))
            .cloned()
            .collect(),
        ChannelSelection::Default => Vec::new(),
    };
    (options, channel_state, missing_keys)
}

async fn load_live_context(
    state: &AppState,
) -> (Vec<AdminLiveOption>, ChannelState, Option<String>) {
    if let Some(manifest) = &state.satellite_manifest {
        manifest.warm_wait(ADMIN_MEDIA_WAIT).await;
    }
    let channel_state = state
        .watch_videos
        .get(WatchVideoChannel::Live)
        .await
        .inspect_err(|err| error!("Failed to load watch live video curation: {err}"))
        .unwrap_or_default();
    let manifest = state.satellite_manifest.as_ref();
    let manifest_updated_at = manifest.and_then(|m| m.updated_at());
    let options = live_loop_options()
        .into_iter()
        .map(|opt: LiveLoopOption| {
            let entry = manifest.and_then(|m| m.entry_for(&opt.key));
            let cdn_synced = entry.is_some();
            let synced_at = entry.as_ref().and_then(|(_, ts)| ts.clone());
            let resolved = resolve_live_option(&opt, manifest);
            let selected = channel_state
                .selection
                .is_selected(&opt.key, opt.default_enabled);
            AdminLiveOption {
                key: opt.key,
                group: opt.group,
                title: opt.title,
                satellite: opt.satellite,
                default_enabled: opt.default_enabled,
                selected,
                preview_url: resolved.url,
                cdn_synced,
                synced_at,
            }
        })
        .collect();
    (options, channel_state, manifest_updated_at)
}

pub async fn admin_watch_videos_page(
    State(state): State<Arc<AppState>>,
    Extension(csrf): Extension<AdminCsrf>,
    headers: HeaderMap,
) -> Html<String> {
    let (
        (highlight_options, highlight_state, missing_keys),
        (live_options, live_state, updated_at),
    ) = tokio::join!(load_highlights_context(&state), load_live_context(&state));

    let highlights = HighlightsSection {
        folder_url: state.loops.as_ref().map(|f| f.folder()),
        options: &highlight_options,
        state: &highlight_state,
        missing_keys: &missing_keys,
        saved: false,
        error: None,
    };
    let live = LiveSection {
        cdn_url: state.satellite_manifest.as_ref().map(|m| m.base_url()),
        manifest_updated_at: updated_at.as_deref(),
        options: &live_options,
        state: &live_state,
        saved: false,
        error: None,
    };
    render_admin_fragment(
        &headers,
        &state,
        &csrf,
        "Watch videos",
        crate::templates::layouts::admin::AdminNav::WatchVideos,
        watch_videos_page(&highlights, &live),
    )
}

pub async fn admin_watch_highlights_save(
    State(state): State<Arc<AppState>>,
    Form(form): Form<VideoCurationForm>,
) -> Response {
    let (highlight_options, highlight_state, missing_keys) = load_highlights_context(&state).await;
    if highlight_options.is_empty() {
        let section = HighlightsSection {
            folder_url: state.loops.as_ref().map(|f| f.folder()),
            options: &highlight_options,
            state: &highlight_state,
            missing_keys: &missing_keys,
            saved: false,
            error: Some(
                "No clips were listed from the media folder, so the existing selection was kept.",
            ),
        };
        return Html(highlights_form_response(&section).into_string()).into_response();
    }
    let known: BTreeSet<&str> = highlight_options
        .iter()
        .map(|opt| opt.key.as_str())
        .collect();
    let selected: BTreeSet<String> = form
        .items
        .into_iter()
        .filter(|key| {
            !key.is_empty() && key.len() <= MAX_ITEM_KEY_LEN && known.contains(key.as_str())
        })
        .collect();

    let save_err = state
        .watch_videos
        .save_curated(
            WatchVideoChannel::Highlights,
            selected,
            OffsetDateTime::now_utc(),
        )
        .await
        .err()
        .map(|err| {
            error!("Failed to save watch highlights curation: {err}");
            "Could not save highlights selection."
        });

    let (highlight_options, highlight_state, missing_keys) = load_highlights_context(&state).await;
    let section = HighlightsSection {
        folder_url: state.loops.as_ref().map(|f| f.folder()),
        options: &highlight_options,
        state: &highlight_state,
        missing_keys: &missing_keys,
        saved: save_err.is_none(),
        error: save_err,
    };
    Html(highlights_form_response(&section).into_string()).into_response()
}

pub async fn admin_watch_highlights_reset(State(state): State<Arc<AppState>>) -> Response {
    let save_err = state
        .watch_videos
        .reset_default(WatchVideoChannel::Highlights, OffsetDateTime::now_utc())
        .await
        .err()
        .map(|err| {
            error!("Failed to reset watch highlights curation: {err}");
            "Could not reset highlights selection."
        });

    let (highlight_options, highlight_state, missing_keys) = load_highlights_context(&state).await;
    let section = HighlightsSection {
        folder_url: state.loops.as_ref().map(|f| f.folder()),
        options: &highlight_options,
        state: &highlight_state,
        missing_keys: &missing_keys,
        saved: save_err.is_none(),
        error: save_err,
    };
    Html(highlights_form_response(&section).into_string()).into_response()
}

pub async fn admin_watch_live_save(
    State(state): State<Arc<AppState>>,
    Form(form): Form<VideoCurationForm>,
) -> Response {
    let known: BTreeSet<String> = live_loop_options().into_iter().map(|opt| opt.key).collect();
    let selected: BTreeSet<String> = form
        .items
        .into_iter()
        .filter(|key| known.contains(key))
        .collect();

    let save_err = state
        .watch_videos
        .save_curated(WatchVideoChannel::Live, selected, OffsetDateTime::now_utc())
        .await
        .err()
        .map(|err| {
            error!("Failed to save watch live video curation: {err}");
            "Could not save live satellite lineup."
        });

    let (live_options, live_state, updated_at) = load_live_context(&state).await;
    let section = LiveSection {
        cdn_url: state.satellite_manifest.as_ref().map(|m| m.base_url()),
        manifest_updated_at: updated_at.as_deref(),
        options: &live_options,
        state: &live_state,
        saved: save_err.is_none(),
        error: save_err,
    };
    Html(live_form_response(&section).into_string()).into_response()
}

pub async fn admin_watch_live_reset(State(state): State<Arc<AppState>>) -> Response {
    let save_err = state
        .watch_videos
        .reset_default(WatchVideoChannel::Live, OffsetDateTime::now_utc())
        .await
        .err()
        .map(|err| {
            error!("Failed to reset watch live video curation: {err}");
            "Could not reset live satellite lineup."
        });

    let (live_options, live_state, updated_at) = load_live_context(&state).await;
    let section = LiveSection {
        cdn_url: state.satellite_manifest.as_ref().map(|m| m.base_url()),
        manifest_updated_at: updated_at.as_deref(),
        options: &live_options,
        state: &live_state,
        saved: save_err.is_none(),
        error: save_err,
    };
    Html(live_form_response(&section).into_string()).into_response()
}
