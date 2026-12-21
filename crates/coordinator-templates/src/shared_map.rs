use std::{
    collections::BTreeSet,
    hash::{DefaultHasher, Hash, Hasher},
    iter::successors,
    ops::RangeInclusive,
};

use maud::{html, Markup};

use coordinator_core::leaderboard::Metric;

use crate::{
    format::MetricText,
    heat_map::{self, BAND},
};

/// Mercator projection for latitude
fn mercator_lat(lat: f64) -> f64 {
    (std::f64::consts::PI / 4.0 + lat * std::f64::consts::PI / 360.0)
        .tan()
        .ln()
}

// Bounding box for continental US
const NORTH: f64 = 49.3931;
const SOUTH: f64 = 24.545874;
const EAST: f64 = -66.95;
const WEST: f64 = -124.75;

/// Convert lat/lon to SVG coordinates for the USA map
/// The SVG is 599.96x327.28 pixels
pub fn lat_lon_to_svg(lat: f64, lon: f64) -> Option<(f64, f64)> {
    // Continental US bounds check
    if !(SOUTH..=NORTH).contains(&lat) || !(WEST..=EAST).contains(&lon) {
        return None;
    }

    // Apply Mercator projection
    let mercator_top = mercator_lat(NORTH);
    let mercator_bottom = mercator_lat(SOUTH);
    let mercator_input = mercator_lat(lat);

    // Normalize and convert to SVG coordinates
    let lat_normalized = (mercator_top - mercator_input) / (mercator_top - mercator_bottom);
    let lon_normalized = (lon - WEST) / (EAST - WEST);

    let x = lon_normalized * MAP_WIDTH;
    let y = lat_normalized * MAP_HEIGHT;

    Some((x.clamp(0.0, MAP_WIDTH), y.clamp(0.0, MAP_HEIGHT)))
}

/// The latitude and longitude of a place on the map, which may be past its edges.
pub fn svg_to_lat_lon(x: f64, y: f64) -> (f64, f64) {
    let (top, bottom) = (mercator_lat(NORTH), mercator_lat(SOUTH));
    let mercator = top - y / MAP_HEIGHT * (top - bottom);
    let lat = (4.0 * mercator.exp().atan() - std::f64::consts::PI).to_degrees() / 2.0;
    (lat, WEST + x / MAP_WIDTH * (EAST - WEST))
}

/// A station to pin on the entry form's map.
#[derive(Debug, Clone)]
pub struct StationPin {
    pub station_id: String,
    /// Short label drawn beside the pin, such as the airport code `PWM`.
    pub label: String,
    pub name: String,
    /// The state lit on the map, such as `ME`.
    pub state: String,
    pub svg_x: f64,
    pub svg_y: f64,
}

/// A pin and the values the map shows beside it.
#[derive(Debug, Clone)]
pub struct MapMark<'a> {
    pub pin: &'a StationPin,
    /// Under the city's name, in pixel numerals, each in its category's colour.
    pub values: Vec<(Metric, f64)>,
}

/// A high, forecast or observed, at a place on the map. The maps colour their land by these.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeatPoint {
    pub svg_x: f64,
    pub svg_y: f64,
    pub high: f64,
}

impl<'a> MapMark<'a> {
    /// The low, then the high; the wind only where there is neither.
    pub fn new(pin: &'a StationPin, value: impl Fn(Metric) -> Option<f64>) -> Self {
        let of = |metric| value(metric).map(|value| (metric, value));
        let mut values: Vec<_> = [Metric::TempLow, Metric::TempHigh]
            .into_iter()
            .filter_map(of)
            .collect();
        if values.is_empty() {
            values.extend(of(Metric::WindSpeed));
        }
        MapMark { pin, values }
    }
}

const MAP_WIDTH: f64 = 599.96;
const MAP_HEIGHT: f64 = 327.28;
/// The shown part's proportions: wider than the country, so the map stays short on a page.
const VIEW_ASPECT: f64 = 2.4;
/// The least between a pin and the edge of the part shown.
const PIN_MARGIN: f64 = 15.0;
/// The map's type size, in map units where the whole country shows.
const TYPE_SIZE: f64 = 17.0;

/// The weather map, as a TV forecast board: the stations' part of the country raised off the
/// sea, and each city named with its values. Given `heat`, the land is coloured by those highs
/// and the stations' states are outlined; without it, they are lit. The strip under it
/// says what the values and colours are (`kind`: `Forecast`). On the entry form (`linked`) each
/// pin links to that station's picks further down; no script is involved.
pub fn station_map(marks: &[MapMark], heat: &[HeatPoint], kind: &str, linked: bool) -> Markup {
    let view = View::around(marks);
    // Pins and type keep their size on screen however far the map zooms in.
    let k = view.width / MAP_WIDTH;
    let labels = place_labels(marks, &view, k);
    let asset = crate::assets::USA_MAP_SVG.url;
    let country = format!("{asset}#Layer_1");
    let states: BTreeSet<&str> = marks
        .iter()
        .map(|mark| mark.pin.state.as_str())
        .filter(|state| !state.is_empty())
        .collect();
    let shown: Vec<Metric> = [Metric::TempLow, Metric::TempHigh, Metric::WindSpeed]
        .into_iter()
        .filter(|metric| {
            marks
                .iter()
                .any(|mark| mark.values.iter().any(|(of, _)| of == metric))
        })
        .collect();
    // The lobby's card shows land above and below the view (competitions.css), so the colours
    // reach past it.
    let reach = if linked { 0.0 } else { 0.2 * view.width };
    let land = View {
        x: view.x,
        y: view.y - reach,
        width: view.width,
        height: view.height + 2.0 * reach,
    };
    // The cities' own highs too, so the land by each matches its label.
    let field = if heat.is_empty() {
        None
    } else {
        let own = marks.iter().filter_map(|mark| {
            let (_, high) = mark
                .values
                .iter()
                .find(|(metric, _)| *metric == Metric::TempHigh)?;
            Some(HeatPoint {
                svg_x: mark.pin.svg_x,
                svg_y: mark.pin.svg_y,
                high: *high,
            })
        });
        let highs: Vec<HeatPoint> = heat.iter().copied().chain(own).collect();
        heat_map::field(&highs, &land)
    };
    // Two maps on a page need their own masks; the same image can share one.
    let mask = field.as_ref().map(|field| {
        let mut hasher = DefaultHasher::new();
        field.uri.hash(&mut hasher);
        format!("fm-heat-{:x}", hasher.finish())
    });
    html! {
        figure class="station-map" {
            svg class=(if field.is_some() { "forecast-map has-heat" } else { "forecast-map" })
                viewBox=(format!("{:.1} {:.1} {:.1} {:.1}", view.x, view.y, view.width, view.height))
                font-size=(format!("{:.2}", TYPE_SIZE * k))
                role="group"
                aria-label=(if linked { "The contest's cities: choose one to jump to its picks" } else { "The contest's cities" }) {
                use class="fm-shadow" href=(country) x="0.13em" y="0.165em" {}
                @if let (Some(field), Some(mask)) = (&field, &mask) {
                    defs {
                        mask id=(mask) { use href=(country) fill="#fff" {} }
                    }
                    image class="fm-heat" href=(field.uri) preserveAspectRatio="none"
                        x=(format!("{:.1}", land.x)) y=(format!("{:.1}", land.y))
                        width=(format!("{:.1}", land.width)) height=(format!("{:.1}", land.height))
                        mask=(format!("url(#{mask})")) {}
                }
                use class="fm-land" href=(country) {}
                @for state in states {
                    use class="fm-state" href=(format!("{asset}#US-{state}")) {}
                }
                g class="station-pins" {
                    @for (mark, label) in marks.iter().zip(&labels) {
                        @if linked {
                            a href=(format!("#station-{}", mark.pin.station_id))
                              aria-label=(format!("{}: jump to picks", mark.pin.name)) {
                                (pin(mark, label, k))
                            }
                        } @else {
                            g { (pin(mark, label, k)) }
                        }
                    }
                }
            }
            @if !shown.is_empty() || field.is_some() {
                figcaption class="station-map-key" {
                    span {
                        (kind) " "
                        @if shown.is_empty() { "high" }
                        @for (i, metric) in shown.iter().enumerate() {
                            @if i > 0 { " / " }
                            span class=(metric.color()) { (metric.label()) }
                        }
                    }
                    @if let Some(field) = &field { (ramp(&field.bands)) }
                }
            }
        }
    }
}

/// The key to the land's colours: a swatch for each 10° the map's bands span, from its colder
/// half.
fn ramp(bands: &RangeInclusive<i32>) -> Markup {
    let low = f64::from(*bands.start()) * BAND;
    let high = f64::from(*bands.end() + 1) * BAND;
    let steps: Vec<f64> = successors(Some((low / 10.0).floor() * 10.0), |at| Some(at + 10.0))
        .take_while(|at| *at < high)
        .collect();
    let swatch = 22.0;
    html! {
        svg class="station-map-ramp" viewBox=(format!("0 0 {} 16", steps.len() as f64 * swatch))
            role="img" aria-label=(format!("Colours for highs from {}° to {high}°", steps[0])) {
            @for (i, at) in steps.iter().enumerate() {
                @let [r, g, b] = heat_map::color(at + BAND / 2.0);
                rect x=(i as f64 * swatch) width=(swatch - 1.0) height="16"
                    fill=(format!("#{r:02x}{g:02x}{b:02x}")) {}
                text x=(i as f64 * swatch + (swatch - 1.0) / 2.0) y="12.5" { (at) }
            }
        }
    }
}

/// The part of the map shown: the stations with room for their glows and names, or the
/// country's width when they are spread across it.
pub(super) struct View {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl View {
    fn around(marks: &[MapMark]) -> Self {
        let whole = View {
            x: 0.0,
            y: 0.0,
            width: MAP_WIDTH,
            height: MAP_WIDTH / VIEW_ASPECT,
        };
        let xs = marks.iter().map(|mark| mark.pin.svg_x);
        let ys = marks.iter().map(|mark| mark.pin.svg_y);
        let (Some(left), Some(right)) = (xs.clone().reduce(f64::min), xs.reduce(f64::max)) else {
            return whole;
        };
        let (top, bottom) = (
            ys.clone().reduce(f64::min).unwrap_or(0.0),
            ys.reduce(f64::max).unwrap_or(MAP_HEIGHT),
        );
        // Names go to the right of their pins, so more room there.
        let (x0, x1, y0, y1) = (left - 90.0, right + 150.0, top - 60.0, bottom + 70.0);
        let width = (x1 - x0)
            .max((y1 - y0) * VIEW_ASPECT)
            .clamp(280.0, MAP_WIDTH + 2.0 * PIN_MARGIN);
        // Taller for cities further apart north to south than the country's width allows.
        let height = (y1 - y0).clamp(width / VIEW_ASPECT, MAP_HEIGHT + 2.0 * PIN_MARGIN);
        // Past the coasts is sea, the Atlantic's side with room for names; every pin shows.
        View {
            x: ((x0 + x1 - width) / 2.0)
                .min(MAP_WIDTH + 90.0 - width)
                .max(-30.0)
                .min(left - PIN_MARGIN)
                .max(right + PIN_MARGIN - width),
            y: ((y0 + y1 - height) / 2.0)
                .min(MAP_HEIGHT + 20.0 - height)
                .max(-20.0)
                .min(top - PIN_MARGIN)
                .max(bottom + PIN_MARGIN - height),
            width,
            height,
        }
    }
}

/// Where a pin's name and values go: beside it, at the side and height that overlap the other
/// pins and labels least. `y` is the middle of the two lines.
pub(super) struct Label {
    pub x: f64,
    pub y: f64,
    pub anchor: &'static str,
}

/// A rectangle on the map: left, top, right, bottom.
type Area = (f64, f64, f64, f64);

fn overlap(a: Area, b: Area) -> f64 {
    let width = (a.2.min(b.2) - a.0.max(b.0)).max(0.0);
    let height = (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
    width * height
}

/// The room a label takes at the phone's larger type (entry_form.css), outline included. The
/// type is centred on its place, so the smaller type on a wide screen fits inside.
fn label_size(mark: &MapMark, k: f64) -> (f64, f64) {
    let name = 1.4 * TYPE_SIZE * k;
    let value = 1.65 * name;
    let chars = |text: &str| text.chars().count() as f64;
    let digits = mark
        .values
        .iter()
        .map(|(metric, value)| chars(&metric.short_value(*value)))
        .sum::<f64>();
    // Between two values, three characters at 0.6 the size (entry_form.css).
    let slashes = 1.8 * mark.values.len().saturating_sub(1) as f64;
    let width =
        (0.53 * name * chars(&map_city(&mark.pin.name))).max(0.4 * value * (digits + slashes));
    let height = if mark.values.is_empty() { 1.0 } else { 2.5 } * name;
    (width + 0.3 * name, height + 0.1 * name)
}

pub(super) fn place_labels(marks: &[MapMark], view: &View, k: f64) -> Vec<Label> {
    let (gap, edge) = (12.0 * k, 4.0 * k);
    let mut taken: Vec<Area> = marks
        .iter()
        .map(|mark| (mark.pin.svg_x, mark.pin.svg_y))
        .map(|(x, y)| (x - gap, y - gap, x + gap, y + gap))
        .collect();
    marks
        .iter()
        .map(|mark| {
            let (x, y) = (mark.pin.svg_x, mark.pin.svg_y);
            let (width, height) = label_size(mark, k);
            let area = |left: bool, offset: f64| {
                let start = if left { x - gap - width } else { x + gap };
                // Not `clamp`, which panics on a label too long for the map.
                let start = start
                    .min(view.x + view.width - edge - width)
                    .max(view.x + edge);
                let top = (y + (offset - 0.5) * height)
                    .min(view.y + view.height - edge - height)
                    .max(view.y + edge);
                (start, top, start + width, top + height)
            };
            let covered =
                |area: Area| -> f64 { taken.iter().map(|&other| overlap(area, other)).sum() };
            // The first of the least covered: beside the pin, then further up and down.
            let (left, area) = (0..=10)
                .map(|step| f64::from(step) * 0.25)
                .flat_map(|offset| {
                    [
                        (false, offset),
                        (true, offset),
                        (false, -offset),
                        (true, -offset),
                    ]
                })
                .map(|(left, offset)| (left, area(left, offset)))
                .min_by(|(_, a), (_, b)| covered(*a).total_cmp(&covered(*b)))
                .unwrap_or((false, area(false, 0.0)));
            taken.push(area);
            Label {
                x: if left { area.2 } else { area.0 },
                y: (area.1 + area.3) / 2.0,
                anchor: if left { "end" } else { "start" },
            }
        })
        .collect()
}

/// `Chicago` for `Chicago/O'Hare International, IL`: the map is too small for states and
/// airports, which the picks below name.
pub(super) fn map_city(name: &str) -> String {
    let city = crate::format::city_name(name);
    city.split(", ").next().unwrap_or(&city).to_owned()
}

fn pin(mark: &MapMark, label: &Label, k: f64) -> Markup {
    let (x, y) = (mark.pin.svg_x, mark.pin.svg_y);
    let (size, offset) = (7.2 * k, 1.6 * k);
    let corner = |at: f64| format!("{:.2}", at - size / 2.0);
    let name = map_city(&mark.pin.name);
    let line = |class: &str, dy: &str, text: Markup| {
        html! {
            text class=(class) x=(format!("{:.1}", label.x)) y=(format!("{:.1}", label.y))
                 dy=(dy) text-anchor=(label.anchor) { (text) }
        }
    };
    let lines = html! {
        (line("station-pin-label", if mark.values.is_empty() { "0.35em" } else { "-0.41em" }, html! { (name) }))
        @if !mark.values.is_empty() {
            (line("station-pin-caption", "0.68em", html! {
                @for (i, (metric, value)) in mark.values.iter().enumerate() {
                    @if i > 0 { tspan class="station-pin-slash" { " / " } }
                    tspan class=(metric.color()) { (metric.short_value(*value)) }
                }
            }))
        }
    };
    html! {
        title { (mark.pin.name) }
        // The pin's tap on a touch screen (entry_form.css).
        rect class="station-pin-hit" x=(format!("{:.1}", x - 0.5)) y=(format!("{:.1}", y - 0.5))
             width="1" height="1" {}
        g class="station-pin-marker" {
            rect class="station-pin-shadow" x=(corner(x + offset)) y=(corner(y + offset))
                 width=(format!("{size:.2}")) height=(format!("{size:.2}")) {}
            rect class="station-pin" x=(corner(x)) y=(corner(y))
                 width=(format!("{size:.2}")) height=(format!("{size:.2}")) {}
        }
        // Drawn twice for its hard shadow: Safari has no CSS filters inside an SVG.
        g class="station-pin-text is-shadow" aria-hidden="true" { (lines) }
        g class="station-pin-text" { (lines) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(name: &str, state: &str, lat: f64, lon: f64) -> StationPin {
        let (svg_x, svg_y) = lat_lon_to_svg(lat, lon).unwrap();
        StationPin {
            station_id: name.into(),
            label: name.into(),
            name: format!("{name}, {state}"),
            state: state.into(),
            svg_x,
            svg_y,
        }
    }

    fn michigan() -> Vec<StationPin> {
        vec![
            station("Pellston", "MI", 45.5709, -84.7967),
            station("Gaylord", "MI", 45.0135, -84.7036),
            station("Boyne Falls", "MI", 45.168, -84.924),
        ]
    }

    fn across_the_country() -> Vec<StationPin> {
        vec![
            station("Seattle", "WA", 47.4502, -122.3088),
            station("Denver", "CO", 39.8561, -104.6737),
            station("Chicago", "IL", 41.9786, -87.9048),
            station("Miami", "FL", 25.7959, -80.287),
        ]
    }

    fn marks(pins: &[StationPin]) -> Vec<MapMark<'_>> {
        pins.iter()
            .map(|pin| {
                MapMark::new(pin, |metric| {
                    Some(if metric == Metric::TempHigh {
                        62.0
                    } else {
                        30.0
                    })
                })
            })
            .collect()
    }

    /// At the phone's type size no label covers another or a pin, and none leaves the map.
    #[test]
    fn labels_stay_apart_and_on_the_map() {
        for pins in [michigan(), across_the_country()] {
            let marks = marks(&pins);
            let view = View::around(&marks);
            let k = view.width / MAP_WIDTH;
            let areas: Vec<Area> = place_labels(&marks, &view, k)
                .iter()
                .zip(&marks)
                .map(|(label, mark)| {
                    let (width, height) = label_size(mark, k);
                    let start = if label.anchor == "end" {
                        label.x - width
                    } else {
                        label.x
                    };
                    (
                        start,
                        label.y - height / 2.0,
                        start + width,
                        label.y + height / 2.0,
                    )
                })
                .collect();
            for (i, area) in areas.iter().enumerate() {
                let name = &pins[i].name;
                assert!(area.0 >= view.x && area.2 <= view.x + view.width, "{name}");
                assert!(area.1 >= view.y && area.3 <= view.y + view.height, "{name}");
                for other in &areas[i + 1..] {
                    assert!(overlap(*area, *other) < 0.01, "{name} covers a label");
                }
                for pin in &pins {
                    let dot = (pin.svg_x, pin.svg_y, pin.svg_x + 0.1, pin.svg_y + 0.1);
                    assert_eq!(overlap(*area, dot), 0.0, "{name} covers {}", pin.name);
                }
            }
        }
    }

    #[test]
    fn every_pin_is_on_the_map() {
        let pins = across_the_country();
        let view = View::around(&marks(&pins));
        for pin in &pins {
            assert!(
                (view.y..=view.y + view.height).contains(&pin.svg_y),
                "{}",
                pin.name
            );
        }
    }

    #[test]
    fn a_label_too_long_for_the_map_still_renders() {
        let pins = [station(&"Long ".repeat(40), "MI", 45.0, -84.7)];
        assert!(station_map(&marks(&pins), &[], "Forecast", false)
            .into_string()
            .contains("Long Long"));
    }

    /// A state is lit once however many of its cities are in the contest, and the strip says
    /// what the values are in the order the labels give them.
    #[test]
    fn the_map_lights_states_and_says_what_its_values_are() {
        let pins = michigan();
        let html = station_map(&marks(&pins), &[], "So far", false).into_string();
        assert_eq!(html.matches("#US-MI").count(), 1);
        assert!(html.contains(
            r#"So far <span class="metric-low">Low</span> / <span class="metric-high">High</span>"#
        ));
        let bare: Vec<_> = pins.iter().map(|pin| MapMark::new(pin, |_| None)).collect();
        assert!(!station_map(&bare, &[], "So far", false)
            .into_string()
            .contains("station-map-key"));
    }

    /// Given forecast highs, the land is coloured by them and the strip keys the colours, even
    /// on a map that names its cities alone.
    #[test]
    fn forecast_highs_colour_the_land() {
        let pins = michigan();
        let bare: Vec<_> = pins.iter().map(|pin| MapMark::new(pin, |_| None)).collect();
        let heat = [HeatPoint {
            svg_x: 380.0,
            svg_y: 80.0,
            high: 31.0,
        }];
        let html = station_map(&bare, &heat, "Forecast", false).into_string();
        assert!(html.contains(r#"class="forecast-map has-heat""#));
        assert!(html.contains(r#"href="data:image/png;base64,"#));
        assert!(html.contains("Forecast high"));
        assert!(html.contains(r#"class="station-map-ramp""#));
    }
}
