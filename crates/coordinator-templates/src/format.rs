//! Formatting shared by the public pages: amounts, times, durations and IDs.

use maud::{html, Markup};
use time::{format_description::well_known::Rfc3339, macros::format_description, OffsetDateTime};

use coordinator_core::leaderboard::{Metric, Rule};
use coordinator_core::oracle::ValueOptions;

/// `18000` → `18,000`.
pub fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `18000` → `18,000 sats`.
pub fn sats(value: u64) -> String {
    format!("{} sats", thousands(value))
}

/// A duration in words, to the minute: `3 days`, `2 h 13 min`, `45 min`.
pub fn duration(duration: time::Duration) -> String {
    let minutes = duration.whole_minutes().max(0);
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => "under a minute".to_owned(),
        (0, 0, m) => format!("{m} min"),
        (0, h, 0) => format!("{h} h"),
        (0, h, m) => format!("{h} h {m} min"),
        (1, 0, _) => "1 day".to_owned(),
        (1, h, _) => format!("1 day {h} h"),
        (d, _, _) => format!("{d} days"),
    }
}

/// A countdown to the second, as the WeatherStar showed the time: `04:59:12`, or `1d 04:59:12`
/// a day or more out. `shared/page.js` keeps it running (`clockText`).
pub fn clock(duration: time::Duration) -> String {
    let seconds = duration.whole_seconds().max(0);
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let time = format!("{:02}:{:02}:{:02}", rest / 3600, rest / 60 % 60, rest % 60);
    if days > 0 {
        format!("{days}d {time}")
    } else {
        time
    }
}

/// The observation duration, without implying when the final result will arrive.
pub fn competition_duration(start: OffsetDateTime, end: OffsetDateTime) -> String {
    let length = end - start;
    if length.whole_hours() > 0 && length.whole_minutes() % 60 == 0 {
        let hours = length.whole_hours();
        format!("{hours} {}", if hours == 1 { "hour" } else { "hours" })
    } else {
        duration(length)
    }
}

/// How a `<time>` element is shown once the browser converts it to local time.
#[derive(Clone, Copy)]
pub enum TimeStyle {
    /// `Sun, 1:00 PM`, with the full date available in the title.
    Weekday,
    /// `Sep 24, 11:44 AM`
    DateTime,
    /// `11:54 AM`, for the end of a window that starts the same day.
    Time,
}

/// A UTC time the browser rewrites in the reader's time zone (`localizeTimes`
/// in shared/page.js).
pub fn time(at: OffsetDateTime, style: TimeStyle) -> Markup {
    local_time(at, style, false, None)
}

/// A [`time`] that also names the reader's time zone once localized: `Sep 30, 10:02 PM EDT`.
/// Said once per time or window, so a reader knows the times are their own.
pub fn zoned_time(at: OffsetDateTime, style: TimeStyle) -> Markup {
    local_time(at, style, true, None)
}

/// `since`, for a [`TimeStyle::Time`] ending a window, is the window's start: the browser
/// adds the date when the end falls on a later day in the reader's zone than the start.
fn local_time(
    at: OffsetDateTime,
    style: TimeStyle,
    zoned: bool,
    since: Option<OffsetDateTime>,
) -> Markup {
    let utc = at.to_offset(time::UtcOffset::UTC);
    let fallback = match style {
        TimeStyle::Weekday => utc.format(format_description!(
            "[weekday repr:short], [hour]:[minute] UTC"
        )),
        TimeStyle::DateTime => utc.format(format_description!(
            "[month repr:short] [day padding:none], [hour]:[minute] UTC"
        )),
        TimeStyle::Time => utc.format(format_description!("[hour]:[minute] UTC")),
    }
    .unwrap_or_default();
    let style = match style {
        TimeStyle::Weekday => "weekday",
        TimeStyle::DateTime => "datetime",
        TimeStyle::Time => "time",
    };
    let since = since.and_then(|since| since.to_offset(time::UtcOffset::UTC).format(&Rfc3339).ok());
    html! {
        time datetime=(utc.format(&Rfc3339).unwrap_or_default()) data-local=(style)
            data-since=[since] data-zone[zoned] { (fallback) }
    }
}

/// How a metric is named and its values shown. The metric itself is the
/// domain's (`domain::leaderboard::Metric`), as the oracle scores it.
pub trait MetricText {
    fn label(self) -> &'static str;
    /// A value in the metric's unit, as the oracle reads it.
    fn value(self, value: f64) -> String;
    /// A Par range in the metric's unit, short enough for a pick button: `67.4–70.2°F`,
    /// `7.5–9.5 kt`.
    fn range(self, low: f64, high: f64) -> String;
    /// One end of a Par range, to the tenth: `67.4°F`.
    fn bound(self, value: f64) -> String;
    /// A value as forecast panels show it, in pixel numerals: `77°`, `7 kt`.
    fn short_value(self, value: f64) -> String;
    /// The unit after a pick's bound: `°` or ` kt`.
    fn short_unit(self) -> &'static str;
    /// The class colouring its values: one colour for highs, one for lows, one for wind,
    /// wherever they show.
    fn color(self) -> &'static str;
    /// A value's tooltip: wind in miles per hour too.
    fn hint(self, value: f64) -> Option<String>;
}

fn phase_label(value: f64) -> &'static str {
    match ValueOptions::from_phase_code(value) {
        Some(ValueOptions::Dry) => "Dry",
        Some(ValueOptions::Rain) => "Rain",
        Some(ValueOptions::Mix) => "Wintry mix",
        Some(ValueOptions::Snow) => "Snow",
        _ => "—",
    }
}

impl MetricText for Metric {
    fn label(self) -> &'static str {
        match self {
            Metric::TempHigh => "High",
            Metric::TempLow => "Low",
            Metric::WindSpeed => "Peak wind",
            Metric::PrecipAmt => "Total precip",
            Metric::RainAmt => "Rain",
            Metric::MixAmt => "Wintry mix",
            Metric::SnowAmt => "Snowfall",
            Metric::PrecipPhase => "Precip type",
        }
    }

    fn value(self, value: f64) -> String {
        match self {
            Metric::TempHigh | Metric::TempLow => format!("{:.0}°F", value.round()),
            Metric::WindSpeed if value.fract() == 0.0 => format!("{value:.0} knots"),
            Metric::WindSpeed => format!("{value:.1} knots"),
            Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt => format!("{value:.2}\""),
            Metric::SnowAmt => format!("{value:.1}\""),
            Metric::PrecipPhase => phase_label(value).to_owned(),
        }
    }

    fn range(self, low: f64, high: f64) -> String {
        match self {
            Metric::TempHigh | Metric::TempLow => format!("{low:.1}–{high:.1}°F"),
            Metric::WindSpeed => format!("{low:.1}–{high:.1} kt"),
            Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt => {
                format!("{:.2}–{:.2}\"", low.max(0.0), high.max(0.0))
            }
            Metric::SnowAmt => format!("{:.1}–{:.1}\"", low.max(0.0), high.max(0.0)),
            Metric::PrecipPhase => phase_label(low).to_owned(),
        }
    }

    fn bound(self, value: f64) -> String {
        match self {
            Metric::TempHigh | Metric::TempLow => format!("{value:.1}°F"),
            Metric::WindSpeed => format!("{value:.1} kt"),
            Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt => {
                format!("{:.2}\"", value.max(0.0))
            }
            Metric::SnowAmt => format!("{:.1}\"", value.max(0.0)),
            Metric::PrecipPhase => phase_label(value).to_owned(),
        }
    }

    fn short_value(self, value: f64) -> String {
        match self {
            Metric::TempHigh | Metric::TempLow => format!("{:.0}°", value.round()),
            Metric::WindSpeed => format!("{:.0} kt", value.round()),
            Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt => format!("{value:.2}\""),
            Metric::SnowAmt => format!("{value:.1}\""),
            Metric::PrecipPhase => phase_label(value).to_owned(),
        }
    }

    fn short_unit(self) -> &'static str {
        match self {
            Metric::TempHigh | Metric::TempLow => "°",
            Metric::WindSpeed => " kt",
            Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt | Metric::SnowAmt => "\"",
            Metric::PrecipPhase => "",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Metric::TempHigh => "metric-high",
            Metric::TempLow => "metric-low",
            Metric::WindSpeed => "metric-wind",
            Metric::PrecipAmt | Metric::RainAmt => "metric-rain",
            Metric::MixAmt | Metric::PrecipPhase => "metric-mix",
            Metric::SnowAmt => "metric-snow",
        }
    }

    fn hint(self, value: f64) -> Option<String> {
        match self {
            Metric::WindSpeed => Some(mph(value)),
            Metric::PrecipAmt | Metric::RainAmt | Metric::MixAmt => {
                Some(format!("≈ {:.1} mm", value * 25.4))
            }
            Metric::SnowAmt => Some(format!("≈ {:.1} cm", value * 2.54)),
            Metric::TempHigh | Metric::TempLow | Metric::PrecipPhase => None,
        }
    }
}

/// The chosen threshold or inclusive range, shared by the form and saved picks.
/// Unknown forecasts or rules must not imply a scoring threshold.
pub fn pick_target(
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
    pick: &ValueOptions,
) -> String {
    if pick.is_categorical() {
        return pick_word(pick, rule).to_owned();
    }
    let (Some(forecast), Some(rule)) = (forecast, rule) else {
        return match pick {
            ValueOptions::Under => "Under —",
            ValueOptions::Par => "—",
            ValueOptions::Over => "Over —",
            ValueOptions::Dry => "Dry",
            ValueOptions::Rain => "Rain",
            ValueOptions::Mix => "Wintry mix",
            ValueOptions::Snow => "Snow",
        }
        .to_owned();
    };
    match (rule, pick) {
        (Rule::Line { lower, .. }, ValueOptions::Under) => {
            format!("Under {}", metric.bound(forecast + lower))
        }
        (Rule::Line { lower, upper }, ValueOptions::Par) => {
            metric.range(forecast + lower, forecast + upper)
        }
        (Rule::Line { upper, .. }, ValueOptions::Over) => {
            format!("Over {}", metric.bound(forecast + upper))
        }
        (Rule::Fixed, ValueOptions::Under) => match metric.par_rule() {
            coordinator_core::leaderboard::progress::ParRule::Within(tol) => {
                format!("Under {}", metric.bound((forecast - tol).max(0.0)))
            }
            _ => format!("Under {}", metric.value(forecast)),
        },
        (Rule::Fixed, ValueOptions::Par) => match metric.par_rule() {
            coordinator_core::leaderboard::progress::ParRule::Within(tol) => {
                metric.range((forecast - tol).max(0.0), forecast + tol)
            }
            _ => metric.value(forecast),
        },
        (Rule::Fixed, ValueOptions::Over) => match metric.par_rule() {
            coordinator_core::leaderboard::progress::ParRule::Within(tol) => {
                format!("Over {}", metric.bound(forecast + tol))
            }
            _ => format!("Over {}", metric.value(forecast)),
        },
        (_, ValueOptions::Dry) => "Dry".to_owned(),
        (_, ValueOptions::Rain) => "Rain".to_owned(),
        (_, ValueOptions::Mix) => "Wintry mix".to_owned(),
        (_, ValueOptions::Snow) => "Snow".to_owned(),
    }
}

/// Which side of the forecast a pick takes, as its button says it. Under fixed rules the
/// middle pick is the forecast itself.
pub fn pick_word(pick: &ValueOptions, rule: Option<Rule>) -> &'static str {
    match (pick, rule) {
        (ValueOptions::Under, _) => "Under",
        (ValueOptions::Par, Some(Rule::Fixed)) => "Exactly",
        (ValueOptions::Par, _) => "In range",
        (ValueOptions::Over, _) => "Over",
        (ValueOptions::Dry, _) => "Dry",
        (ValueOptions::Rain, _) => "Rain",
        (ValueOptions::Mix, _) => "Wintry mix",
        (ValueOptions::Snow, _) => "Snow",
    }
}

/// A Streak pick's side as its button says it: the warm side wins in range or above, the cool
/// side in range or below.
pub fn streak_word(metric: Metric, warm: bool) -> &'static str {
    match (metric, warm) {
        (Metric::WindSpeed, true) => "Windier",
        (Metric::WindSpeed, false) => "Calmer",
        (Metric::TempHigh | Metric::TempLow, true) => "Warmer",
        (Metric::TempHigh | Metric::TempLow, false) => "Cooler",
        (_, true) => "More",
        (_, false) => "Less",
    }
}

/// What a Streak side needs, against today's forecast: `45.4°F or more`. Without a forecast,
/// against the one it will be judged on: `no more than 2.3°F under the forecast`. `None` until
/// the round's line is known.
pub fn streak_target(
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
    warm: bool,
) -> Option<String> {
    let edge = match rule? {
        Rule::Line { lower, upper } => {
            if warm {
                lower
            } else {
                upper
            }
        }
        Rule::Fixed => 0.0,
    };
    if let Some(forecast) = forecast {
        let bound = metric.bound(forecast + edge);
        return Some(if warm {
            format!("{bound} or more")
        } else {
            format!("{bound} or less")
        });
    }
    let off = metric.bound(edge.abs());
    Some(match (warm, edge) {
        (_, edge) if edge.abs() < 0.05 => {
            format!("the forecast or {}", if warm { "more" } else { "less" })
        }
        (true, edge) if edge < 0.0 => format!("no more than {off} under the forecast"),
        (true, _) => format!("at least {off} over the forecast"),
        (false, edge) if edge > 0.0 => format!("no more than {off} over the forecast"),
        (false, _) => format!("at least {off} under the forecast"),
    })
}

/// A wind pick's bound in miles per hour, for its button's tooltip: `≈ 9–11 mph`. Temperatures
/// need none.
pub fn pick_hint(
    metric: Metric,
    forecast: Option<f64>,
    rule: Option<Rule>,
    pick: &ValueOptions,
) -> Option<String> {
    let (Metric::WindSpeed, Some(forecast), Some(rule)) = (metric, forecast, rule) else {
        return None;
    };
    let mph = |knots: f64| knots * 1.150_779;
    Some(match (rule, pick) {
        (Rule::Line { lower, .. }, ValueOptions::Under) => {
            format!("Under ≈ {:.0} mph", mph(forecast + lower))
        }
        (Rule::Line { lower, upper }, ValueOptions::Par) => format!(
            "≈ {:.0}–{:.0} mph",
            mph(forecast + lower),
            mph(forecast + upper)
        ),
        (Rule::Line { upper, .. }, ValueOptions::Over) => {
            format!("Over ≈ {:.0} mph", mph(forecast + upper))
        }
        (Rule::Fixed, _) => format!("≈ {:.0} mph", mph(forecast)),
        (_, ValueOptions::Dry | ValueOptions::Rain | ValueOptions::Mix | ValueOptions::Snow) => {
            return None;
        }
    })
}

/// Knots in miles per hour, for a wind value's tooltip: `≈ 17 mph`.
pub fn mph(knots: f64) -> String {
    format!("≈ {:.0} mph", knots * 1.150_779)
}

/// How long ago something happened, in words, with the exact UTC time on
/// hover: `12 min ago`. The browser leaves it as is.
pub fn ago(at: OffsetDateTime, now: OffsetDateTime) -> Markup {
    let utc = at.to_offset(time::UtcOffset::UTC);
    let words = if now - at < time::Duration::minutes(1) {
        "just now".to_owned()
    } else {
        format!("{} ago", duration(now - at))
    };
    let exact = utc
        .format(format_description!(
            "[month repr:short] [day padding:none], [hour]:[minute] UTC"
        ))
        .unwrap_or_default();
    html! {
        time datetime=(utc.format(&Rfc3339).unwrap_or_default()) title=(exact) { (words) }
    }
}

/// A competition's observation window: `Sep 24, 11:44 – 11:54`, and once localized the reader's
/// zone after its end: `Sep 24, 7:44 – 7:54 AM EDT`. An end on a later local day than the
/// start keeps its date: `Oct 2, 8:00 PM – Oct 3, 8:00 AM EDT`.
pub fn window(start: OffsetDateTime, end: OffsetDateTime) -> Markup {
    let same_day =
        start.to_offset(time::UtcOffset::UTC).date() == end.to_offset(time::UtcOffset::UTC).date();
    html! {
        span class="window" {
            (time(start, TimeStyle::DateTime))
            " – "
            @if same_day {
                (local_time(end, TimeStyle::Time, true, Some(start)))
            } @else {
                (zoned_time(end, TimeStyle::DateTime))
            }
        }
    }
}

/// The distinct end of a UUIDv7: entries made together share its time prefix.
pub fn short_id(id: &str) -> &str {
    let tail = id.len().saturating_sub(8);
    id.get(tail..).unwrap_or(id)
}

/// A shortened ID with a button that copies the whole one.
pub fn copyable_id(id: &str) -> Markup {
    html! {
        span class="copyable-id" {
            code title=(id) { "…" (short_id(id)) }
            button type="button" class="copy-button" data-copy=(id)
                   title="Copy the full ID" aria-label="Copy the full ID" { "Copy" }
        }
    }
}

/// The block explorers player pages link to: the chain's for on-chain transactions, and
/// Arkade's for VTXOs and Arkade transactions. Empty when not configured.
#[derive(Debug, Clone, Copy, Default)]
pub struct Explorers<'a> {
    pub chain: &'a str,
    pub ark: &'a str,
}

/// Where `explorer` shows the transaction `txid`; none without an explorer.
pub fn tx_url(explorer: &str, txid: &str) -> Option<String> {
    (!explorer.is_empty()).then(|| format!("{}/tx/{txid}", explorer.trim_end_matches('/')))
}

/// A transaction or output ID to copy, with a link to `url` (an explorer) when there is one.
pub fn chain_id(id: &str, url: Option<String>) -> Markup {
    html! {
        (copyable_id(id))
        @if let Some(url) = url {
            " "
            a class="explorer-link" href=(url) target="_blank" rel="noopener noreferrer"
              title="Open in explorer" aria-label="Open in explorer" { "↗" }
        }
    }
}

/// `npub1qqqq…wxyz`, for a player without a username.
pub fn short_npub(npub: &str) -> String {
    if npub.len() <= 16 {
        return npub.to_owned();
    }
    format!("{}…{}", &npub[..9], &npub[npub.len() - 4..])
}

/// A station as players know it, by its city: `Anchorage, AK` for `Anchorage/Ted Stevens
/// International, AK`. Full station details remain available separately.
pub fn city_name(name: &str) -> String {
    let (name, state) = name.rsplit_once(", ").unwrap_or((name, ""));
    let mut city = name.split('/').next().unwrap_or(name).trim();
    // Strip only whole trailing airport descriptors. Repeat for names such as
    // "Miami Exec Airport"; abbreviations can also precede a slash in the source.
    // Keep geographic names such as counties and named fields when no city is given.
    while let Some(shorter) = [
        " State Airport",
        " State Arpt",
        " International",
        " Intl",
        " Regional",
        " Rgnl",
        " Municipal",
        " Muni",
        " Executive",
        " Exec",
        " Metropolitan",
        " Metro",
        " Memorial",
        " Mem",
        " Industrial",
        " Ind",
        " Air Park",
        " Airpark",
        " Arpk",
        " Airport",
        " Arpt",
    ]
    .iter()
    .find_map(|suffix| city.strip_suffix(suffix))
    .map(str::trim_end)
    .filter(|shorter| !shorter.is_empty())
    {
        city = shorter;
    }
    if state.is_empty() {
        city.to_owned()
    } else {
        format!("{city}, {state}")
    }
}

/// Ordinal place: 1st, 2nd, 3rd, 4th…
pub fn ordinal(place: usize) -> String {
    let suffix = match (place % 10, place % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{place}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_counts_down_to_the_second() {
        use time::Duration;
        assert_eq!(
            clock(Duration::seconds(4 * 3600 + 59 * 60 + 12)),
            "04:59:12"
        );
        assert_eq!(clock(Duration::seconds(86_400 + 61)), "1d 00:01:01");
        assert_eq!(clock(Duration::seconds(-5)), "00:00:00");
    }
    use time::macros::datetime;

    #[test]
    fn stations_go_by_their_city() {
        assert_eq!(
            city_name("Anchorage/Ted Stevens International, AK"),
            "Anchorage, AK"
        );
        assert_eq!(city_name("Portland International, ME"), "Portland, ME");
        assert_eq!(
            city_name("Burlington Regional Airport, VT"),
            "Burlington, VT"
        );
        assert_eq!(city_name("New York/JFK International, NY"), "New York, NY");
        assert_eq!(city_name("Bangor"), "Bangor");
        for (name, city) in [
            ("Sacramento Exec, CA", "Sacramento, CA"),
            ("Chicago Exec, IL", "Chicago, IL"),
            ("Miami Exec Airport, FL", "Miami, FL"),
            ("Toledo Executive Airport, OH", "Toledo, OH"),
            ("Columbia Metro, SC", "Columbia, SC"),
            ("Pueblo Mem Airport, CO", "Pueblo, CO"),
            ("Norwood Memorial, MA", "Norwood, MA"),
            ("Clearwater Air Park, FL", "Clearwater, FL"),
            ("Midland Airpark, TX", "Midland, TX"),
            ("Aurora State Airport, OR", "Aurora, OR"),
            ("St Johns Ind Airport, AZ", "St Johns, AZ"),
            ("St Johns Industrial Air Park, AZ", "St Johns, AZ"),
            ("Scappoose Ind Arpk, OR", "Scappoose, OR"),
            ("Fallbrook Arpk, CA", "Fallbrook, CA"),
            ("Ind Sprng Range, NV", "Ind Sprng Range, NV"),
            ("Rogers Muni/Carter Field, AR", "Rogers, AR"),
            ("Portland Intl, ME", "Portland, ME"),
            ("Schaumburg Rgnl, IL", "Schaumburg, IL"),
            ("State College/Univ Park Airport, PA", "State College, PA"),
            ("West Memphis Municipal, AR", "West Memphis, AR"),
            ("Metropolis Municipal, IL", "Metropolis, IL"),
            ("Maverick County Airport, TX", "Maverick County, TX"),
            ("Waldron Field, TX", "Waldron Field, TX"),
            ("Municipal Airport, TX", "Municipal, TX"),
        ] {
            assert_eq!(city_name(name), city, "{name}");
        }
    }

    #[test]
    fn amounts_have_separators_and_units() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(6300), "6,300");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(sats(18000), "18,000 sats");
    }

    #[test]
    fn durations_read_as_words() {
        assert_eq!(duration(time::Duration::seconds(20)), "under a minute");
        assert_eq!(duration(time::Duration::minutes(45)), "45 min");
        assert_eq!(duration(time::Duration::minutes(120)), "2 h");
        assert_eq!(duration(time::Duration::minutes(133)), "2 h 13 min");
        assert_eq!(duration(time::Duration::hours(30)), "1 day 6 h");
        assert_eq!(duration(time::Duration::days(3)), "3 days");
        assert_eq!(duration(time::Duration::minutes(-5)), "under a minute");
    }

    #[test]
    fn times_fall_back_to_utc_until_the_browser_localizes_them() {
        let html = window(
            datetime!(2026-09-24 11:44 UTC),
            datetime!(2026-09-24 11:54 UTC),
        )
        .into_string();
        assert!(html.contains(
            r#"datetime="2026-09-24T11:44:00Z" data-local="datetime">Sep 24, 11:44 UTC"#
        ));
        assert!(html.contains(
            r#"data-local="time" data-since="2026-09-24T11:44:00Z" data-zone>11:54 UTC"#
        ));
        // The zone is named once, after the window's end.
        assert_eq!(html.matches("data-zone").count(), 1);
    }

    #[test]
    fn past_times_read_as_words_with_the_exact_time_on_hover() {
        let now = datetime!(2026-09-24 12:52 UTC);
        let html = ago(datetime!(2026-09-24 12:40 UTC), now).into_string();
        assert!(html.contains(r#"title="Sep 24, 12:40 UTC">12 min ago</time>"#));
        assert!(
            !html.contains("data-local"),
            "the browser must not rewrite it"
        );
        assert!(ago(now, now).into_string().contains("just now"));
    }

    #[test]
    fn ids_show_their_distinct_tail() {
        assert_eq!(short_id("01a0d0f5-52e1-7141-b4e1-8dbd7169fc2e"), "7169fc2e");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(
            short_npub("npub17mkga3fat8wls2xlj3eel9dvzf06kduhec6naek4s9lsr85tkfesmgf08f"),
            "npub17mkg…f08f"
        );
        assert_eq!(ordinal(1), "1st");
        assert_eq!(ordinal(2), "2nd");
        assert_eq!(ordinal(3), "3rd");
        assert_eq!(ordinal(11), "11th");
        assert_eq!(ordinal(22), "22nd");
    }
}
