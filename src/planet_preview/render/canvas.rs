use super::*;

pub(crate) struct Image {
    pub width: usize,
    pub height: usize,
    pixels: Vec<Rgb>,
}

impl Image {
    pub(super) fn new(width: usize, height: usize, fill: Rgb) -> Result<Self, String> {
        let len = width
            .checked_mul(height)
            .filter(|n| *n > 0 && *n <= 96_000_000)
            .ok_or("image must fit within 96 megapixels; reduce scale or sheet panel size")?;
        Ok(Self {
            width,
            height,
            pixels: vec![fill; len],
        })
    }

    pub(crate) fn save(&self, path: &Path) -> Result<(), String> {
        let file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut output = BufWriter::new(file);
        let mut png = png::Encoder::new(&mut output, self.width as u32, self.height as u32);
        png.set_color(png::ColorType::Rgb);
        png.set_depth(png::BitDepth::Eight);
        png.set_compression(png::Compression::Fast);
        png.add_text_chunk("Description".into(), LEGEND.into())
            .map_err(|e| e.to_string())?;
        let mut writer = png.write_header().map_err(|e| e.to_string())?;
        // Stream individually filtered rows, avoiding a second full map allocation.
        let mut stream = writer.stream_writer().map_err(|e| e.to_string())?;
        use std::io::Write;
        for row in self.pixels.chunks_exact(self.width) {
            stream
                .write_all(row.as_flattened())
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        stream.finish().map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
        output
            .flush()
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub(crate) fn thumbnail(&self, max_side: usize) -> Result<Self, String> {
        if max_side == 0 {
            return Err("thumbnail size must be positive".into());
        }
        let longest = self.width.max(self.height);
        let limit = max_side.min(longest);
        let w = (self.width * limit / longest).max(1);
        let h = (self.height * limit / longest).max(1);
        let mut result = Self::new(w, h, BACKGROUND)?;
        if w == self.width && h == self.height {
            result.pixels.copy_from_slice(&self.pixels);
            return Ok(result);
        }
        for y in 0..h {
            for x in 0..w {
                let mut total = [0u64; 3];
                let mut count = 0;
                for sy in y * self.height / h..(y + 1) * self.height / h {
                    for sx in x * self.width / w..(x + 1) * self.width / w {
                        for (sum, ch) in total.iter_mut().zip(self.pixels[sy * self.width + sx]) {
                            *sum += u64::from(ch);
                        }
                        count += 1;
                    }
                }
                result.pixels[y * w + x] = total.map(|v| (v / count) as u8);
            }
        }
        Ok(result)
    }

    fn dot(&mut self, x: isize, y: isize, color: Rgb) {
        if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
            self.pixels[y as usize * self.width + x as usize] = color;
        }
    }

    pub(super) fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: Rgb) {
        let x1 = x.saturating_add(w).min(self.width);
        for row in y..y.saturating_add(h).min(self.height) {
            if x < x1 {
                self.pixels[row * self.width + x..row * self.width + x1].fill(color);
            }
        }
    }

    pub(super) fn tile(
        &mut self,
        x: usize,
        y: usize,
        side: usize,
        tile: &Tile,
        background: Option<Rgb>,
    ) {
        for (row, data) in tile.pixels.chunks_exact(side).enumerate() {
            let start = (row + y) * self.width + x;
            for (dst, p) in self.pixels[start..start + side].iter_mut().zip(data) {
                if p[3] == 255 {
                    *dst = [p[0], p[1], p[2]];
                    continue;
                }
                let bg = background.unwrap_or(*dst);
                let alpha = u32::from(p[3]);
                *dst = std::array::from_fn(|i| {
                    ((u32::from(p[i]) * alpha + u32::from(bg[i]) * (255 - alpha) + 127) / 255) as u8
                });
            }
        }
    }

    pub(super) fn dash(&mut self, x: usize, y: usize, side: usize, color: Rgb) {
        self.fill(x, y, side.div_ceil(3), 1, color);
    }

    pub(super) fn symbol(&mut self, x: usize, y: usize, side: usize, kind: &str) {
        let cx = (x + side / 2) as isize;
        let cy = (y + side / 2) as isize;
        let radius = ((side as isize - 1) / 3).min(4);
        let color = symbol_color(kind);
        if radius == 0 {
            self.dot(cx, cy, color);
            return;
        }
        let active = |dx: isize, dy: isize| {
            if dx.abs() > radius || dy.abs() > radius {
                return false;
            }
            match kind {
                "ore" => dx.abs() + dy.abs() <= radius,
                "flora" => dy == dx.abs() - radius || (dx == 0 && dy >= 0),
                "spawner" => dx.abs().max(dy.abs()) == radius,
                "mob" | "megafauna" => dx.abs() == dy.abs(),
                "link" | "anomaly" => dx == 0 || dy == 0,
                _ => dx.abs() + dy.abs() == radius,
            }
        };
        // One-pixel dark outline makes a point readable on both snow and basalt.
        for dy in -radius - 1..=radius + 1 {
            for dx in -radius - 1..=radius + 1 {
                if active(dx, dy) {
                    self.dot(cx + dx, cy + dy, color);
                } else if active(dx - 1, dy)
                    || active(dx + 1, dy)
                    || active(dx, dy + 1)
                    || active(dx, dy - 1)
                {
                    self.dot(cx + dx, cy + dy, INK);
                }
            }
        }
    }

    pub(super) fn footprint(
        &mut self,
        level: &Level,
        site: &Site,
        side: usize,
        color: Rgb,
    ) -> Result<(), String> {
        let x = usize::from(site.x);
        let top = usize::from(site.y) + usize::from(site.height);
        let w = usize::from(site.width) * side;
        let h = usize::from(site.height) * side;
        if w == 0
            || h == 0
            || x + usize::from(site.width) > usize::from(level.width)
            || top > usize::from(level.height)
        {
            return Err(format!("invalid footprint for {}", site.name));
        }
        let x = x * side;
        let y = (usize::from(level.height) - top) * side;
        let border = side.div_ceil(8).min(w).min(h);
        self.fill(x, y, w, border, color);
        self.fill(x, y + h - border, w, border, color);
        self.fill(x, y, border, h, color);
        self.fill(x + w - border, y, border, h, color);
        Ok(())
    }

    fn text(&mut self, left: usize, top: usize, text: &str, color: Rgb, scale: usize) {
        for (i, ch) in text.bytes().enumerate() {
            let x = left + i * 6 * scale;
            if x + 5 * scale > self.width {
                break;
            }
            for (dy, bits) in glyph(ch.to_ascii_uppercase()).into_iter().enumerate() {
                for dx in 0..5 {
                    if bits & (1 << (4 - dx)) != 0 {
                        self.fill(x + dx * scale, top + dy * scale, scale, scale, color);
                    }
                }
            }
        }
    }

    pub(super) fn link_label(&mut self, x: usize, y: usize, id: usize) {
        let cx = x as isize;
        let cy = y as isize;
        for d in -4isize..=4 {
            self.dot(cx + d, cy, LINK);
            self.dot(cx, cy + d, LINK);
        }
        self.dot(cx, cy, INK);
        let text = id.to_string();
        let width = text.len() * 6 + 3;
        let left = if x + 5 + width <= self.width {
            x + 5
        } else {
            x.saturating_sub(5 + width)
        };
        let top = y.saturating_sub(5).min(self.height.saturating_sub(10));
        self.fill(left, top, width, 10, LINK);
        self.text(left + 2, top + 1, &text, INK, 1);
    }

    fn blit(&mut self, x: usize, y: usize, src: &Image) {
        for (dy, row) in src.pixels.chunks_exact(src.width).enumerate() {
            let start = (y + dy) * self.width + x;
            self.pixels[start..start + src.width].copy_from_slice(row);
        }
    }
}

pub(crate) fn sheet(images: &[(String, Image)], columns: usize) -> Result<Image, String> {
    panels(images, columns, true)
}

pub(super) fn panels(
    images: &[(String, Image)],
    columns: usize,
    legend: bool,
) -> Result<Image, String> {
    if columns == 0 || images.is_empty() {
        return Err("sheet requires images and at least one column".into());
    }
    let columns = columns.min(images.len());
    let rows = images.len().div_ceil(columns);
    let w = images.iter().map(|(_, i)| i.width).max().unwrap();
    let h = images.iter().map(|(_, i)| i.height).max().unwrap();
    let text_scale = if w >= 240 { 2 } else { 1 };
    let gap = 10;
    let cap = 7 * text_scale + 11;
    let width = columns
        .checked_mul(w + gap)
        .and_then(|x| x.checked_add(gap))
        .ok_or("sheet too wide")?;
    let grid = rows
        .checked_mul(h + gap + cap)
        .and_then(|y| y.checked_add(gap))
        .ok_or("sheet too tall")?;
    let per_row = (width.saturating_sub(2 * gap) / 84).max(1);
    let legend_rows = if legend {
        SYMBOLS.len().div_ceil(per_row)
    } else {
        0
    };
    let mut sheet = Image::new(width, grid + legend_rows * 18, BACKGROUND)?;
    for (i, (label, image)) in images.iter().enumerate() {
        let x = gap + (i % columns) * (w + gap);
        let y = gap + (i / columns) * (h + cap + gap);
        sheet.text(x, y + 2, label, PAPER, text_scale);
        sheet.blit(x, y + cap, image);
    }
    if legend {
        for (i, (name, color)) in SYMBOLS.iter().enumerate() {
            let x = gap + (i % per_row) * 84;
            let y = grid + (i / per_row) * 18;
            match *name {
                "ruin" | "dock" => {
                    sheet.fill(x + 1, y + 2, 9, 7, *color);
                    sheet.fill(x + 2, y + 3, 7, 5, BACKGROUND);
                }
                "river" => sheet.fill(x + 1, y + 5, 8, 1, *color),
                _ => sheet.symbol(x, y, 11, name),
            }
            sheet.text(x + 14, y + 2, name, PAPER, 1);
        }
    }
    Ok(sheet)
}

// Five columns by seven rows; captions use ASCII planet, depth and seed labels.
fn glyph(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [14, 17, 17, 31, 17, 17, 17],
        b'B' => [30, 17, 17, 30, 17, 17, 30],
        b'C' => [14, 17, 16, 16, 16, 17, 14],
        b'D' => [30, 17, 17, 17, 17, 17, 30],
        b'E' => [31, 16, 16, 30, 16, 16, 31],
        b'F' => [31, 16, 16, 30, 16, 16, 16],
        b'G' => [14, 17, 16, 23, 17, 17, 15],
        b'H' => [17, 17, 17, 31, 17, 17, 17],
        b'I' => [14, 4, 4, 4, 4, 4, 14],
        b'J' => [7, 2, 2, 2, 18, 18, 12],
        b'K' => [17, 18, 20, 24, 20, 18, 17],
        b'L' => [16, 16, 16, 16, 16, 16, 31],
        b'M' => [17, 27, 21, 21, 17, 17, 17],
        b'N' => [17, 25, 25, 21, 19, 19, 17],
        b'O' => [14, 17, 17, 17, 17, 17, 14],
        b'P' => [30, 17, 17, 30, 16, 16, 16],
        b'Q' => [14, 17, 17, 17, 21, 18, 13],
        b'R' => [30, 17, 17, 30, 20, 18, 17],
        b'S' => [15, 16, 16, 14, 1, 1, 30],
        b'T' => [31, 4, 4, 4, 4, 4, 4],
        b'U' => [17, 17, 17, 17, 17, 17, 14],
        b'V' => [17, 17, 17, 17, 17, 10, 4],
        b'W' => [17, 17, 17, 21, 21, 27, 17],
        b'X' => [17, 17, 10, 4, 10, 17, 17],
        b'Y' => [17, 17, 10, 4, 4, 4, 4],
        b'Z' => [31, 1, 2, 4, 8, 16, 31],
        b'0' => [14, 17, 19, 21, 25, 17, 14],
        b'1' => [4, 12, 4, 4, 4, 4, 14],
        b'2' => [14, 17, 1, 2, 4, 8, 31],
        b'3' => [30, 1, 1, 14, 1, 1, 30],
        b'4' => [2, 6, 10, 18, 31, 2, 2],
        b'5' => [31, 16, 16, 30, 1, 1, 30],
        b'6' => [14, 16, 16, 30, 17, 17, 14],
        b'7' => [31, 1, 2, 4, 8, 8, 8],
        b'8' => [14, 17, 17, 14, 17, 17, 14],
        b'9' => [14, 17, 17, 15, 1, 1, 14],
        b'-' => [0, 0, 0, 31, 0, 0, 0],
        b'_' => [0, 0, 0, 0, 0, 0, 31],
        b'/' => [1, 1, 2, 4, 8, 16, 16],
        b'.' => [0, 0, 0, 0, 0, 0, 4],
        b':' => [0, 4, 0, 0, 4, 0, 0],
        b' ' => [0; 7],
        _ => [14, 17, 1, 2, 4, 0, 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::planet::preview::{Cell, Link, Look, Marker};
    use serde_json::json;

    fn fixture(scale: usize) -> (Atlas, Level) {
        let appearances = json!({
            "/turf/a":{"icon":"tests/probes_diff/iconops/variants.dmi","state":"","color":null},
            "/turf/b":{"icon":"tests/probes_diff/iconops/variants.dmi","state":"","color":"#00ffff"}
        });
        let atlas = Atlas::new(Path::new(env!("CARGO_MANIFEST_DIR")), &appearances, scale).unwrap();
        let level = Level {
            width: 3,
            height: 2,
            looks: vec![
                Look {
                    turf: "/turf/a".into(),
                    state: "".into(),
                },
                Look {
                    turf: "/turf/b".into(),
                    state: "walk".into(),
                },
            ],
            cells: vec![
                Cell::default(),
                Cell::default(),
                Cell::default(),
                Cell {
                    look: 1,
                    ..Default::default()
                },
                Cell::default(),
                Cell::default(),
            ],
            ..Default::default()
        };
        (atlas, level)
    }

    #[test]
    fn generated_state_selects_first_south_frame_and_grid_is_north_up() {
        let (mut atlas, level) = fixture(2);
        let img = atlas.level(&level).unwrap();
        assert_eq!((img.width, img.height), (6, 4));
        // The north-west cell uses frame one of the four-direction "walk" state.
        assert_eq!(img.pixels[0], [0, 20, 10]);
        assert_eq!(img.pixels[2], [20, 10, 5]);
        assert_eq!(img.pixels[2 * img.width], [20, 10, 5]);
        assert!(atlas.warnings.is_empty());
    }

    #[test]
    fn outlines_cover_exact_tiles_and_points_have_distinct_symbols() {
        let (mut atlas, mut level) = fixture(8);
        level.ruins.push(Site {
            name: "test ruin".into(),
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        });
        level.docks.push(Site {
            name: "test berth".into(),
            x: 2,
            y: 1,
            width: 1,
            height: 1,
        });
        level.markers.push(Marker {
            kind: "mob",
            x: 2,
            y: 0,
            ..Default::default()
        });
        level.cells[4].ore = Some(0);
        level.cells[3].river = true;
        let img = atlas.level(&level).unwrap();
        let at = |x: usize, y: usize| img.pixels[y * img.width + x];
        for (x, y) in [(0, 8), (15, 8), (0, 15), (15, 15)] {
            assert_eq!(at(x, y), RUIN);
        }
        assert_eq!(at(8, 12), [20, 10, 5]);
        assert_eq!(at(16, 0), DOCK);
        assert_eq!(at(12, 4), ORE);
        assert_eq!(at(0, 7), RIVER);
        assert_eq!(at(20, 12), symbol_color("mob"));
    }

    #[test]
    fn connection_panel_marks_both_ends_of_each_link() {
        let (mut atlas, mut upper) = fixture(4);
        let lower = upper.clone();
        upper.links.push(Link {
            x: 1,
            y: 0,
            path: "stairs".into(),
        });
        let img = atlas.connections(&[upper, lower]).unwrap();
        let (panel_w, gap) = (12, 10);
        let top = gap + 18; // caption height at the tiny panel size
        let scan = |x: usize| (top..top + 8).any(|y| img.pixels[y * img.width + x] == LINK);
        assert!(scan(gap + 6));
        assert!(scan(gap + panel_w + gap + 6));
        let thumb = img.thumbnail(8).unwrap();
        assert_eq!(thumb.width, 8);
        assert!(thumb.height > 0 && thumb.height <= 8);
    }
}
