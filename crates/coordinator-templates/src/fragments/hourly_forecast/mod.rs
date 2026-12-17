//! A city's hourly forecast, which its picks' Forecast button opens: the map around it painted
//! hour by hour through the competition (`hourly_forecast.js`), and the city's own hours as a
//! chart for each category, with the range its picks are judged by.

mod cities;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use maud::{html, Markup};
use time::OffsetDateTime;

use crate::{
    assets::USA_MAP_SVG,
    format::{self, MetricText, TimeStyle},
    fragments::entry_form::StationForecast,
    shared_map::{
        lat_lon_to_svg, map_city, place_labels, svg_to_lat_lon, MapMark, StationPin, View,
    },
};
use cities::CITIES;
use coordinator_core::{
    leaderboard::{Metric, Rule},
    oracle::ndfd::{Hours, Kind},
};

/// The map around a station, in map units, and the grid of forecasts painted over it.
const WIDTH: f64 = 128.0;
const HEIGHT: f64 = 96.0;
const COLS: usize = 24;
const ROWS: usize = 16;
/// The least between a city named and the map's edge.
const EDGE: f64 = 4.0;
/// Cities named besides the station's own.
const NEIGHBORS: usize = 5;
const TYPE_SIZE: f64 = 5.0;
/// The most hours shown. A week of NOAA's steps is fewer.
const MAX_HOURS: usize = 96;

/// Where the hourly forecast of a competition's station loads from.
pub fn hourly_url(competition_id: &str, station_id: &str) -> String {
    format!("/competitions/{competition_id}/stations/{station_id}/hourly")
}

/// The element `hourly_url`'s content replaces.
pub fn hourly_id(station_id: &str) -> String {
    format!("hourly-{station_id}")
}

/// A station's map: the part of the country around it, and the cities named there, its own first.
pub struct Area {
    view: View,
    cities: Vec<StationPin>,
}

impl Area {
    pub fn around(station: &StationPin) -> Self {
        let view = View {
            x: station.svg_x - WIDTH / 2.0,
            y: station.svg_y - HEIGHT / 2.0,
            width: WIDTH,
            height: HEIGHT,
        };
        let mut cities = vec![station.clone()];
        for (name, lat, lon) in CITIES {
            if cities.len() > NEIGHBORS {
                break;
            }
            let Some((x, y)) = lat_lon_to_svg(*lat, *lon) else {
                continue;
            };
            let inside = (x - station.svg_x).abs() < WIDTH / 2.0 - EDGE
                && (y - station.svg_y).abs() < HEIGHT / 2.0 - EDGE;
            let crowded = cities
                .iter()
                .any(|city| (city.svg_x - x).abs() < 36.0 && (city.svg_y - y).abs() < 18.0);
            if inside && !crowded {
                cities.push(StationPin {
                    station_id: String::new(),
                    label: String::new(),
                    name: (*name).to_owned(),
                    state: String::new(),
                    svg_x: x,
                    svg_y: y,
                });
            }
        }
        Self { view, cities }
    }

    /// The places whose forecasts the map shows: its cities, then the grid, row by row.
    pub fn places(&self) -> Vec<(f64, f64)> {
        let cities = self
            .cities
            .iter()
            .map(|city| svg_to_lat_lon(city.svg_x, city.svg_y));
        let grid = (0..ROWS * COLS).map(|cell| {
            let (row, col) = ((cell / COLS) as f64, (cell % COLS) as f64);
            svg_to_lat_lon(
                self.view.x + (col + 0.5) / COLS as f64 * self.view.width,
                self.view.y + (row + 0.5) / ROWS as f64 * self.view.height,
            )
        });
        cities.chain(grid).collect()
    }
}

/// Which hours each category's picks are judged by: the same forecast, seen for its warmest,
/// coldest or windiest hour.
fn kind(metric: Metric) -> Kind {
    match metric {
        Metric::TempHigh | Metric::TempLow => Kind::Temp,
        _ => Kind::Wind,
    }
}

fn tab(metric: Metric) -> &'static str {
    match metric {
        Metric::TempHigh => "High",
        Metric::TempLow => "Low",
        Metric::WindSpeed => "Wind",
        Metric::PrecipAmt => "Precip",
        Metric::RainAmt => "Rain",
        Metric::MixAmt => "Mix",
        Metric::SnowAmt => "Snow",
        Metric::PrecipPhase => "Phase",
    }
}

/// The places in `hours` of those within the competition.
fn within(hours: &Hours, (start, end): (OffsetDateTime, OffsetDateTime)) -> Vec<usize> {
    let shown: Vec<usize> = (0..hours.times.len())
        .filter(|at| (start..=end).contains(&hours.times[*at]))
        .collect();
    let step = shown.len().div_ceil(MAX_HOURS).max(1);
    shown.into_iter().step_by(step).collect()
}

/// The panel for `station` from `window`'s start to its end. `fetched`: when NOAA was asked.
pub fn hourly_forecast(
    station: &StationForecast,
    area: &Area,
    hours: &Hours,
    window: (OffsetDateTime, OffsetDateTime),
    fetched: OffsetDateTime,
) -> Markup {
    let shown = within(hours, window);
    let charts: Vec<Chart> = station
        .forecasts
        .iter()
        .filter_map(|(metric, forecast, rule)| {
            Chart::new(hours, &shown, window, *metric, range(*forecast, *rule))
        })
        .collect();
    let id = hourly_id(&station.station_id);
    let Some(first) = charts.first() else {
        return html! {
            p class="notice" id=(id) { "NOAA's hourly forecast does not reach this contest yet." }
        };
    };
    let city = map_city(&area.cities[0].name);
    html! {
        div class="hourly" id=(id) {
            @if charts.len() > 1 {
                div class="hourly-tabs" role="group" aria-label="Forecast" {
                    @for chart in &charts {
                        button type="button" data-metric=(chart.metric.id())
                               aria-pressed=(if chart.metric == first.metric { "true" } else { "false" }) {
                            (tab(chart.metric))
                        }
                    }
                }
            }
            (map(area, hours, &shown))
            div class="hourly-bar" {
                button type="button" class="hourly-play" aria-label="Play" { "▶\u{fe0e}" }
                input type="range" min="0" max=(shown.len() - 1) value=(first.peak) aria-label="Hour";
            }
            div class="hourly-scale" aria-hidden="true" {}
            @for chart in &charts {
                div class="hourly-chart" data-metric=(chart.metric.id()) data-peak=(chart.peak)
                    data-kind=(match kind(chart.metric) { Kind::Temp => "temp", Kind::Wind => "wind" })
                    hidden[chart.metric != first.metric] {
                    (chart.draw(&city))
                }
            }
            p class="hourly-source" {
                "Latest NOAA forecast, as of " (format::time(fetched, TimeStyle::Time))
            }
        }
    }
}

/// The range an In range pick wins by; none where a pick is on the forecast itself.
fn range(forecast: Option<f64>, rule: Option<Rule>) -> Option<(f64, f64)> {
    match (forecast?, rule?) {
        (forecast, Rule::Line { lower, upper }) => Some((forecast + lower, forecast + upper)),
        (_, Rule::Fixed) => None,
    }
}

fn list<T: ToString>(values: impl Iterator<Item = T>) -> String {
    values
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// The land's outlines and the cities, over the canvas the script paints.
fn map(area: &Area, hours: &Hours, shown: &[usize]) -> Markup {
    let Area { view, cities } = area;
    // Room for the widest value, so a label never moves as the hours pass.
    let marks: Vec<MapMark> = cities
        .iter()
        .map(|pin| MapMark {
            pin,
            values: vec![(Metric::WindSpeed, 99.0)],
        })
        .collect();
    // The labels' sizes in shared_map.rs are for type 1.4 times this map's.
    let k = TYPE_SIZE / (1.4 * 17.0);
    let labels = place_labels(&marks, view, k);
    let grid = |kind: Kind| {
        let bytes: Vec<u8> = shown
            .iter()
            .flat_map(|at| {
                (0..ROWS * COLS).map(move |cell| hours.byte(kind, cities.len() + cell, *at))
            })
            .collect();
        BASE64.encode(bytes)
    };
    let values = |city: usize, kind: Kind| {
        list(shown.iter().map(|at| {
            hours
                .value(kind, city, *at)
                .map_or(String::new(), |value| value.to_string())
        }))
    };
    let country = format!("{}#Layer_1", USA_MAP_SVG.url);
    let size = 1.6;
    html! {
        div class="station-map hourly-map" data-cols=(COLS) data-rows=(ROWS)
            data-view=(format!("{:.2},{:.2},{:.2},{:.2}", view.x, view.y, view.width, view.height))
            data-times=(list(shown.iter().map(|at| hours.times[*at].unix_timestamp())))
            data-temp=(grid(Kind::Temp)) data-wind=(grid(Kind::Wind)) {
            div class="hourly-stage" {
                canvas width="672" height="504" aria-hidden="true" {}
                svg class="forecast-map" font-size=(TYPE_SIZE)
                    viewBox=(format!("{:.2} {:.2} {:.2} {:.2}", view.x, view.y, view.width, view.height))
                    role="img" aria-label=(format!("Forecast map around {}", map_city(&cities[0].name))) {
                    use class="fm-land" href=(country) {}
                    @for (i, (city, label)) in cities.iter().zip(&labels).enumerate() {
                        g class=(if i == 0 { "hourly-city is-own" } else { "hourly-city" }) {
                            rect class="station-pin" x=(format!("{:.2}", city.svg_x - size / 2.0))
                                 y=(format!("{:.2}", city.svg_y - size / 2.0)) width=(size) height=(size) {}
                            @for shadow in [true, false] {
                                g class=(if shadow { "station-pin-text is-shadow" } else { "station-pin-text" })
                                  aria-hidden="true" {
                                    text class="station-pin-label" x=(format!("{:.2}", label.x)) y=(format!("{:.2}", label.y))
                                         dy="-0.41em" text-anchor=(label.anchor) { (map_city(&city.name)) }
                                    text class="station-pin-caption" x=(format!("{:.2}", label.x)) y=(format!("{:.2}", label.y))
                                         dy="0.68em" text-anchor=(label.anchor)
                                         data-temp=(values(i, Kind::Temp)) data-wind=(values(i, Kind::Wind)) {}
                                }
                            }
                        }
                    }
                }
            }
            p class="station-map-key" { "Forecast" span class="hourly-time" {} }
        }
    }
}

/// A category's hours at the station, with its picks' range.
struct Chart {
    metric: Metric,
    /// Unix time and value of each hour shown that has one, by its place among them.
    points: Vec<(usize, i64, f64)>,
    /// How many hours are shown.
    count: usize,
    window: (i64, i64),
    range: Option<(f64, f64)>,
    /// The hour its picks turn on, among those shown.
    peak: usize,
}

const CHART_WIDTH: f64 = 336.0;
const CHART_HEIGHT: f64 = 176.0;
const LEFT: f64 = 36.0;
const RIGHT: f64 = 8.0;
const TOP: f64 = 22.0;
const BOTTOM: f64 = 24.0;

impl Chart {
    fn new(
        hours: &Hours,
        shown: &[usize],
        (start, end): (OffsetDateTime, OffsetDateTime),
        metric: Metric,
        range: Option<(f64, f64)>,
    ) -> Option<Self> {
        let points: Vec<(usize, i64, f64)> = shown
            .iter()
            .enumerate()
            .filter_map(|(i, at)| {
                let value = hours.value(kind(metric), 0, *at)?;
                Some((i, hours.times[*at].unix_timestamp(), value))
            })
            .collect();
        // One hour is no chart, and no loop.
        let first = *points.get(1).and(points.first())?;
        let better = |value: f64, best: f64| match metric {
            Metric::TempLow => value < best,
            _ => value > best,
        };
        let (peak, ..) = points.iter().fold(first, |best, point| {
            if better(point.2, best.2) {
                *point
            } else {
                best
            }
        });
        Some(Self {
            metric,
            points,
            count: shown.len(),
            window: (start.unix_timestamp(), end.unix_timestamp()),
            range,
            peak,
        })
    }

    fn x(&self, at: i64) -> f64 {
        let (start, end) = self.window;
        let span = (end - start).max(1) as f64;
        LEFT + (at - start) as f64 / span * (CHART_WIDTH - LEFT - RIGHT)
    }

    /// The lowest and highest values drawn, and the step between the lines across.
    fn scale(&self) -> (f64, f64, f64) {
        let values = self.points.iter().map(|point| point.2);
        let range = self.range.into_iter().flat_map(|(low, high)| [low, high]);
        let (low, high) = values
            .chain(range)
            .fold((f64::MAX, f64::MIN), |(low, high), value| {
                (low.min(value), high.max(value))
            });
        let pad = ((high - low) * 0.1).max(1.0);
        let (low, high) = (low - pad, high + pad);
        let step = [2.0, 5.0, 10.0, 20.0]
            .into_iter()
            .find(|step| (high - low) / step <= 4.0)
            .unwrap_or(40.0);
        (low, high, step)
    }

    /// Whether the range is named at the chart's left: where the line is in it at the right, and
    /// not at the left.
    fn range_on_left(&self, from: f64, to: f64) -> bool {
        let (start, end) = self.window;
        let margin = (self.scale().1 - self.scale().0) * 0.06;
        let in_range = |near: &dyn Fn(i64) -> bool| {
            self.points
                .iter()
                .any(|(_, at, value)| near(*at) && (from - margin..=to + margin).contains(value))
        };
        let quarter = (end - start) / 4;
        in_range(&|at| at >= end - quarter) && !in_range(&|at| at <= start + quarter)
    }

    fn draw(&self, city: &str) -> Markup {
        let (low, high, step) = self.scale();
        let y = |value: f64| TOP + (high - value) / (high - low) * (CHART_HEIGHT - TOP - BOTTOM);
        let unit = match kind(self.metric) {
            Kind::Temp => "°",
            Kind::Wind => "",
        };
        let first_line = (low / step).ceil() * step;
        let lines = (0..)
            .map(|i| first_line + f64::from(i) * step)
            .take_while(|value| *value <= high);
        let (start, end) = self.window;
        let right = CHART_WIDTH - RIGHT;
        let peak = self
            .points
            .iter()
            .find(|point| point.0 == self.peak)
            .unwrap_or(&self.points[0]);
        let peak_word = match self.metric {
            Metric::TempHigh => "Warmest",
            Metric::TempLow => "Coldest",
            Metric::WindSpeed => "Windiest",
            _ => "Peak",
        };
        let peak_text = format!("{peak_word} {}", self.metric.short_value(peak.2));
        // The low's label goes under its point, where the line is not.
        let peak_dy = if self.metric == Metric::TempLow {
            17.0
        } else {
            -9.0
        };
        let path = self
            .points
            .iter()
            .map(|(_, at, value)| format!("{:.1} {:.1}", self.x(*at), y(*value)))
            .collect::<Vec<_>>()
            .join("L");
        // Each hour's place, empty where the station has no value for it.
        let place = |axis: fn(&Self, &(usize, i64, f64), f64) -> f64| {
            list((0..self.count).map(|i| {
                self.points
                    .iter()
                    .find(|point| point.0 == i)
                    .map_or(String::new(), |point| {
                        format!("{:.1}", axis(self, point, y(point.2)))
                    })
            }))
        };
        html! {
            svg viewBox=(format!("0 0 {CHART_WIDTH} {CHART_HEIGHT}")) role="img"
                aria-label=(format!("{city} hour by hour: {peak_text}"))
                data-x=(place(|chart, point, _| chart.x(point.1))) data-y=(place(|_, _, y| y)) {
                @for value in lines {
                    line class="hourly-grid" x1=(LEFT) x2=(right) y1=(format!("{:.1}", y(value))) y2=(format!("{:.1}", y(value))) {}
                    text class="hourly-axis" x=(LEFT - 6.0) y=(format!("{:.1}", y(value) + 4.0)) text-anchor="end" {
                        (value) (unit)
                    }
                }
                @if let Some((from, to)) = self.range {
                    rect class=(format!("hourly-range {}", self.metric.color())) x=(LEFT) width=(right - LEFT)
                         y=(format!("{:.1}", y(to))) height=(format!("{:.1}", y(from) - y(to))) {}
                    @let left = self.range_on_left(from, to);
                    text class="hourly-axis" x=(if left { LEFT + 4.0 } else { right - 4.0 })
                         y=(format!("{:.1}", (y(from) + y(to)) / 2.0 + 4.0))
                         text-anchor=(if left { "start" } else { "end" }) { "In range" }
                }
                @for quarter in 0..=4i64 {
                    @let at = start + (end - start) * quarter / 4;
                    text class="hourly-axis" x=(format!("{:.1}", self.x(at))) y=(CHART_HEIGHT - 6.0)
                         text-anchor=(match quarter { 0 => "start", 4 => "end", _ => "middle" }) data-time=(at) {}
                }
                path class=(format!("hourly-line {}", self.metric.color())) d=(format!("M{path}")) {}
                g class="hourly-now" {
                    line y1=(TOP) y2=(CHART_HEIGHT - BOTTOM) {}
                    circle r="4" {}
                }
                circle class="hourly-peak" cx=(format!("{:.1}", self.x(peak.1))) cy=(format!("{:.1}", y(peak.2))) r="4" {}
                text class="hourly-peak-text" x=(format!("{:.1}", self.x(peak.1).clamp(LEFT + 36.0, right - 40.0)))
                     y=(format!("{:.1}", (y(peak.2) + peak_dy).min(CHART_HEIGHT - BOTTOM + 8.0))) text-anchor="middle" { (peak_text) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::{macros::datetime, Duration};

    const START: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);

    fn pin(name: &str, state: &str, lat: f64, lon: f64) -> StationPin {
        let (svg_x, svg_y) = lat_lon_to_svg(lat, lon).unwrap();
        StationPin {
            station_id: "KORD".into(),
            label: "ORD".into(),
            name: format!("{name}, {state}"),
            state: state.into(),
            svg_x,
            svg_y,
        }
    }

    fn chicago() -> Area {
        Area::around(&pin("Chicago", "IL", 41.98, -87.90))
    }

    fn station(rule: Rule) -> StationForecast {
        StationForecast {
            station_id: "KORD".into(),
            station_name: Some("Chicago/O'Hare International, IL".into()),
            satellite_loop: None,
            forecasts: vec![
                (Metric::TempHigh, Some(46.0), Some(rule)),
                (Metric::TempLow, Some(32.0), Some(rule)),
                (Metric::WindSpeed, Some(11.0), Some(rule)),
            ],
        }
    }

    /// Hourly from a day before the window to a week after it: every place warms by a degree
    /// each hour to the window's eighth, then cools.
    fn hours(area: &Area) -> Hours {
        let times: Vec<_> = (-24..168).map(|i| START + Duration::hours(i)).collect();
        let values = |peak: f64| -> Vec<Vec<Option<f64>>> {
            let place: Vec<_> = (-24..168)
                .map(|i: i32| Some(peak - f64::from((i - 8).abs())))
                .collect();
            vec![place; area.places().len()]
        };
        Hours::new(times, &values(46.0), &values(14.0))
    }

    fn panel(window: Duration) -> String {
        let area = chicago();
        hourly_forecast(
            &station(Rule::Line {
                lower: -2.0,
                upper: 1.0,
            }),
            &area,
            &hours(&area),
            (START, START + window),
            START,
        )
        .into_string()
    }

    fn attribute<'a>(html: &'a str, name: &str) -> &'a str {
        let from = html.find(&format!("{name}=\"")).unwrap() + name.len() + 2;
        &html[from..from + html[from..].find('"').unwrap()]
    }

    #[test]
    fn the_forecast_covers_the_competition_and_no_more() {
        for (window, hours) in [(12, 13), (24, 25), (48, 49)] {
            let html = panel(Duration::hours(window));
            let times: Vec<i64> = attribute(&html, "data-times")
                .split(',')
                .map(|at| at.parse().unwrap())
                .collect();
            assert_eq!(times.len(), hours);
            assert_eq!(times[0], START.unix_timestamp());
            assert_eq!(
                *times.last().unwrap(),
                START.unix_timestamp() + window * 3600
            );
            let grid = BASE64.decode(attribute(&html, "data-temp")).unwrap();
            assert_eq!(grid.len(), hours * COLS * ROWS);
        }
    }

    #[test]
    fn each_category_has_its_own_chart_and_the_hour_its_picks_turn_on() {
        let html = panel(Duration::hours(24));
        for (metric, peak, text) in [
            ("temp_high", 8, "Warmest 46°"),
            ("temp_low", 24, "Coldest 30°"),
            ("wind_speed", 8, "Windiest 14 kt"),
        ] {
            let chart = &html[html
                .find(&format!(
                    r#"class="hourly-chart" data-metric="{metric}" data-peak="{peak}""#
                ))
                .unwrap_or_else(|| panic!("{metric}: {html}"))..];
            let chart = &chart[..chart.find("</svg>").unwrap()];
            assert!(chart.contains(text), "{metric}");
            assert!(chart.contains("In range"), "{metric}");
        }
        assert_eq!(
            html.matches("hidden").count() - html.matches("aria-hidden").count(),
            2
        );
    }

    #[test]
    fn a_pick_on_the_forecast_itself_has_no_range() {
        let area = chicago();
        let html = hourly_forecast(
            &station(Rule::Fixed),
            &area,
            &hours(&area),
            (START, START + Duration::hours(24)),
            START,
        )
        .into_string();
        assert!(html.contains("hourly-line") && !html.contains("In range"));
    }

    #[test]
    fn a_competition_past_the_forecast_says_so() {
        let area = chicago();
        let far = START + Duration::days(30);
        let html = hourly_forecast(
            &station(Rule::Fixed),
            &area,
            &hours(&area),
            (far, far + Duration::hours(24)),
            START,
        )
        .into_string();
        assert!(html.contains("does not reach this contest yet"));
        assert!(html.contains(r#"id="hourly-KORD""#));
    }

    /// NOAA is asked for all of a map's places in four requests, and its cities never crowd.
    #[test]
    fn a_map_names_its_own_city_first_and_a_few_around_it() {
        for (name, state, lat, lon) in [
            ("Chicago", "IL", 41.98, -87.90),
            ("Newark", "NJ", 40.69, -74.17),
            ("Seattle", "WA", 47.45, -122.31),
            ("Eastport", "ME", 44.91, -67.01),
            ("Miami", "FL", 25.79, -80.29),
            ("Afton", "WY", 42.71, -110.94),
        ] {
            let area = Area::around(&pin(name, state, lat, lon));
            assert_eq!(area.cities[0].name, format!("{name}, {state}"));
            assert!((2..=NEIGHBORS + 1).contains(&area.cities.len()), "{name}");
            let places = area.places();
            assert_eq!(places.len(), area.cities.len() + COLS * ROWS);
            assert!(places.len() <= 4 * coordinator_core::oracle::ndfd::MAX_POINTS);
            let (back_lat, back_lon) = places[0];
            assert!((back_lat - lat).abs() < 0.001 && (back_lon - lon).abs() < 0.001);
            let names: Vec<_> = area
                .cities
                .iter()
                .map(|city| map_city(&city.name))
                .collect();
            let mut unique = names.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(unique.len(), names.len(), "{names:?}");
        }
    }
}
