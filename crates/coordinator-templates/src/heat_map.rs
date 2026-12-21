//! A map's land coloured by the high, as the evening news draws it: bands
//! 5° wide with a darker line between them, blended from the highs given. It is a PNG, which the
//! map masks to the land.

use std::{io::Write, ops::RangeInclusive};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use flate2::{write::ZlibEncoder, Compression, Crc};

use crate::shared_map::{HeatPoint, View};

/// Degrees in a band.
pub const BAND: f64 = 5.0;
/// The image's width in pixels, about the widest a map is drawn.
const WIDTH: usize = 640;
/// Pixels between the places the highs are blended at; the pixels between are interpolated.
const STEP: usize = 4;
/// Spreads each high's pull, in map units squared, so the land around a station is not a
/// bullseye of its own value.
const SOFTEN: f64 = 500.0;
/// How much darker the line between two bands is.
const EDGE: f64 = 0.62;

/// `hourly_forecast.js`'s temperature ramp, so a high is one colour on both maps.
const RAMP: [(f64, [u8; 3]); 15] = [
    (-20.0, [243, 217, 255]),
    (0.0, [177, 91, 224]),
    (20.0, [122, 63, 208]),
    (28.0, [111, 102, 255]),
    (32.0, [77, 134, 255]),
    (38.0, [63, 180, 245]),
    (44.0, [79, 214, 207]),
    (50.0, [99, 214, 138]),
    (56.0, [201, 220, 90]),
    (62.0, [255, 210, 74]),
    (70.0, [255, 173, 66]),
    (80.0, [255, 125, 58]),
    (90.0, [240, 74, 74]),
    (100.0, [196, 40, 96]),
    (112.0, [122, 20, 70]),
];

/// The land's colours over the part of the map shown, and the bands they use.
pub struct Field {
    /// A PNG, as a `data:` URI.
    pub uri: String,
    pub bands: RangeInclusive<i32>,
}

/// The colour of `high` on the ramp.
pub fn color(high: f64) -> [u8; 3] {
    let mut i = 0;
    while i < RAMP.len() - 2 && high > RAMP[i + 1].0 {
        i += 1;
    }
    let ((from, a), (to, b)) = (RAMP[i], RAMP[i + 1]);
    let part = ((high - from) / (to - from)).clamp(0.0, 1.0);
    std::array::from_fn(|c| {
        (f64::from(a[c]) + (f64::from(b[c]) - f64::from(a[c])) * part).round() as u8
    })
}

/// The highs blended over `view`: nearer ones count for more. None without any high.
pub fn field(highs: &[HeatPoint], view: &View) -> Option<Field> {
    // ponytail: drawn on each render, a few ms a map; cache it by its highs if pages slow down.
    if highs.is_empty() {
        return None;
    }
    let width = WIDTH;
    let height = ((WIDTH as f64 * view.height / view.width).round() as usize).max(1);
    let (cols, rows) = (width.div_ceil(STEP) + 1, height.div_ceil(STEP) + 1);
    let unit = view.width / width as f64;
    let blend = |x: f64, y: f64| {
        let (mut total, mut weights) = (0.0, 0.0);
        for point in highs {
            let spread = (x - point.svg_x).powi(2) + (y - point.svg_y).powi(2) + SOFTEN;
            let weight = 1.0 / (spread * spread.sqrt());
            // A reading far off the scale would need more bands than a PNG palette holds.
            total += weight * point.high.clamp(-40.0, 130.0);
            weights += weight;
        }
        total / weights
    };
    let grid: Vec<f64> = (0..rows)
        .flat_map(|row| (0..cols).map(move |col| (col, row)))
        .map(|(col, row)| {
            blend(
                view.x + (col * STEP) as f64 * unit,
                view.y + (row * STEP) as f64 * unit,
            )
        })
        .collect();
    let band = |px: usize, py: usize| {
        let (col, row) = (px / STEP, py / STEP);
        let (u, v) = (
            (px % STEP) as f64 / STEP as f64,
            (py % STEP) as f64 / STEP as f64,
        );
        let at = |col: usize, row: usize| grid[row * cols + col];
        let top = at(col, row) * (1.0 - u) + at(col + 1, row) * u;
        let bottom = at(col, row + 1) * (1.0 - u) + at(col + 1, row + 1) * u;
        ((top * (1.0 - v) + bottom * v) / BAND).floor() as i32
    };
    let bands: Vec<i32> = (0..height)
        .flat_map(|py| (0..width).map(move |px| (px, py)))
        .map(|(px, py)| band(px, py))
        .collect();
    let (low, high) = (*bands.iter().min()?, *bands.iter().max()?);
    // Each band's colour, then its line's.
    let palette: Vec<u8> = (low..=high)
        .flat_map(|band| {
            let fill = color((f64::from(band) + 0.5) * BAND);
            let line = fill.map(|c| (f64::from(c) * EDGE).round() as u8);
            fill.into_iter().chain(line)
        })
        .collect();
    let mut pixels = Vec::with_capacity((width + 1) * height);
    for py in 0..height {
        // Each row starts with its filter, none.
        pixels.push(0);
        for px in 0..width {
            let at = py * width + px;
            let edge = (px + 1 < width && bands[at + 1] != bands[at])
                || (py + 1 < height && bands[at + width] != bands[at]);
            pixels.push(((bands[at] - low) * 2 + i32::from(edge)) as u8);
        }
    }
    let png = png(width, height, &palette, &pixels).ok()?;
    Some(Field {
        uri: format!("data:image/png;base64,{}", BASE64.encode(png)),
        bands: low..=high,
    })
}

/// A PNG of `width` by `height` palette indices, each row led by its filter byte.
fn png(width: usize, height: usize, palette: &[u8], pixels: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::best());
    zlib.write_all(pixels)?;
    let data = zlib.finish()?;
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], body: &[u8]| {
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(body);
        let mut crc = Crc::new();
        crc.update(kind);
        crc.update(body);
        out.extend(crc.sum().to_be_bytes());
    };
    let mut header = Vec::with_capacity(13);
    header.extend((width as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    // 8 bits a pixel, indexing the palette, no interlacing.
    header.extend([8, 3, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"PLTE", palette);
    chunk(b"IDAT", &data);
    chunk(b"IEND", &[]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bands run from the coldest high's to the warmest's, in a PNG.
    #[test]
    fn the_field_spans_its_highs() {
        let view = View {
            x: 0.0,
            y: 0.0,
            width: 600.0,
            height: 250.0,
        };
        let highs = [
            HeatPoint {
                svg_x: 100.0,
                svg_y: 100.0,
                high: 21.0,
            },
            HeatPoint {
                svg_x: 500.0,
                svg_y: 150.0,
                high: 78.0,
            },
        ];
        let field = field(&highs, &view).unwrap();
        assert_eq!(field.bands, 4..=15);
        let png = BASE64
            .decode(field.uri.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(field.uri.len() < 30_000, "{} bytes", field.uri.len());
    }
}
