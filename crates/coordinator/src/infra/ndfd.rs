//! NOAA's hourly forecasts (the National Weather Service's National Digital Forecast Database)
//! for a set of places, from its XML service. The service has no hourly step past the first day
//! or two, so a forecast's times are whatever it lists. It answers a request with some other
//! time or fewer places rather than an error, so a request names no times, asks for at most
//! [`MAX_POINTS`] places, and is refused unless it gets them all.

use std::{collections::HashMap, time::Duration};

use anyhow::Context;
use futures::future::try_join_all;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const SOURCE: &str =
    "https://digital.weather.gov/xml/sample_products/browser_interface/ndfdXMLclient.php";
const USER_AGENT: &str = concat!("coordinator/", env!("CARGO_PKG_VERSION"));
/// NOAA leaves out every place past the hundredth.
pub const MAX_POINTS: usize = 100;
/// A hundred places' week of hours is about 0.8 MB.
const MAX_BYTES: usize = 4_000_000;
/// No forecast for this place and hour, as outside the country.
const MISSING: u8 = u8::MAX;
/// Added to a temperature so that one below zero fits a byte.
pub const TEMP_OFFSET: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Degrees Fahrenheit.
    Temp,
    /// Sustained, in knots.
    Wind,
}

/// The forecast at each of a list of places, at each of `times`. Hundreds of places by dozens of
/// hours, so each whole-number value is a byte.
#[derive(Debug, Clone, Default)]
pub struct Hours {
    pub times: Vec<OffsetDateTime>,
    /// Every place's values, the first place's first.
    temp: Vec<u8>,
    wind: Vec<u8>,
}

impl Hours {
    /// `temp` and `wind`: each place's value at each of `times`.
    pub fn new(
        times: Vec<OffsetDateTime>,
        temp: &[Vec<Option<f64>>],
        wind: &[Vec<Option<f64>>],
    ) -> Self {
        let bytes = |values: &[Vec<Option<f64>>], offset: f64| {
            values
                .iter()
                .flatten()
                .map(|value| value.map_or(MISSING, |value| byte(value + offset)))
                .collect()
        };
        Self {
            times,
            temp: bytes(temp, TEMP_OFFSET),
            wind: bytes(wind, 0.0),
        }
    }

    pub fn value(&self, kind: Kind, place: usize, time: usize) -> Option<f64> {
        let byte = self.byte(kind, place, time);
        let offset = match kind {
            Kind::Temp => TEMP_OFFSET,
            Kind::Wind => 0.0,
        };
        (byte != MISSING).then(|| f64::from(byte) - offset)
    }

    /// The value as `hourly_forecast.js` reads it: 255 where there is none, and a temperature
    /// with [`TEMP_OFFSET`] added.
    pub fn byte(&self, kind: Kind, place: usize, time: usize) -> u8 {
        let values = match kind {
            Kind::Temp => &self.temp,
            Kind::Wind => &self.wind,
        };
        values
            .get(place * self.times.len() + time)
            .copied()
            .unwrap_or(MISSING)
    }
}

fn byte(value: f64) -> u8 {
    value.round().clamp(0.0, f64::from(MISSING - 1)) as u8
}

/// The forecast at each of `places`, a latitude and longitude each, at the first one's times.
pub async fn fetch(places: Vec<(f64, f64)>) -> anyhow::Result<Hours> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(USER_AGENT)
        .build()?;
    let parts = try_join_all(
        places
            .chunks(MAX_POINTS)
            .map(|places| fetch_part(&client, places)),
    )
    .await?;
    let series: Vec<Series> = parts.into_iter().flatten().collect();
    let mut times: Vec<_> = series
        .first()
        .map(|first| first.temp.keys().copied().collect())
        .unwrap_or_default();
    times.sort();
    anyhow::ensure!(!times.is_empty(), "NOAA has no forecast for the station");
    let at_times = |values: &HashMap<OffsetDateTime, f64>| -> Vec<Option<f64>> {
        times.iter().map(|at| values.get(at).copied()).collect()
    };
    let temp: Vec<_> = series.iter().map(|place| at_times(&place.temp)).collect();
    let wind: Vec<_> = series.iter().map(|place| at_times(&place.wind)).collect();
    Ok(Hours::new(times, &temp, &wind))
}

async fn fetch_part(
    client: &reqwest::Client,
    places: &[(f64, f64)],
) -> anyhow::Result<Vec<Series>> {
    let list = places
        .iter()
        .map(|(lat, lon)| format!("{lat:.3},{lon:.3}"))
        .collect::<Vec<_>>()
        .join(" ");
    let url = reqwest::Url::parse_with_params(
        SOURCE,
        [
            ("listLatLon", list.as_str()),
            ("product", "time-series"),
            ("Unit", "e"),
            ("temp", "temp"),
            ("wspd", "wspd"),
        ],
    )?;
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
        anyhow::ensure!(
            body.len() <= MAX_BYTES,
            "NOAA's hourly forecast is over {MAX_BYTES} bytes"
        );
    }
    let series = parse(&String::from_utf8(body)?)?;
    anyhow::ensure!(
        series.len() == places.len(),
        "NOAA forecast {} of {} places",
        series.len(),
        places.len()
    );
    Ok(series)
}

/// One place's values by time.
#[derive(Debug, Default)]
struct Series {
    temp: HashMap<OffsetDateTime, f64>,
    wind: HashMap<OffsetDateTime, f64>,
}

/// Every place in a DWML document, in the order asked for.
// ponytail: reads the fixed shape the service writes; an XML parser if NOAA ever varies it.
fn parse(xml: &str) -> anyhow::Result<Vec<Series>> {
    let mut layouts = HashMap::new();
    for layout in between(xml, "<time-layout", "</time-layout>") {
        let key = between(layout, "<layout-key>", "</layout-key>")
            .next()
            .context("a time layout has no key")?;
        let times = between(layout, "<start-valid-time>", "</start-valid-time>")
            .map(|time| OffsetDateTime::parse(time.trim(), &Rfc3339))
            .collect::<Result<Vec<_>, _>>()
            .context("a time layout's time")?;
        layouts.insert(key.trim(), times);
    }
    let mut places = HashMap::new();
    for place in between(xml, "<parameters applicable-location=\"", "</parameters>") {
        let (key, values) = place.split_once('"').context("a place has no key")?;
        let series = Series {
            temp: values_by_time(values, "temperature", "Fahrenheit", &layouts)?,
            wind: values_by_time(values, "wind-speed", "knots", &layouts)?,
        };
        places.insert(key, series);
    }
    Ok(between(xml, "<location-key>", "</location-key>")
        .map(|key| places.remove(key.trim()).unwrap_or_default())
        .collect())
}

fn values_by_time(
    place: &str,
    element: &str,
    units: &str,
    layouts: &HashMap<&str, Vec<OffsetDateTime>>,
) -> anyhow::Result<HashMap<OffsetDateTime, f64>> {
    let open = format!("<{element} ");
    let close = format!("</{element}>");
    let Some((head, body)) = between(place, &open, &close)
        .next()
        .and_then(|found| found.split_once('>'))
    else {
        return Ok(HashMap::new());
    };
    anyhow::ensure!(
        head.contains(&format!("units=\"{units}\"")),
        "{element} is not in {units}: {head}"
    );
    let times = between(head, "time-layout=\"", "\"")
        .next()
        .and_then(|key| layouts.get(key))
        .with_context(|| format!("{element} names no time layout: {head}"))?;
    // `<value>46</value>`, or `<value xsi:nil="true"/>` where there is no forecast.
    let values: Vec<Option<f64>> = body
        .split("<value")
        .skip(1)
        .map(|value| {
            let (_, text) = value.split_once('>')?;
            text.split('<').next()?.trim().parse().ok()
        })
        .collect();
    anyhow::ensure!(
        values.len() == times.len(),
        "{element} has {} values for {} times",
        values.len(),
        times.len()
    );
    Ok(times
        .iter()
        .zip(values)
        .filter_map(|(time, value)| Some((*time, value?)))
        .collect())
}

/// Each stretch of `text` from an `open` to the `close` after it.
pub(super) fn between<'a>(
    text: &'a str,
    open: &'a str,
    close: &'a str,
) -> impl Iterator<Item = &'a str> {
    text.split(open)
        .skip(1)
        .filter_map(move |rest| rest.split_once(close).map(|(found, _)| found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    /// Two places in different time zones, the second with no forecast for its second hour, and
    /// a third outside the country.
    const DWML: &str = r#"<?xml version="1.0"?><dwml><data>
      <location><location-key>point1</location-key><point latitude="41.98" longitude="-87.90"/></location>
      <location><location-key>point2</location-key><point latitude="39.72" longitude="-86.29"/></location>
      <location><location-key>point3</location-key><point latitude="50.00" longitude="-86.29"/></location>
      <time-layout time-coordinate="local" summarization="none">
        <layout-key>k-p1h-n2-1</layout-key>
        <start-valid-time>2026-12-01T06:00:00-06:00</start-valid-time>
        <start-valid-time>2026-12-01T07:00:00-06:00</start-valid-time>
      </time-layout>
      <time-layout time-coordinate="local" summarization="none">
        <layout-key>k-p1h-n2-2</layout-key>
        <start-valid-time>2026-12-01T07:00:00-05:00</start-valid-time>
        <start-valid-time>2026-12-01T08:00:00-05:00</start-valid-time>
      </time-layout>
      <parameters applicable-location="point2">
        <temperature type="hourly" units="Fahrenheit" time-layout="k-p1h-n2-2"><name>Temperature</name>
          <value>-3</value><value xsi:nil="true"/></temperature>
      </parameters>
      <parameters applicable-location="point1">
        <temperature type="hourly" units="Fahrenheit" time-layout="k-p1h-n2-1"><name>Temperature</name>
          <value>32</value><value>33</value></temperature>
        <wind-speed type="sustained" units="knots" time-layout="k-p1h-n2-1"><name>Wind Speed</name>
          <value>6</value><value>7</value></wind-speed>
      </parameters></data></dwml>"#;

    #[test]
    fn places_are_read_in_order_with_their_own_time_zones() {
        let places = parse(DWML).unwrap();
        assert_eq!(places.len(), 3);
        let noon = datetime!(2026-12-01 12:00 UTC);
        assert_eq!(places[0].temp[&noon], 32.0);
        assert_eq!(places[0].wind[&datetime!(2026-12-01 13:00 UTC)], 7.0);
        assert_eq!(places[1].temp[&noon], -3.0);
        assert_eq!(places[1].temp.len(), 1, "a missing value is left out");
        assert!(places[2].temp.is_empty() && places[2].wind.is_empty());
    }

    #[test]
    fn values_in_other_units_or_without_their_times_are_refused() {
        assert!(parse(&DWML.replace("Fahrenheit", "Celsius")).is_err());
        assert!(parse(&DWML.replace("<value>33</value>", "")).is_err());
        assert!(parse(&DWML.replace("<layout-key>k-p1h-n2-1", "<layout-key>k")).is_err());
        assert!(parse("<html>Service unavailable</html>")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn values_survive_as_bytes() {
        let hours = Hours::new(
            vec![
                datetime!(2026-12-01 12:00 UTC),
                datetime!(2026-12-01 13:00 UTC),
            ],
            &[vec![Some(-40.0), None], vec![Some(120.0), Some(0.0)]],
            &[vec![Some(0.0), Some(64.0)], vec![None, None]],
        );
        assert_eq!(hours.value(Kind::Temp, 0, 0), Some(-40.0));
        assert_eq!(hours.value(Kind::Temp, 0, 1), None);
        assert_eq!(hours.value(Kind::Temp, 1, 0), Some(120.0));
        assert_eq!(hours.value(Kind::Wind, 0, 1), Some(64.0));
        assert_eq!(hours.value(Kind::Wind, 1, 1), None);
        assert_eq!(hours.value(Kind::Wind, 9, 0), None);
    }

    #[tokio::test]
    #[ignore = "asks NOAA"]
    async fn live_noaa_forecasts_every_place_asked_for() {
        let places = (0..130)
            .map(|i| (38.0 + f64::from(i) * 0.05, -90.0))
            .collect();
        let hours = fetch(places).await.unwrap();
        assert!(hours.times.len() > 24, "{}", hours.times.len());
        assert!(hours.value(Kind::Temp, 129, 5).is_some());
    }
}
