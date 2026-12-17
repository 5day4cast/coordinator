//! Pure Watch party video curation types and helpers shared between server and templates.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use time::{format_description::well_known::Rfc3339, OffsetDateTime, UtcOffset};

pub const HIGHLIGHT_CREDIT: &str = "CSU/CIRA & NOAA";

/// The two Watch party satellite video channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WatchVideoChannel {
    /// Auto-updating NOAA GOES loops ("Orbit Today").
    Live,
    /// Manually curated clips from the media folder ("Satellite Classics").
    Highlights,
}

impl WatchVideoChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Highlights => "highlights",
        }
    }
}

/// Whether a channel uses its default lineup or an operator-curated subset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ChannelSelection {
    #[default]
    Default,
    Curated(BTreeSet<String>),
}

impl ChannelSelection {
    pub fn is_curated(&self) -> bool {
        matches!(self, Self::Curated(_))
    }

    pub fn is_selected(&self, key: &str, default_enabled: bool) -> bool {
        match self {
            Self::Default => default_enabled,
            Self::Curated(keys) => keys.contains(key),
        }
    }
}

/// Persisted configuration for one Watch party video channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelState {
    pub selection: ChannelSelection,
    pub updated_at: Option<String>,
}

/// What the Watch party's satellite channels play (`data-loops` and `/watch/loops`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WatchLoops {
    /// "Orbit Today".
    pub live: Vec<WatchLoopItem>,
    /// "Satellite Classics".
    pub highlights: Vec<WatchLoopItem>,
    /// "Satellite", by the region over the city it is tuned to.
    pub regions: BTreeMap<&'static str, Vec<WatchLoopItem>>,
}

/// One video entry sent to the Watch party page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchLoopItem {
    pub url: String,
    pub title: String,
    pub about: String,
}

/// One discovered highlight video from `ui_settings.loops`, with caption fields parsed from its
/// filename in the same format as `watch.js`'s `roomLoopCaption`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightOption {
    /// Decoded filename (stable across bucket origin/prefix changes).
    pub key: String,
    pub url: String,
    pub date: String,
    pub title: String,
    pub imagery: String,
    pub about: String,
}

/// Percent-decode a URL path segment as UTF-8, matching JavaScript's `decodeURIComponent`.
pub fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_iso_date_prefix(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 11
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b' '
}

/// Parse a highlight clip URL into its stable key and display caption.
pub fn parse_highlight_option(url: &str) -> HighlightOption {
    let raw_name = url.rsplit('/').next().unwrap_or(url);
    let key = percent_decode_utf8(raw_name);
    let stem = match key.rsplit_once('.') {
        Some((prefix, ext)) if !prefix.is_empty() && !ext.contains('/') => prefix,
        _ => key.as_str(),
    };
    let (date, description) = if is_iso_date_prefix(stem) {
        (stem[..10].to_owned(), &stem[11..])
    } else {
        (String::new(), stem)
    };
    let (title, imagery) = match description.split_once(" - ") {
        Some((t, img)) => (t.to_owned(), img.to_owned()),
        None => (description.to_owned(), String::new()),
    };
    let mut parts = Vec::with_capacity(3);
    if !date.is_empty() {
        parts.push(date.as_str());
    }
    if !imagery.is_empty() {
        parts.push(imagery.as_str());
    }
    parts.push(HIGHLIGHT_CREDIT);
    let about = parts.join(" · ");
    HighlightOption {
        key,
        url: url.to_owned(),
        date,
        title,
        imagery,
        about,
    }
}

pub fn format_utc_hhmm(rfc3339: &str) -> Option<String> {
    let dt = OffsetDateTime::parse(rfc3339, &Rfc3339)
        .ok()?
        .to_offset(UtcOffset::UTC);
    Some(format!("{:02}:{:02} UTC", dt.hour(), dt.minute()))
}
