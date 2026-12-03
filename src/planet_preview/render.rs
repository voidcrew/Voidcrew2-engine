//! Draws a finished planet plan. Generation rules and exported settings belong to
//! the scene adapter. Coordinates here are local to the footprint, with north up.
use crate::engine::planet::preview::{Level, Site};
use crate::net::appearance::{ColorValue, MatrixEntry, color_matrix};
use crate::runtime::{Icon, colors};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Component, Path, PathBuf};

mod canvas;
pub(crate) use canvas::{Image, sheet};

type Rgb = [u8; 3];
type Rgba = [u8; 4];
const BACKGROUND: Rgb = [20, 25, 29];
const CAVE: Rgb = [13, 17, 22];
const INK: Rgb = [16, 19, 23];
const PAPER: Rgb = [236, 242, 245];
const ORE: Rgb = [255, 207, 86];
const RIVER: Rgb = [99, 189, 255];
const RUIN: Rgb = [255, 172, 72];
const DOCK: Rgb = [79, 241, 222];
const LINK: Rgb = [249, 246, 152];
const SYMBOLS: &[(&str, Rgb)] = &[
    ("ore", ORE),
    ("river", RIVER),
    ("ruin", RUIN),
    ("dock", DOCK),
    ("flora", [123, 232, 101]),
    ("feature", [220, 221, 234]),
    ("mob", [255, 113, 116]),
    ("spawner", [234, 102, 211]),
    ("megafauna", [255, 64, 82]),
    ("anomaly", [183, 147, 255]),
    ("link", LINK),
];
pub(crate) const LEGEND: &str = "North up. Blue dash = river, gold diamond = ore, orange outline = ruin, turquoise outline = berth. Green = flora, silver = feature, coral = mob, magenta = spawner, red = megafauna, violet = anomaly. Pale yellow cross = level link. Matching numbers in the connection diagram identify both ends of a link.";

fn symbol_color(kind: &str) -> Rgb {
    SYMBOLS
        .iter()
        .find(|(name, _)| *name == kind)
        .map_or(PAPER, |s| s.1)
}

fn rgba(text: &str) -> Option<Rgba> {
    let (color, alpha) = colors::parse(text)?;
    let [_, r, g, b] = color.to_be_bytes();
    Some([r, g, b, alpha.unwrap_or(255)])
}

fn tint(value: &Value) -> Result<ColorValue, String> {
    match value {
        Value::Null => Ok(ColorValue::Plain([255; 4])),
        Value::String(text) if text.is_empty() => Ok(ColorValue::Plain([255; 4])),
        Value::String(text) => rgba(text)
            .map(ColorValue::Plain)
            .ok_or_else(|| format!("unrecognized color {text:?}")),
        Value::Array(values) => {
            let entries = values
                .iter()
                .map(|v| match v {
                    Value::Number(n) => MatrixEntry::Num(n.as_f64().unwrap_or(0.0) as f32),
                    Value::String(s) => MatrixEntry::Color(colors::parse(s).map(|(rgb, alpha)| {
                        let [_, r, g, b] = rgb.to_be_bytes();
                        ([r, g, b], alpha)
                    })),
                    Value::Array(row) => MatrixEntry::Row(
                        row.iter()
                            .map(|n| n.as_f64().unwrap_or(0.0) as f32)
                            .collect(),
                    ),
                    _ => MatrixEntry::Other,
                })
                .collect::<Vec<_>>();
            color_matrix(&entries, [255; 4]).ok_or_else(|| "invalid color matrix".to_string())
        }
        other => Err(format!("unrecognized color {other}")),
    }
}

fn apply_color(src: Rgba, color: ColorValue) -> Rgba {
    match color {
        ColorValue::Plain(mul) => {
            std::array::from_fn(|i| ((u16::from(src[i]) * u16::from(mul[i]) + 127) / 255) as u8)
        }
        ColorValue::Matrix(m) => std::array::from_fn(|i| {
            let mut channel = m[16 + i] * 255.0;
            for j in 0..4 {
                channel += f32::from(src[j]) * m[4 * j + i];
            }
            channel.round().clamp(0.0, 255.0) as u8
        }),
    }
}

struct Tile {
    pixels: Vec<Rgba>,
    average: Rgb,
}

impl Tile {
    fn from_frame(
        (width, height, src): (usize, usize, &[Rgba]),
        scale: usize,
        color: ColorValue,
        turf: bool,
    ) -> Self {
        // The common mineral walls are 40x40, translated by (-4,-4) in game.
        // Preserve their central tile rather than squeezing the extra rim inside it.
        let w = if turf { width.min(32) } else { width };
        let h = if turf { height.min(32) } else { height };
        let mut total = [0u64; 4];
        let mut pixels = Vec::with_capacity(scale * scale);
        for dy in 0..scale {
            for dx in 0..scale {
                let mut sums = [0u64; 4];
                let mut count = 0;
                let x0 = dx * w / scale;
                let y0 = dy * h / scale;
                for y in y0..((dy + 1) * h / scale).max(y0 + 1) {
                    for x in x0..((dx + 1) * w / scale).max(x0 + 1) {
                        let p = apply_color(
                            src[(y + (height - h) / 2) * width + x + (width - w) / 2],
                            color,
                        );
                        for i in 0..3 {
                            sums[i] += u64::from(p[i]) * u64::from(p[3]);
                        }
                        sums[3] += u64::from(p[3]);
                        count += 1;
                    }
                }
                let mut p = [0; 4];
                if sums[3] != 0 {
                    for i in 0..3 {
                        p[i] = (sums[i] / sums[3]) as u8;
                    }
                    p[3] = (sums[3] / count) as u8;
                }
                for i in 0..4 {
                    total[i] += sums[i];
                }
                pixels.push(p);
            }
        }
        let average = std::array::from_fn(|i| (total[i] / total[3].max(1)) as u8);
        Self { pixels, average }
    }
}

pub(crate) struct Atlas {
    root: PathBuf,
    appearances: serde_json::Map<String, Value>,
    scale: usize,
    files: HashMap<String, Icon>,
    cache: HashMap<String, HashMap<String, Option<usize>>>,
    tiles: Vec<Tile>,
    pub warnings: BTreeSet<String>,
}

impl Atlas {
    pub(crate) fn new(root: &Path, appearances: &Value, scale: usize) -> Result<Self, String> {
        if !(1..=32).contains(&scale) {
            return Err("tile scale must be 1..32".into());
        }
        let appearances = appearances
            .as_object()
            .ok_or("expected appearances object keyed by DM path")?
            .clone();
        Ok(Self {
            root: root.to_owned(),
            appearances,
            scale,
            files: HashMap::new(),
            cache: HashMap::new(),
            tiles: Vec::new(),
            warnings: BTreeSet::new(),
        })
    }

    fn load_tile(&mut self, path: &str, requested: &str) -> Result<usize, String> {
        let appearance = self
            .appearances
            .get(path)
            .ok_or_else(|| format!("missing appearance for {path}"))?;
        let file = appearance["icon"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{path} has no icon file"))?;
        let initial = appearance["state"].as_str().unwrap_or("");
        if !self.files.contains_key(file) {
            let relative = PathBuf::from(file.replace('\\', "/"));
            if !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(format!(
                    "{path} icon must be relative to the game, got {file:?}"
                ));
            }
            let disk_path = self.root.join(relative);
            let bytes =
                std::fs::read(&disk_path).map_err(|e| format!("{}: {e}", disk_path.display()))?;
            self.files.insert(
                file.to_owned(),
                Icon::decode(&bytes).map_err(|e| format!("{file}: {e}"))?,
            );
        }
        let icon = &self.files[file];
        let state = if requested.is_empty() {
            initial
        } else {
            requested
        };
        let frame = icon
            .still_frame(state)
            .or_else(|| {
                let frame = icon.still_frame(initial)?;
                self.warnings.insert(format!(
                    "{path}: {file} lacks state {state:?}; using {initial:?}"
                ));
                Some(frame)
            })
            .ok_or_else(|| format!("{path}: {file} has neither state {state:?} nor {initial:?}"))?;
        let color = tint(&appearance["color"]).map_err(|e| format!("{path}: {e}"))?;
        self.tiles.push(Tile::from_frame(
            frame,
            self.scale,
            color,
            path.starts_with("/turf/"),
        ));
        Ok(self.tiles.len() - 1)
    }

    fn tile(&mut self, path: &str, state: &str, required: bool) -> Result<Option<usize>, String> {
        if let Some(index) = self.cache.get(path).and_then(|states| states.get(state)) {
            return Ok(*index);
        }
        let index = match self.load_tile(path, state) {
            Ok(i) => Some(i),
            Err(e) if !required => {
                self.warnings.insert(format!("{e}; using position marker"));
                None
            }
            Err(e) => return Err(e),
        };
        self.cache
            .entry(path.to_owned())
            .or_default()
            .insert(state.to_owned(), index);
        Ok(index)
    }

    fn looks(&mut self, level: &Level) -> Result<Vec<usize>, String> {
        if usize::from(level.width) * usize::from(level.height) != level.cells.len() {
            return Err("cell count differs from level dimensions".into());
        }
        level
            .looks
            .iter()
            .map(|look| {
                self.tile(&look.turf, &look.state, true)?
                    .ok_or_else(|| format!("missing turf sprite {}", look.turf))
            })
            .collect()
    }

    pub(crate) fn level(&mut self, level: &Level) -> Result<Image, String> {
        let side = self.scale;
        let w = usize::from(level.width);
        let h = usize::from(level.height);
        let looks = self.looks(level)?;
        let mut image = Image::new(w * side, h * side, BACKGROUND)?;
        for (i, cell) in level.cells.iter().enumerate() {
            let x = (i % w) * side;
            let y = (h - 1 - i / w) * side;
            let tile = &self.tiles[*looks.get(cell.look).ok_or("cell has unknown look")?];
            image.tile(
                x,
                y,
                side,
                tile,
                Some(if cell.cave { CAVE } else { BACKGROUND }),
            );
            if cell.river {
                image.dash(x, y + side - 1, side, RIVER);
            }
            if cell.ore.is_some() {
                image.symbol(x, y, side, "ore");
            }
        }
        for mark in &level.markers {
            let (x, y) = position(level, mark.x, mark.y, side)?;
            // At large scales the object's frame fits beside its category mark.
            // Tiny overviews keep the exact position legible with symbols alone.
            if side >= 12
                && let Some(id) = self.tile(&mark.path, "", false)?
            {
                image.tile(x, y, side, &self.tiles[id], None);
                image.symbol(x + side * 2 / 3, y, side - side * 2 / 3, mark.kind);
            } else {
                image.symbol(x, y, side, mark.kind);
            }
        }
        for (sites, color) in [(&level.ruins, RUIN), (&level.docks, DOCK)] {
            for site in sites {
                image.footprint(level, site, side, color)?;
            }
        }
        for link in &level.links {
            let (x, y) = position(level, link.x, link.y, side)?;
            image.symbol(x, y, side, "link");
        }
        Ok(image)
    }

    pub(crate) fn connections(&mut self, levels: &[Level]) -> Result<Image, String> {
        if levels.len() < 2 {
            return Err("a connection diagram requires a stack".into());
        }
        let side = self.scale.clamp(2, 4);
        let mut panels = Vec::new();
        for (depth, level) in levels.iter().enumerate() {
            let looks = self.looks(level)?;
            let w = usize::from(level.width);
            let h = usize::from(level.height);
            let mut img = Image::new(w * side, h * side, BACKGROUND)?;
            for (i, cell) in level.cells.iter().enumerate() {
                let rgb = self.tiles[*looks.get(cell.look).ok_or("cell has unknown look")?].average;
                let gray = (u16::from(rgb[0]) + 2 * u16::from(rgb[1]) + u16::from(rgb[2])) / 4;
                img.fill(
                    (i % w) * side,
                    (h - 1 - i / w) * side,
                    side,
                    side,
                    [
                        19 + gray as u8 / 3,
                        24 + gray as u8 / 3,
                        29 + gray as u8 / 3,
                    ],
                );
            }
            panels.push((format!("Depth {}", depth + 1), img));
        }
        let mut label = 1;
        for (depth, level) in levels.iter().enumerate() {
            for link in &level.links {
                if depth + 1 >= levels.len() {
                    return Err("bottom level has an outgoing link".into());
                }
                for d in [depth, depth + 1] {
                    let (x, y) = position(&levels[d], link.x, link.y, side)?;
                    panels[d].1.link_label(x + side / 2, y + side / 2, label);
                }
                label += 1;
            }
        }
        canvas::panels(&panels, levels.len(), false)
    }
}

fn position(l: &Level, x: u16, y: u16, side: usize) -> Result<(usize, usize), String> {
    if x >= l.width || y >= l.height {
        return Err(format!(
            "position ({x},{y}) is outside {}x{}",
            l.width, l.height
        ));
    }
    Ok((usize::from(x) * side, usize::from(l.height - 1 - y) * side))
}
