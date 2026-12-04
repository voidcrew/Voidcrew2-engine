use super::state::Val;

pub(crate) fn channels(color: Option<&str>, space: i32) -> Result<Vec<Val>, String> {
    let (hex, alpha) = match color {
        None => (0xffffff, None),
        Some(color) => parse(color).ok_or("bad color")?,
    };
    let [_, r, g, b] = hex.to_be_bytes();
    let rgb = [f64::from(r), f64::from(g), f64::from(b)];
    let values = match space {
        1..=3 => convert(rgb.map(|channel| channel / 255.0), space),
        _ => rgb,
    };
    Ok(values
        .into_iter()
        .map(|channel| Val::num(channel as f32))
        .chain(alpha.map(|channel| Val::num(f32::from(channel))))
        .collect())
}

pub(crate) fn parse(color: &str) -> Option<(u32, Option<u8>)> {
    if let Some(hex) = color.strip_prefix('#') {
        if !matches!(hex.len(), 3 | 4 | 6 | 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let rgba = u32::from_str_radix(hex, 16).ok()?;
        return Some(match hex.len() {
            3 => (expand_short(rgba), None),
            4 => (expand_short(rgba >> 4), Some((rgba & 15) as u8 * 17)),
            6 => (rgba, None),
            _ => (rgba >> 8, Some(rgba as u8)),
        });
    }
    let hex = match color.to_ascii_lowercase().as_str() {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x00c000,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "cyan" | "aqua" => 0x00ffff,
        "magenta" | "fuchsia" => 0xff00ff,
        "purple" => 0x800080,
        "navy" => 0x000080,
        "lime" => 0x00ff00,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "teal" => 0x008080,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "transparent" => return Some((0, Some(0))),
        _ => return None,
    };
    Some((hex, None))
}

/// Luma weights for COLORSPACE_HCY when building a color from (hue, chroma, luma).
/// The green weight is 0.557, not Rec. 601's 0.587: it is what dd.exe's rgb() and
/// gradient() results fit (tests/probes_diff/colorops, 21 rgb(..., COLORSPACE_HCY) cases).
const HCY_WEIGHTS: [f64; 3] = [0.299, 0.557, 0.114];

/// One channel of a color, as rgb() takes it: 0..255 after truncating.
pub(crate) fn channel_trunc(v: f64) -> u8 {
    if v.is_nan() { 0 } else { v.trunc().clamp(0.0, 255.0) as u8 }
}

/// One channel computed from another color space: 0..255 after rounding.
pub(crate) fn channel_round(v: f64) -> u8 {
    if v.is_nan() { 0 } else { v.clamp(0.0, 255.0).round() as u8 }
}

/// `#rrggbb`, or `#rrggbbaa` with an alpha.
pub(crate) fn hex(rgb: [u8; 3], alpha: Option<u8>) -> String {
    let [r, g, b] = rgb;
    match alpha {
        Some(a) => format!("#{r:02x}{g:02x}{b:02x}{a:02x}"),
        None => format!("#{r:02x}{g:02x}{b:02x}"),
    }
}

/// The pure-hue color for `hue` degrees (one channel 1, one 0, one in between).
fn hue_rgb(hue: f64) -> [f64; 3] {
    let h = hue.rem_euclid(360.0) / 60.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    match h as u32 {
        0 => [1.0, x, 0.0],
        1 => [x, 1.0, 0.0],
        2 => [0.0, 1.0, x],
        3 => [0.0, x, 1.0],
        4 => [x, 0.0, 1.0],
        _ => [1.0, 0.0, x],
    }
}

/// A color given in `space` (hue in degrees, the rest 0..100) as unrounded,
/// unclamped 0..255 RGB channels. HSV and HSL clamp saturation and value/lightness to
/// 0..100; HCY clamps luma but not chroma (dd.exe). Other spaces pass through as RGB.
pub(crate) fn from_space(space: i32, [x, y, z]: [f64; 3]) -> [f64; 3] {
    let unit = |v: f64| (v / 100.0).clamp(0.0, 1.0);
    let rgb = match space {
        1 => {
            let (s, v) = (unit(y), unit(z));
            let chroma = v * s;
            hue_rgb(x).map(|c| c * chroma + (v - chroma))
        }
        2 => {
            let (s, l) = (unit(y), unit(z));
            let chroma = (1.0 - (2.0 * l - 1.0).abs()) * s;
            hue_rgb(x).map(|c| c * chroma + (l - chroma / 2.0))
        }
        3 => {
            // Chroma is not clamped either way: a negative one leans to the opposite hue.
            let (c, luma) = (y / 100.0, unit(z));
            let pure = hue_rgb(x);
            let hue_luma: f64 = pure.iter().zip(HCY_WEIGHTS).map(|(p, w)| p * w).sum();
            let available = if luma < hue_luma {
                luma / hue_luma
            } else if hue_luma < 1.0 {
                (1.0 - luma) / (1.0 - hue_luma)
            } else {
                1.0
            };
            let chroma = c * available;
            pure.map(|p| p * chroma + (luma - hue_luma * chroma))
        }
        _ => return [x, y, z],
    };
    rgb.map(|c| c * 255.0)
}

/// An RGB color (0..255 channels) in `space`, as rgb2num() reports it.
pub(crate) fn to_space(space: i32, rgb: [f64; 3]) -> [f64; 3] {
    match space {
        1..=3 => convert(rgb.map(|channel| channel / 255.0), space),
        _ => rgb,
    }
}

/// One entry of a color gradient list.
pub(crate) enum GradientItem {
    Position(f32),
    /// A color, or `None` for text that isn't one (it counts as transparent black).
    Color(Option<(u32, Option<u8>)>),
    Loop,
}

/// The color at `index` along a gradient, or `None` when it has no stops ("bad
/// gradient"). Rules measured against dd.exe (tests/probes_diff/colorops):
/// - A number is the position of the color after it. A number with no color after it
///   is a transparent black stop.
/// - A first color without a position is at 0 and a last one at 1; colors between
///   two positions are spaced evenly. Stops are then sorted by position.
/// - Outside the stops the end color holds. "loop" wraps the index with a truncating
///   modulo over 0..max(1, last position) first, so negative indexes still clamp.
/// - At a repeated position the later stop wins.
/// - RGB channels interpolate linearly and truncate. In HSV/HSL/HCY the hue takes the
///   shorter way round (a 180-degree tie goes downward), the result rounds, and alpha
///   still interpolates linearly. The alpha shows only when it isn't 255.
pub(crate) fn gradient(items: &[GradientItem], space: i32, index: f32) -> Option<String> {
    let (stops, looped) = gradient_stops(items)?;
    gradient_sample(stops, looped, space, index)
}

type Stop = (f32, (u32, Option<u8>));

pub(crate) fn gradient_stops(items: &[GradientItem]) -> Option<(Vec<Stop>, bool)> {
    let transparent = (0u32, Some(0u8));
    let mut stops: Vec<(Option<f32>, (u32, Option<u8>))> = Vec::new();
    let mut pending: Option<f32> = None;
    let mut looped = false;
    for item in items {
        match item {
            GradientItem::Position(p) => {
                if let Some(prev) = pending.replace(*p) {
                    stops.push((Some(prev), transparent));
                }
            }
            GradientItem::Color(color) => stops.push((pending.take(), color.unwrap_or(transparent))),
            GradientItem::Loop => looped = true,
        }
    }
    if let Some(p) = pending {
        stops.push((Some(p), transparent));
    }
    if stops.is_empty() {
        return None;
    }
    let n = stops.len();
    let explicit = stops.iter().filter_map(|s| s.0);
    let lo = explicit.clone().fold(0.0f32, f32::min);
    let hi = explicit.fold(1.0f32, f32::max);
    if stops[0].0.is_none() {
        stops[0].0 = Some(lo);
    }
    if n > 1 && stops[n - 1].0.is_none() {
        stops[n - 1].0 = Some(hi);
    }
    let mut i = 0;
    while i < n {
        if stops[i].0.is_some() {
            i += 1;
            continue;
        }
        let a = i - 1;
        let b = (i..n).find(|&k| stops[k].0.is_some()).unwrap_or(n - 1);
        let (pa, pb) = (stops[a].0.unwrap_or(0.0), stops[b].0.unwrap_or(1.0));
        for k in i..b {
            stops[k].0 = Some(pa + (pb - pa) * (k - a) as f32 / (b - a) as f32);
        }
        i = b;
    }
    let mut stops: Vec<(f32, (u32, Option<u8>))> = stops.into_iter().map(|(p, c)| (p.unwrap_or(0.0), c)).collect();
    stops.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal));
    Some((stops, looped))
}

fn gradient_sample(stops: Vec<Stop>, looped: bool, space: i32, index: f32) -> Option<String> {
    let mut t = index;
    if looped {
        let lo = stops[0].0.min(0.0);
        let hi = stops[stops.len() - 1].0.max(1.0);
        if hi > lo && (t < lo || t >= hi) {
            t = lo + (t - lo) % (hi - lo);
        }
    }
    // A NaN index matches no stop and gives transparent black (dd.exe).
    if t.is_nan() {
        return Some(hex([0, 0, 0], Some(0)));
    }
    let last = stops.iter().rposition(|s| s.0 <= t);
    let (c0, c1, f) = match last {
        None => (stops[0].1, stops[0].1, 0.0),
        Some(k) if k + 1 >= stops.len() => (stops[k].1, stops[k].1, 0.0),
        Some(k) => {
            let (p0, p1) = (stops[k].0, stops[k + 1].0);
            (stops[k].1, stops[k + 1].1, (t - p0) / (p1 - p0))
        }
    };
    let split = |(rgb, alpha): (u32, Option<u8>)| {
        let [_, r, g, b] = rgb.to_be_bytes();
        ([f32::from(r), f32::from(g), f32::from(b)], f32::from(alpha.unwrap_or(255)))
    };
    let ((rgb0, a0), (rgb1, a1)) = (split(c0), split(c1));
    // Linear channels are single-precision and truncate after a 1e-6 nudge: red to
    // lime at t = 0.8 is exactly 51 in f32, 50.99999 in f64 (dd.exe gives 51).
    let lerp = |x: f32, y: f32| x + (y - x) * f + 1e-6;
    let alpha = channel_trunc(f64::from(lerp(a0, a1)));
    let rgb = if matches!(space, 1..=3) {
        let mut s0 = to_space(space, rgb0.map(f64::from));
        let mut s1 = to_space(space, rgb1.map(f64::from));
        let f = f64::from(f);
        // A colorless end borrows the other end's hue; in HSV a black end borrows its
        // saturation too.
        if space == 1 && (s0[2] == 0.0 || s1[2] == 0.0) {
            let (from, to) = if s0[2] == 0.0 { (s1, &mut s0) } else { (s0, &mut s1) };
            to[0] = from[0];
            to[1] = from[1];
        } else if s0[1] == 0.0 {
            s0[0] = s1[0];
        } else if s1[1] == 0.0 {
            s1[0] = s0[0];
        }
        let mut dh = s1[0] - s0[0];
        if dh >= 180.0 {
            dh -= 360.0;
        } else if dh < -180.0 {
            dh += 360.0;
        }
        let mixed = [s0[0] + dh * f, s0[1] + (s1[1] - s0[1]) * f, s0[2] + (s1[2] - s0[2]) * f];
        from_space(space, mixed).map(channel_round)
    } else {
        [0, 1, 2].map(|c| channel_trunc(f64::from(lerp(rgb0[c], rgb1[c]))))
    };
    Some(hex(rgb, (alpha != 255).then_some(alpha)))
}

fn expand_short(value: u32) -> u32 {
    ((value >> 8) * 17 << 16) | ((value >> 4 & 15) * 17 << 8) | ((value & 15) * 17)
}

fn convert([r, g, b]: [f64; 3], space: i32) -> [f64; 3] {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let chroma = max - min;
    let hue = if chroma == 0.0 {
        0.0
    } else if max == r {
        ((g - b) / chroma).rem_euclid(6.0)
    } else if max == g {
        (b - r) / chroma + 2.0
    } else {
        (r - g) / chroma + 4.0
    } * 60.0;
    let (saturation, value) = match space {
        1 => (if max > 0.0 { chroma / max } else { 0.0 }, max),
        2 => {
            let lightness = (max + min) / 2.0;
            let saturation = if chroma > 0.0 {
                chroma / (1.0 - (2.0 * lightness - 1.0).abs())
            } else {
                0.0
            };
            (saturation, lightness)
        }
        _ => {
            let luma = 0.299 * r + 0.587 * g + 0.114 * b;
            let saturation = if chroma > 0.0 {
                let hue_luma = (luma - min) / chroma;
                let available = if luma < hue_luma {
                    luma / hue_luma
                } else {
                    (1.0 - luma) / (1.0 - hue_luma)
                };
                chroma / available
            } else {
                0.0
            };
            (saturation, luma)
        }
    };
    [hue, saturation * 100.0, value * 100.0]
}
