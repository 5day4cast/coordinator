//! Shared Japanese visual-management (*Mieruka* / Andon) helpers for operator boards.
//!
//! Normal states stay quiet; abnormalities carry an explicit level (`Watch` or `Action`),
//! float ahead of routine data, and link directly to the affected record (*Gemba*).

use maud::{html, Markup};

/// Operational visual-cue severity.
///
/// Matches the invariant in `infra::admin_signals`: missing or stale readings are `Unknown`,
/// never silently rendered as `Ok`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AndonLevel {
    Ok,
    Unknown,
    Watch,
    Action,
}

impl AndonLevel {
    pub fn class(self) -> &'static str {
        match self {
            Self::Ok => "level-ok",
            Self::Unknown => "level-unknown",
            Self::Watch => "level-watch",
            Self::Action => "level-action",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Unknown => "Unknown",
            Self::Watch => "Watch",
            Self::Action => "Action",
        }
    }
}

/// One top-level lamp in an Andon strip.
#[derive(Clone, Debug)]
pub struct AndonLamp {
    pub title: String,
    pub level: AndonLevel,
    pub status_text: Option<String>,
    pub value: String,
    pub detail: String,
    pub target: Option<String>,
    pub link: Option<(String, String)>,
}

/// Render an inline status chip (`OK`, `Watch`, `Action`, `Unknown`).
pub fn status_chip(level: AndonLevel, label: Option<&str>) -> Markup {
    html! {
        span class=(format!("andon-chip {}", level.class())) {
            (label.unwrap_or(level.label()))
        }
    }
}

/// Render a 3-second-scan horizontal strip of Andon lamps.
pub fn andon_strip(aria_label: &str, lamps: &[AndonLamp]) -> Markup {
    html! {
        section.andon-strip aria-label=(aria_label) {
            @for lamp in lamps {
                article class=(format!("andon-lamp {}", lamp.level.class())) {
                    div.andon-lamp-head {
                        span.andon-lamp-title { (lamp.title) }
                        (status_chip(lamp.level, lamp.status_text.as_deref()))
                    }
                    div.andon-lamp-value { (lamp.value) }
                    @if !lamp.detail.is_empty() {
                        p.note { (lamp.detail) }
                    }
                    @if let Some(target) = &lamp.target {
                        p.andon-lamp-target { "Standard: " (target) }
                    }
                    @if let Some((label, href)) = &lamp.link {
                        a.andon-lamp-link href=(href) { (label) " →" }
                    }
                }
            }
        }
    }
}

/// One station along an assembly-line flow or Kanban pipeline.
#[derive(Clone, Debug)]
pub struct FlowStage {
    pub label: String,
    pub count: String,
    pub meta: String,
    pub level: AndonLevel,
    pub exit_note: Option<(AndonLevel, String)>,
}

/// Render a left-to-right assembly line with arrows and side-exit defect notes.
pub fn flow_line(aria_label: &str, stages: &[FlowStage]) -> Markup {
    html! {
        div.flow-line role="list" aria-label=(aria_label) {
            @for (index, stage) in stages.iter().enumerate() {
                @if index > 0 {
                    span.flow-arrow aria-hidden="true" { "→" }
                }
                article class=(format!("flow-stage {}", stage.level.class())) role="listitem" {
                    span.flow-stage-label { (stage.label) }
                    strong.flow-stage-count { (stage.count) }
                    @if !stage.meta.is_empty() {
                        span.flow-stage-meta { (stage.meta) }
                    }
                    @if let Some((exit_level, note)) = &stage.exit_note {
                        span class=(format!("flow-exit {}", exit_level.class())) { (note) }
                    }
                }
            }
        }
    }
}

/// One segment of a 100% stacked proportional meter bar.
#[derive(Clone, Debug)]
pub struct BarSegment<'a> {
    pub class: &'a str,
    pub pct: f64,
    pub title: String,
}

/// Render a pure-CSS stacked proportional bar (zero JS, accessible label).
pub fn segmented_bar(aria_label: &str, segments: &[BarSegment<'_>]) -> Markup {
    html! {
        div.meter-track role="img" aria-label=(aria_label) {
            @for seg in segments {
                @let clamped = seg.pct.clamp(0.0, 100.0);
                @if clamped > 0.0 {
                    span class=(format!("meter-seg {}", seg.class))
                        style=(format!("width:{clamped:.1}%"))
                        title=(seg.title) {}
                }
            }
        }
    }
}

/// Render an inline Pareto count + proportional fill bar.
pub fn pareto_bar(count: u64, share_pct: f64, level: AndonLevel) -> Markup {
    let clamped = share_pct.clamp(0.0, 100.0);
    html! {
        div.pareto-cell {
            span { (count) " (" (format!("{clamped:.0}%")) ")" }
            div.pareto-track aria-hidden="true" {
                div class=(format!("pareto-fill {}", level.class()))
                    style=(format!("width:{clamped:.1}%")) {}
            }
        }
    }
}

/// Compact human duration from whole seconds (`42s`, `4m 12s`, `2h 15m`, `3d 4h`).
pub fn duration_secs(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        3600..=86_399 => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3600),
    }
}

/// Format a percentage cleanly (`94.2%`, or `–` when denominator is zero).
pub fn pct_text(part: u64, whole: u64) -> String {
    if whole == 0 {
        "–".to_owned()
    } else {
        format!("{:.1}%", (part as f64 / whole as f64) * 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css_check::{contrast, rgba, rule, value};

    const WORKSPACE_CSS: &str = include_str!("workspace.css");
    const ANDON_CSS: &str = include_str!("andon.css");

    #[test]
    fn andon_status_colors_meet_wcag_aa_in_light_and_dark_themes() {
        let light_shell = rule(WORKSPACE_CSS, ".admin-shell");
        let light_panel = rgba("#ffffff").0;
        let light_andon = rule(ANDON_CSS, ".admin-shell");
        for (fg_var, bg_var) in [
            ("--ok", "--ok-bg"),
            ("--warn", "--warn-bg"),
            ("--alert", "--alert-bg"),
            ("--unknown", "--unknown-bg"),
        ] {
            let fg = rgba(value(light_andon, fg_var)).0;
            let bg = rgba(value(light_andon, bg_var)).0;
            assert!(
                contrast(fg, light_panel) >= 4.5,
                "light {fg_var} on panel contrast too low"
            );
            assert!(
                contrast(fg, bg) >= 4.5,
                "light {fg_var} on {bg_var} contrast too low"
            );
        }
        let _ = light_shell;

        let dark_shell = rule(WORKSPACE_CSS, r#":root[data-theme="dark"] .admin-shell"#);
        let dark_panel = rgba(value(dark_shell, "--panel")).0;
        let dark_andon = rule(ANDON_CSS, r#":root[data-theme="dark"] .admin-shell"#);
        for (fg_var, bg_var) in [
            ("--ok", "--ok-bg"),
            ("--warn", "--warn-bg"),
            ("--alert", "--alert-bg"),
            ("--unknown", "--unknown-bg"),
        ] {
            let fg = rgba(value(dark_andon, fg_var)).0;
            let bg = rgba(value(dark_andon, bg_var)).0;
            assert!(
                contrast(fg, dark_panel) >= 4.5,
                "dark {fg_var} on panel contrast too low: {:.2}",
                contrast(fg, dark_panel)
            );
            assert!(
                contrast(fg, bg) >= 4.5,
                "dark {fg_var} on {bg_var} contrast too low: {:.2}",
                contrast(fg, bg)
            );
        }
    }

    #[test]
    fn admin_focus_danger_secondary_and_muted_tokens_meet_wcag_aa() {
        let styles = include_str!("../static/styles.css");
        let light_root = rule(styles, r#"[data-theme="light"]"#);
        let light_muted = rgba(value(light_root, "--app-text-muted")).0;
        assert!(contrast(light_muted, rgba("#ffffff").0) >= 4.5);
        assert!(contrast(light_muted, rgba("#fafafa").0) >= 4.5);

        let light_shell = rule(WORKSPACE_CSS, ".admin-shell");
        let light_panel = rgba("#ffffff").0;
        let light_ink = rgba(value(light_shell, "--ink")).0;
        let light_accent = rgba(value(light_shell, "--accent")).0;
        let light_accent_ink = rgba(value(light_shell, "--accent-ink")).0;
        let light_focus = rgba(value(light_shell, "--focus")).0;
        let light_danger = rgba(value(light_shell, "--danger")).0;
        let light_danger_ink = rgba(value(light_shell, "--danger-ink")).0;
        assert!(contrast(light_ink, light_panel) >= 4.5);
        assert!(contrast(light_accent_ink, light_accent) >= 4.5);
        assert!(contrast(light_focus, light_panel) >= 4.5);
        assert!(contrast(light_danger_ink, light_danger) >= 4.5);

        let dark_shell = rule(WORKSPACE_CSS, r#":root[data-theme="dark"] .admin-shell"#);
        let dark_panel = rgba(value(dark_shell, "--panel")).0;
        let dark_ink = rgba(value(dark_shell, "--ink")).0;
        let dark_accent = rgba(value(dark_shell, "--accent")).0;
        let dark_accent_ink = rgba(value(dark_shell, "--accent-ink")).0;
        let dark_focus = rgba(value(dark_shell, "--focus")).0;
        let dark_danger = rgba(value(dark_shell, "--danger")).0;
        let dark_danger_ink = rgba(value(dark_shell, "--danger-ink")).0;
        assert!(contrast(dark_ink, dark_panel) >= 4.5);
        assert!(contrast(dark_accent_ink, dark_accent) >= 4.5);
        assert!(contrast(dark_focus, dark_panel) >= 4.5);
        assert!(contrast(dark_danger_ink, dark_danger) >= 4.5);

        // Regression guard: dark-mode secondary buttons must never inherit dark accent-ink.
        assert!(
            !WORKSPACE_CSS.contains(r#":root[data-theme="dark"] .admin-workspace button {"#),
            "dark button text must use --accent-ink so secondary buttons keep --ink"
        );
        let secondary = rule(WORKSPACE_CSS, ".admin-workspace button.video-secondary");
        assert_eq!(value(secondary, "color"), "var(--ink)");
    }

    #[test]
    fn strip_and_flow_render_without_inline_handlers() {
        let strip = andon_strip(
            "Test strip",
            &[AndonLamp {
                title: "Refunds".into(),
                level: AndonLevel::Action,
                status_text: None,
                value: "2 stuck".into(),
                detail: "Needs review".into(),
                target: Some("0 stuck".into()),
                link: Some(("Inspect".into(), "/admin/payments".into())),
            }],
        )
        .into_string();
        assert!(strip.contains("level-action"));
        assert!(strip.contains("Standard: 0 stuck"));
        assert!(!strip.contains("onclick"));
        assert!(!strip.contains("<script"));

        assert_eq!(duration_secs(45), "45s");
        assert_eq!(duration_secs(125), "2m 05s");
        assert_eq!(duration_secs(3720), "1h 02m");
        assert_eq!(duration_secs(90_000), "1d 1h");
        assert_eq!(pct_text(3, 4), "75.0%");
        assert_eq!(pct_text(0, 0), "–");
    }
}
