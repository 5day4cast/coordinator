//! The operator's Watch videos page: curates which NOAA GOES loops play on
//! "Orbit Today" and which uploaded clips play on "Satellite Classics".

use maud::{html, Markup};

use coordinator_core::watch_videos::{format_utc_hhmm, ChannelState, HighlightOption};

/// One live NOAA GOES loop row on the admin Watch videos page.
#[derive(Clone, Debug)]
pub struct AdminLiveOption {
    pub key: String,
    pub group: &'static str,
    pub title: String,
    pub satellite: &'static str,
    pub default_enabled: bool,
    pub selected: bool,
    pub preview_url: String,
    pub cdn_synced: bool,
    pub synced_at: Option<String>,
}

/// View model for the Highlights curation section.
pub struct HighlightsSection<'a> {
    pub folder_url: Option<&'a str>,
    pub options: &'a [HighlightOption],
    pub state: &'a ChannelState,
    pub missing_keys: &'a [String],
    pub saved: bool,
    pub error: Option<&'a str>,
}

/// View model for the "Orbit Today" curation section.
pub struct LiveSection<'a> {
    pub cdn_url: Option<&'a str>,
    pub manifest_updated_at: Option<&'a str>,
    pub options: &'a [AdminLiveOption],
    pub state: &'a ChannelState,
    pub saved: bool,
    pub error: Option<&'a str>,
}

pub fn watch_videos_page(highlights: &HighlightsSection<'_>, live: &LiveSection<'_>) -> Markup {
    html! {
        main.admin-workspace {
            p.eyebrow { "Watch" }
            h1 { "Watch videos" }
            p.note {
                "The Watch page offers two satellite video channels: "
                strong { "Orbit Today" }
                " plays NOAA GOES loops of the last 4 to 8 hours that keep updating, and "
                strong { "Satellite Classics" }
                " plays curated clips from the media folder."
            }

            section.video-summary-grid aria-label="Channel status" {
                (live_summary_card(live, false))
                (highlights_summary_card(highlights, false))
            }

            (highlights_form(highlights))
            (live_form(live))
        }
    }
}

pub fn live_summary_card(live: &LiveSection<'_>, oob: bool) -> Markup {
    let live_selected = live.options.iter().filter(|opt| opt.selected).count();
    let live_cdn = live.options.iter().filter(|opt| opt.cdn_synced).count();
    html! {
        article id="watch-live-summary" class="wallet-card" hx-swap-oob=[oob.then_some("true")] {
            p.eyebrow { "Recent weather" }
            h2 { "Orbit Today" }
            dl.signal-values {
                div {
                    dt { "Lineup" }
                    dd {
                        @if live.state.selection.is_curated() {
                            "Custom (" (live_selected) " of " (live.options.len()) ")"
                        } @else {
                            "Default (" (live_selected) " of " (live.options.len()) ")"
                        }
                    }
                }
                div {
                    dt { "CDN mirror" }
                    dd {
                        @match live.cdn_url {
                            Some(url) => {
                                code { (url) }
                                " (" (live_cdn) "/" (live.options.len()) " synced)"
                            }
                            None => "Not configured (local fallback)"
                        }
                    }
                }
                @if let Some(ts) = live.manifest_updated_at {
                    div {
                        dt { "Last CDN sync" }
                        dd { (ts) }
                    }
                }
            }
        }
    }
}

pub fn highlights_summary_card(highlights: &HighlightsSection<'_>, oob: bool) -> Markup {
    let highlight_selected = highlights
        .options
        .iter()
        .filter(|opt| highlights.state.selection.is_selected(&opt.key, true))
        .count();
    html! {
        article id="watch-highlights-summary" class="wallet-card" hx-swap-oob=[oob.then_some("true")] {
            p.eyebrow { "Curated clips" }
            h2 { "Satellite Classics" }
            dl.signal-values {
                div {
                    dt { "Lineup" }
                    dd {
                        @if highlights.state.selection.is_curated() {
                            "Curated (" (highlight_selected) " of " (highlights.options.len()) ")"
                        } @else {
                            "All in folder (" (highlights.options.len()) ")"
                        }
                    }
                }
                div {
                    dt { "Media folder" }
                    dd {
                        @match highlights.folder_url {
                            Some(url) => code { (url) },
                            None => "Not configured ([ui_settings.loops])"
                        }
                    }
                }
                @if let Some(ts) = &highlights.state.updated_at {
                    div {
                        dt { "Last saved" }
                        dd { (ts) }
                    }
                }
            }
        }
    }
}

pub fn highlights_form_response(section: &HighlightsSection<'_>) -> Markup {
    html! {
        (highlights_form(section))
        (highlights_summary_card(section, true))
    }
}

pub fn live_form_response(section: &LiveSection<'_>) -> Markup {
    html! {
        (live_form(section))
        (live_summary_card(section, true))
    }
}

pub fn highlights_form(section: &HighlightsSection<'_>) -> Markup {
    let selected_count = section
        .options
        .iter()
        .filter(|opt| section.state.selection.is_selected(&opt.key, true))
        .count();
    let total = section.options.len();

    html! {
        form id="watch-highlights-form" class="video-curation-section"
             hx-post="/admin/watch-videos/highlights" hx-target="this" hx-swap="outerHTML"
             data-video-curation="highlights" {
            div.video-section-head {
                div {
                    h2 { "Satellite Classics channel" }
                    p.note {
                        @if section.state.selection.is_curated() {
                            "Curated selection active: "
                            strong data-selected-count { (selected_count) }
                            " of " (total) " clips play on the Satellite Classics channel."
                        } @else {
                            "Automatic mode: all " (total) " clips in the folder play ("
                            strong data-selected-count { (selected_count) }
                            " checked). Save a selection to curate specific clips."
                        }
                    }
                }
                div.video-save-actions {
                    @if section.folder_url.is_some() && !section.options.is_empty() {
                        button type="submit" { "Save curated clips" }
                    }
                    @if section.state.selection.is_curated() {
                        button type="button" class="button-danger"
                               hx-post="/admin/watch-videos/highlights/reset"
                               hx-target="#watch-highlights-form" hx-swap="outerHTML"
                               hx-confirm="Reset Satellite Classics to play all clips in the folder? Your curated selection will be cleared." {
                            "Use all clips in folder"
                        }
                    }
                    @if section.saved {
                        span class="video-saved" role="status" { "Saved." }
                    }
                }
            }

            @if let Some(error) = section.error {
                p.notice role="alert" { (error) }
            }

            @if !section.missing_keys.is_empty() {
                p.notice {
                    "Previously selected clips no longer present in the folder ("
                    (section.missing_keys.len()) "): "
                    @for (idx, key) in section.missing_keys.iter().enumerate() {
                        @if idx > 0 { ", " }
                        code { (key) }
                    }
                    ". Saving updates the list to the clips checked below."
                }
            }

            @if section.folder_url.is_none() {
                p.notice {
                    "No Satellite Classics folder is configured. Set " code { "[ui_settings.loops].url" }
                    " to a public S3 folder of MP4/WebM clips."
                }
            } @else if section.options.is_empty() {
                p.notice {
                    "No MP4 or WebM clips were listed from "
                    code { (section.folder_url.unwrap_or_default()) }
                    " yet. Reload in a moment if the server just started."
                }
            } @else {
                div.video-curation-bar {
                    label.video-filter-label {
                        span.is-sr-only { "Filter clips" }
                        input type="search" data-video-filter
                              placeholder="Filter by title, date, or imagery…" autocomplete="off";
                    }
                    div.video-bulk-actions {
                        button type="button" class="video-secondary" data-select-visible { "Select visible" }
                        button type="button" class="video-secondary" data-clear-visible { "Clear visible" }
                    }
                }
                div.scroll {
                    table.ops-table.video-table {
                        thead {
                            tr {
                                th { "On" }
                                th { "Date" }
                                th { "Clip" }
                                th { "Preview" }
                            }
                        }
                        tbody {
                            @for clip in section.options {
                                @let checked = section.state.selection.is_selected(&clip.key, true);
                                @let search = format!("{} {} {} {}", clip.date, clip.title, clip.imagery, clip.key).to_lowercase();
                                tr data-video-row data-search=(search) {
                                    td {
                                        input type="checkbox" name="items" value=(clip.key)
                                              aria-label=(clip.title) checked[checked];
                                    }
                                    td.video-date { (clip.date) }
                                    td {
                                        strong { (clip.title) }
                                        @if !clip.imagery.is_empty() {
                                            div.note { (clip.imagery) }
                                        }
                                    }
                                    td {
                                        details.video-preview data-video-src=(clip.url) {
                                            summary { "Preview" }
                                            div.video-preview-slot {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn live_form(section: &LiveSection<'_>) -> Markup {
    let selected_count = section.options.iter().filter(|opt| opt.selected).count();
    let total = section.options.len();
    let wide: Vec<&AdminLiveOption> = section
        .options
        .iter()
        .filter(|opt| opt.group == "Wide & Continental")
        .collect();
    let regional: Vec<&AdminLiveOption> = section
        .options
        .iter()
        .filter(|opt| opt.group != "Wide & Continental")
        .collect();

    html! {
        form id="watch-live-form" class="video-curation-section"
             hx-post="/admin/watch-videos/live" hx-target="this" hx-swap="outerHTML"
             data-video-curation="live" {
            div.video-section-head {
                div {
                    h2 { "Orbit Today channel (NOAA GOES)" }
                    p.note {
                        @if section.state.selection.is_curated() {
                            "Custom lineup active: "
                            strong data-selected-count { (selected_count) }
                            " of " (total) " NOAA loops play and keep updating."
                        } @else {
                            "Default lineup active: "
                            strong data-selected-count { (selected_count) }
                            " of " (total) " NOAA loops (wide views + regional GeoColor and Lightning)."
                        }
                    }
                }
                div.video-save-actions {
                    button type="submit" { "Save custom lineup" }
                    @if section.state.selection.is_curated() {
                        button type="button" class="button-danger"
                               hx-post="/admin/watch-videos/live/reset"
                               hx-target="#watch-live-form" hx-swap="outerHTML"
                               hx-confirm="Reset Orbit Today to the default NOAA lineup? Your custom lineup will be cleared." {
                            "Reset to default lineup"
                        }
                    }
                    @if section.saved {
                        span class="video-saved" role="status" { "Saved." }
                    }
                }
            }

            @if let Some(error) = section.error {
                p.notice role="alert" { (error) }
            }

            div.video-curation-bar {
                label.video-filter-label {
                    span.is-sr-only { "Filter loops" }
                    input type="search" data-video-filter
                          placeholder="Filter by region, view, sector code, or satellite…" autocomplete="off";
                }
                div.video-bulk-actions {
                    button type="button" class="video-secondary" data-select-visible { "Select visible" }
                    button type="button" class="video-secondary" data-select-defaults { "Select defaults" }
                    button type="button" class="video-secondary" data-clear-visible { "Clear visible" }
                }
            }

            (live_group_table("Wide & Continental", &wide))
            (live_group_table("Regional Sectors", &regional))
        }
    }
}

fn live_group_table(heading: &str, rows: &[&AdminLiveOption]) -> Markup {
    html! {
        h3.video-group-head { (heading) " (" (rows.len()) ")" }
        div.scroll {
            table.ops-table.video-table {
                thead {
                    tr {
                        th { "On" }
                        th { "Loop" }
                        th { "Satellite" }
                        th { "Source" }
                        th { "Preview" }
                    }
                }
                tbody {
                    @for opt in rows {
                        @let search = format!("{} {} {} {}", opt.title, opt.key, opt.satellite, opt.group).to_lowercase();
                        tr data-video-row data-search=(search) {
                            td {
                                input type="checkbox" name="items" value=(opt.key)
                                      data-default=(if opt.default_enabled { "true" } else { "false" })
                                      aria-label=(opt.title) checked[opt.selected];
                            }
                            td {
                                strong { (opt.title) }
                                " "
                                code { (opt.key) }
                                @if opt.default_enabled {
                                    " " span.video-badge { "default" }
                                }
                            }
                            td { (opt.satellite) }
                            td {
                                @if opt.cdn_synced {
                                    span.signal-ok { "R2 CDN" }
                                    @if let Some(hhmm) = opt.synced_at.as_deref().and_then(format_utc_hhmm) {
                                        " " span.note { (hhmm) }
                                    }
                                } @else {
                                    span.note { "Local fallback" }
                                }
                            }
                            td {
                                details.video-preview data-video-src=(opt.preview_url) {
                                    summary { "Preview" }
                                    div.video-preview-slot {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use coordinator_core::watch_videos::{parse_highlight_option, ChannelSelection};

    #[test]
    fn renders_both_channels_and_escapes_clip_metadata() {
        let clip = parse_highlight_option(
            "https://media.example/Satellite%20loops/2019-06-24%20Raikoke%20%3Cscript%3E%20-%20GOES-17.mp4",
        );
        let highlights = HighlightsSection {
            folder_url: Some("https://media.example/Satellite loops"),
            options: &[clip],
            state: &ChannelState {
                selection: ChannelSelection::Curated(BTreeSet::from([
                    "2019-06-24 Raikoke <script> - GOES-17.mp4".to_owned(),
                ])),
                updated_at: Some("2026-12-10T16:00:00Z".to_owned()),
            },
            missing_keys: &[],
            saved: true,
            error: None,
        };
        let live_opt = AdminLiveOption {
            key: "conus/geocolor".to_owned(),
            group: "Wide & Continental",
            title: "Continental US — GeoColor".to_owned(),
            satellite: "GOES-19",
            default_enabled: true,
            selected: true,
            preview_url: "https://satellite.5day4cast.com/v/conus-geocolor/abc.mp4".to_owned(),
            cdn_synced: true,
            synced_at: Some("2026-12-10T15:54:00Z".to_owned()),
        };
        let live = LiveSection {
            cdn_url: Some("https://satellite.5day4cast.com"),
            manifest_updated_at: Some("2026-12-10T15:54:00Z"),
            options: &[live_opt],
            state: &ChannelState::default(),
            saved: false,
            error: None,
        };
        let html = watch_videos_page(&highlights, &live).into_string();
        assert!(html.contains("Watch videos"));
        assert!(html.contains("Orbit Today"));
        assert!(html.contains("Satellite Classics channel"));
        assert!(html.contains("Saved."));
        assert!(html.contains("R2 CDN"));
        assert!(html.contains("15:54 UTC"));
        assert!(html.contains("Use all clips in folder"));
        assert!(!html.contains("<script>"));
    }
}
