//! A city's History panel: for each pick, which of its last 30 days each side won, green for a
//! hit and red for a miss, and how often. A Streak pick has two sides, each winning in range too.

use std::{cmp::Ordering, collections::BTreeSet};

use maud::{html, Markup};
use time::macros::format_description;

use super::StationForecast;
use crate::format::{pick_word, streak_word, MetricText};
use coordinator_core::{
    leaderboard::{side, Metric, Rule},
    oracle::{PastDay, ValueOptions},
};

/// A lane: its side's word, and the days it wins on, by where the reading landed.
type Lane = (&'static str, &'static [Ordering]);

/// The sides of a pick, top to bottom as its buttons are.
fn lanes(metric: Metric, rule: Option<Rule>, streak: bool) -> Vec<Lane> {
    if streak {
        return vec![
            (
                streak_word(metric, true),
                &[Ordering::Greater, Ordering::Equal],
            ),
            (
                streak_word(metric, false),
                &[Ordering::Equal, Ordering::Less],
            ),
        ];
    }
    vec![
        (pick_word(&ValueOptions::Over, rule), &[Ordering::Greater]),
        (pick_word(&ValueOptions::Par, rule), &[Ordering::Equal]),
        (pick_word(&ValueOptions::Under, rule), &[Ordering::Less]),
    ]
}

/// Where the past results of a competition's station load from.
pub fn history_url(competition_id: &str, station_id: &str) -> String {
    format!("/competitions/{competition_id}/stations/{station_id}/history")
}

/// The element `history_url`'s content replaces.
pub fn history_id(station_id: &str) -> String {
    format!("past-{station_id}")
}

/// The panel for `station`. Each day's own forecast is judged by the rule its picks are judged by
/// now, so a lane answers what its button would have done.
pub fn history(station: &StationForecast, past: &[PastDay], streak: bool) -> Markup {
    let dates: BTreeSet<_> = past.iter().map(|day| day.window_start).collect();
    let boards: Vec<Board> = station
        .forecasts
        .iter()
        .filter_map(|(metric, _, rule)| {
            let days = dates
                .iter()
                .map(|date| {
                    past.iter()
                        .find(|day| day.window_start == *date && day.metric == metric.id())
                        .and_then(|day| Day::new(*metric, *rule, day))
                })
                .collect();
            Board::new(*metric, lanes(*metric, *rule, streak), days)
        })
        .collect();
    let id = history_id(&station.station_id);
    html! {
        div class="history" id=(id) {
            @if boards.is_empty() {
                p class="notice" { "No past results for this city yet." }
            } @else {
                div class="history-head" {
                    b { "Last 30 days" }
                    span class="history-key" aria-hidden="true" {
                        span { i class="is-hit" {} "Hit" }
                        span { i {} "Missed" }
                    }
                }
                @for board in &boards { (board.draw()) }
                p class="history-note" { "Newest day on the right. Tap a day for its numbers." }
            }
        }
    }
}

struct Day {
    side: Ordering,
    text: String,
}

impl Day {
    fn new(metric: Metric, rule: Option<Rule>, day: &PastDay) -> Option<Self> {
        let side = side(rule, metric, Some(day.baseline), Some(day.observed))?;
        let date = day
            .window_start
            .format(format_description!("[month repr:short] [day padding:none]"))
            .ok()?;
        // To the tenth, as the ranges are, so a near miss doesn't read as a hit.
        let observed = match metric {
            Metric::TempHigh | Metric::TempLow => format!("{:.1}°", day.observed),
            Metric::WindSpeed => metric.short_value(day.observed),
        };
        Some(Self {
            side,
            text: format!(
                "{date}: forecast {}, got {observed}",
                metric.short_value(day.baseline)
            ),
        })
    }
}

/// One pick's days, oldest first, `None` where the station has no result for it.
struct Board {
    metric: Metric,
    lanes: Vec<Lane>,
    days: Vec<Option<Day>>,
    /// The newest day with a result, which shows first.
    newest: usize,
}

impl Board {
    fn new(metric: Metric, lanes: Vec<Lane>, days: Vec<Option<Day>>) -> Option<Self> {
        Some(Self {
            metric,
            lanes,
            newest: days.iter().rposition(Option::is_some)?,
            days,
        })
    }

    /// How many of its days `lane` won, in whole percent.
    fn share(&self, (_, wins): Lane) -> u32 {
        let judged = self.days.iter().flatten();
        let hits = judged
            .clone()
            .filter(|day| wins.contains(&day.side))
            .count();
        (hits as f64 / judged.count() as f64 * 100.0).round() as u32
    }

    fn draw(&self) -> Markup {
        let shares: Vec<u32> = self.lanes.iter().map(|lane| self.share(*lane)).collect();
        let most = shares.iter().max();
        let newest = self.days[self.newest].as_ref().map(|day| &day.text);
        html! {
            div class="history-pick" {
                p class="history-label" {
                    b class=(self.metric.color()) { (self.metric.label()) }
                    " " span class="history-day" { @if let Some(text) = newest { (text) } }
                }
                div class="history-lanes" {
                    div class="history-sides" {
                        @for ((word, _), share) in self.lanes.iter().zip(&shares) {
                            span class=[(Some(share) == most).then_some("is-most")] {
                                (word) " " b { (share) "%" }
                            }
                        }
                    }
                    div class="history-days" tabindex="0" role="slider"
                        aria-label=(format!("{} by day", self.metric.label()))
                        aria-valuemin="1" aria-valuemax=(self.days.len())
                        aria-valuenow=(self.newest + 1) aria-valuetext=[newest] {
                        @for (at, day) in self.days.iter().enumerate() {
                            @match day {
                                Some(day) => {
                                    span class=[(at == self.newest).then_some("is-shown")] data-day=(day.text) {
                                        @for (_, wins) in &self.lanes {
                                            i class=[wins.contains(&day.side).then_some("is-hit")] {}
                                        }
                                    }
                                }
                                None => { span {} }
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
    use time::macros::datetime;

    use super::*;

    #[test]
    fn each_day_is_judged_by_the_range_its_picks_have_now() {
        let range = Rule::Line {
            lower: -1.0,
            upper: 1.0,
        };
        let html = panel(
            range,
            &[
                past(Metric::TempHigh, 1, 40.0, 41.0),
                past(Metric::TempHigh, 2, 40.0, 41.1),
                past(Metric::TempHigh, 3, 40.0, 38.9),
                past(Metric::WindSpeed, 3, 10.0, 14.0),
            ],
        );
        assert_eq!(shares(&html), ["33%", "33%", "33%", "100%", "0%", "0%"]);
        assert!(html.contains(
            r#"data-day="Dec 2: forecast 40°, got 41.1°"><i class="is-hit"></i><i></i><i></i>"#
        ));
        assert!(html.contains(
            r#"<span class="is-shown" data-day="Dec 3: forecast 40°, got 38.9°"><i></i><i></i><i class="is-hit"></i>"#
        ));
        assert!(html.contains("got 14 kt"));
        assert!(
            html.contains("<span></span><span></span><span class=\"is-shown\""),
            "a day without a wind result keeps its column"
        );
        assert!(!html.contains(">Low<"), "no result, no lanes");
    }

    #[test]
    fn a_streak_side_also_wins_the_days_in_range() {
        let range = Rule::Line {
            lower: -1.0,
            upper: 1.0,
        };
        let html = streak_panel(
            range,
            &[
                past(Metric::TempHigh, 1, 40.0, 41.0),
                past(Metric::TempHigh, 2, 40.0, 41.1),
                past(Metric::TempHigh, 3, 40.0, 38.9),
                past(Metric::WindSpeed, 3, 10.0, 14.0),
            ],
        );
        assert_eq!(shares(&html), ["67%", "67%", "100%", "0%"]);
        assert!(html.contains("Warmer <b>67%</b>") && html.contains("Cooler <b>67%</b>"));
        assert!(html.contains("Windier <b>100%</b>") && html.contains("Calmer <b>0%</b>"));
        assert!(
            html.contains(r#"data-day="Dec 1: forecast 40°, got 41.0°"><i class="is-hit"></i><i class="is-hit"></i></span>"#),
            "in range is a hit for both sides: {html}"
        );
    }

    #[test]
    fn a_contest_on_the_forecast_itself_counts_exact_hits() {
        let html = panel(
            Rule::Fixed,
            &[
                past(Metric::TempHigh, 1, 40.0, 40.4),
                past(Metric::TempHigh, 2, 40.0, 40.6),
            ],
        );
        assert!(html.contains("Exactly <b>50%</b>"), "{html}");
    }

    #[test]
    fn a_city_without_results_says_so() {
        let html = panel(Rule::Fixed, &[]);
        assert!(html.contains("No past results for this city yet."));
        assert!(!html.contains("Last 30 days"));
    }

    fn panel(rule: Rule, past: &[PastDay]) -> String {
        let station = StationForecast {
            station_id: "KORD".into(),
            station_name: None,
            satellite_loop: None,
            forecasts: Metric::ALL
                .map(|metric| (metric, Some(40.0), Some(rule)))
                .to_vec(),
        };
        history(&station, past, false).into_string()
    }

    fn streak_panel(rule: Rule, past: &[PastDay]) -> String {
        let station = StationForecast {
            station_id: "KORD".into(),
            station_name: None,
            satellite_loop: None,
            forecasts: Metric::ALL
                .map(|metric| (metric, Some(40.0), Some(rule)))
                .to_vec(),
        };
        history(&station, past, true).into_string()
    }

    fn past(metric: Metric, day: i64, baseline: f64, observed: f64) -> PastDay {
        PastDay {
            metric: metric.id().into(),
            window_start: datetime!(2026-11-30 00:00 UTC) + time::Duration::days(day),
            baseline,
            observed,
        }
    }

    fn shares(html: &str) -> Vec<&str> {
        html.split("<b>")
            .filter_map(|part| part.split("</b>").next())
            .filter(|part| part.ends_with('%'))
            .collect()
    }
}
