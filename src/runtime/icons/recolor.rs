//! Colour changes to whole icon files.
//!
//! `ColorTone`, `GrayScale` and friends run their colour maths over every
//! state, direction and frame of an icon, although the caller normally shows
//! one state of it: husking one body recolours a 700-frame file eight times, in
//! six steps each. Two things make that cheap without changing a pixel.
//! A change is a pure function of the pixel, and an icon has few distinct
//! pixels, so each is worked out once and looked up after that. And the same
//! change to the same (immutable, copy-on-write) pixels gives the same icon, so
//! the last results are kept for large icons.
//!
//! `RUSTDREAM_DISABLE=icon_recolor_cache` works every pixel out every time.
use super::{Icon, IconOp, Pixel, blend_icons, decoded_storage_bytes};
use std::collections::VecDeque;
use std::rc::Rc;

/// Smaller icons are quick to work out, and a retired one may be packed only
/// while nothing else holds it (`PixelSlots::pack_retired`, up to 32 KiB).
const KEEP_FROM: usize = 32 << 10;
const KEEP_BYTES: usize = 128 << 20;
const KEEP_RESULTS: usize = 64;

/// One colour change, with everything that decides its result.
#[derive(Clone)]
pub(super) enum Change {
    /// `MapColors`: rows red, green, blue, alpha and the constant.
    Matrix([[f32; 4]; 5]),
    /// `SetIntensity`: factors for red, green and blue.
    Intensity([f32; 3]),
    /// `Blend` with a colour.
    Color(Option<IconOp>, Pixel),
    /// `Blend` with an icon whose lower-left pixel lands at a 0-based x, y.
    Icon(Option<IconOp>, Rc<Icon>, i64, i64),
}

impl PartialEq for Change {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Matrix(a), Self::Matrix(b)) => {
                a.as_flattened().iter().map(|v| v.to_bits()).eq(b.as_flattened().iter().map(|v| v.to_bits()))
            }
            (Self::Intensity(a), Self::Intensity(b)) => a.map(f32::to_bits) == b.map(f32::to_bits),
            (Self::Color(op, color), Self::Color(other_op, other_color)) => op == other_op && color == other_color,
            (Self::Icon(op, icon, x, y), Self::Icon(other_op, other_icon, other_x, other_y)) => {
                op == other_op && Rc::ptr_eq(icon, other_icon) && (x, y) == (other_x, other_y)
            }
            _ => false,
        }
    }
}

impl Change {
    fn apply(&self, icon: &mut Icon, look_up: bool) {
        match self {
            // Transparent pixels are mapped too, keeping their stored RGB: an alpha
            // offset makes them visible (dd.exe, tests/probes_diff/iconops T29).
            Self::Matrix(matrix) => map_pixels(icon, look_up, |pixel| {
                let [r, g, b, a] = pixel.map(f32::from);
                let input = [r, g, b, a, 255.0];
                std::array::from_fn(|channel| {
                    let value: f32 = matrix
                        .iter()
                        .zip(input)
                        .map(|(row, value)| row[channel] * value)
                        .sum();
                    value.round().clamp(0.0, 255.0) as u8
                })
            }),
            Self::Intensity(factors) => map_pixels(icon, look_up, |mut pixel| {
                for (component, k) in pixel.iter_mut().zip(factors) {
                    *component = (f32::from(*component) * k).round().clamp(0.0, 255.0) as u8;
                }
                pixel
            }),
            Self::Color(Some(op), color) => map_pixels(icon, look_up, |mut pixel| {
                op.apply_color(&mut pixel, *color);
                pixel
            }),
            Self::Color(None, _) => {}
            Self::Icon(op, other, x, y) => blend_icons(icon, other, *op, *x, *y),
        }
    }
}

/// Replace every pixel by `change` of it. `look_up` remembers the results of
/// recent pixels; `change` must depend on nothing but its argument.
fn map_pixels(icon: &mut Icon, look_up: bool, change: impl Fn(Pixel) -> Pixel) {
    let tiles = icon.states.iter_mut().flat_map(|state| &mut state.tiles);
    if !look_up {
        for pixel in tiles.flatten() {
            *pixel = change(*pixel);
        }
        return;
    }
    let clear = [0; 4];
    let mut known = [(clear, change(clear)); 256];
    for tile in tiles {
        for pixel in tile {
            let slot = u32::from_le_bytes(*pixel).wrapping_mul(0x9E37_79B1) >> 24;
            let slot = &mut known[slot as usize];
            if slot.0 != *pixel {
                *slot = (*pixel, change(*pixel));
            }
            *pixel = slot.1;
        }
    }
}

struct Kept {
    source: Rc<Icon>,
    change: Change,
    result: Rc<Icon>,
    bytes: usize,
}

/// The last colour changes to large icons, least recently used first. Holding
/// the source keeps its address from being reused by other pixels.
pub(super) struct Recolored {
    enabled: bool,
    limit: usize,
    bytes: usize,
    kept: VecDeque<Kept>,
    pub(super) hits: u64,
}

impl Recolored {
    pub(super) fn from_env() -> Self {
        Self::new(crate::tick_gate::feature_enabled("icon_recolor_cache"), KEEP_BYTES)
    }

    fn new(enabled: bool, limit: usize) -> Self {
        Self { enabled, limit, bytes: 0, kept: VecDeque::new(), hits: 0 }
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &Rc<Icon>> {
        self.kept.iter().flat_map(|kept| [&kept.source, &kept.result])
    }

    /// `source` with `change` made to it.
    pub(super) fn change(&mut self, source: Rc<Icon>, change: Change) -> Rc<Icon> {
        let pixels: usize = source.states.iter().flat_map(|state| &state.tiles).map(Vec::len).sum();
        let keep = self.enabled && pixels * size_of::<Pixel>() > KEEP_FROM;
        if keep && let Some(index) = self.kept.iter()
            .rposition(|kept| Rc::ptr_eq(&kept.source, &source) && kept.change == change)
        {
            self.hits += 1;
            let kept = self.kept.remove(index).expect("the index just found");
            let result = Rc::clone(&kept.result);
            self.kept.push_back(kept);
            return result;
        }
        let mut result = Rc::clone(&source);
        change.apply(Icon::edit(&mut result), self.enabled);
        if keep {
            self.keep(source, change, &result);
        }
        result
    }

    fn keep(&mut self, source: Rc<Icon>, change: Change, result: &Rc<Icon>) {
        // A chain of changes holds each step twice, as a result and as the next
        // source; counting both keeps the real total under the limit.
        let bytes = decoded_storage_bytes(&source) + decoded_storage_bytes(result);
        if bytes > self.limit {
            return;
        }
        while self.bytes > self.limit - bytes || self.kept.len() >= KEEP_RESULTS {
            let oldest = self.kept.pop_front().expect("kept results hold the counted bytes");
            self.bytes -= oldest.bytes;
        }
        self.bytes += bytes;
        self.kept.push_back(Kept { source, change, result: Rc::clone(result), bytes });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::State;

    /// A sheet of frames with the few colours, the clear runs and the coloured
    /// but transparent pixels real sheets have, and one frame of every kind.
    fn sheet(frames: usize) -> Rc<Icon> {
        let mut seed = 0x1234_5678u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let palette: Vec<Pixel> = (0..40).map(|i| {
            let [r, g, b, a] = next().to_le_bytes();
            [r, g, b, [255, 255, 255, a, 0][i % 5]]
        }).collect();
        let mut state = State::new("body".into());
        state.frames = frames;
        for frame in 0..frames {
            state.tiles.push((0..32 * 32).map(|i| match (frame, i % 32) {
                (0, _) => next().to_le_bytes(),
                (_, 8..24) => palette[next() as usize % palette.len()],
                _ => [0; 4],
            }).collect());
        }
        Rc::new(Icon { original: None, reports_zero_size: false, width: 32, height: 32,
            states: vec![state], ref_state: None })
    }

    fn changes(other: &Rc<Icon>) -> Vec<Change> {
        let mut changes = vec![
            Change::Matrix([[0.3, 0.3, 0.3, 0.0], [0.59, 0.59, 0.59, 0.0], [0.11, 0.11, 0.11, 0.0],
                [0.0, 0.0, 0.0, 1.0], [0.0; 4]]),
            Change::Matrix([[255.0 / 67.0, 0.0, 0.0, 0.0], [0.0, 1.7, -0.4, 0.0], [0.2, 0.0, 0.9, 0.0],
                [0.0, 0.1, 0.0, 0.5], [0.05, -0.1, 0.0, 0.25]]),
            Change::Matrix([[f32::NAN; 4]; 5]),
            Change::Matrix([[f32::INFINITY, -1.0, 0.0, 1.0]; 5]),
            Change::Intensity([0.5, 1.3, 9.0]),
            Change::Intensity([0.0, f32::INFINITY, 1.0]),
        ];
        // 4, ICON_AND, is the same operation as 0.
        for function in [0, 1, 2, 3, 5, 6, 7] {
            let op = IconOp::from_function(function);
            for color in [[94, 22, 51, 255], [94, 22, 51, 100], [10, 20, 30, 0]] {
                changes.push(Change::Color(op, color));
            }
            changes.push(Change::Icon(op, Rc::clone(other), 0, 0));
            changes.push(Change::Icon(op, Rc::clone(other), 3, -2));
        }
        changes
    }

    #[test]
    fn looked_up_and_kept_results_are_the_worked_out_pixels() {
        let (source, other) = (sheet(40), sheet(24));
        let before = (*source).clone();
        for change in changes(&other) {
            let plain = Recolored::new(false, KEEP_BYTES).change(Rc::clone(&source), change.clone());
            let mut cache = Recolored::new(true, KEEP_BYTES);
            let first = cache.change(Rc::clone(&source), change.clone());
            let again = cache.change(Rc::clone(&source), change.clone());
            assert!(*first == *plain);
            assert!(Rc::ptr_eq(&first, &again));
            assert_eq!(cache.hits, 1);
            assert!(*source == before, "the source icon changed");
        }
    }

    #[test]
    fn a_kept_result_belongs_to_one_icon_and_one_change() {
        let (source, other) = (sheet(40), sheet(24));
        let mut cache = Recolored::new(true, KEEP_BYTES);
        let all = changes(&other);
        for change in &all {
            cache.change(Rc::clone(&source), change.clone());
        }
        assert_eq!(cache.hits, 0);
        // The same pixels in another allocation are another icon.
        cache.change(Rc::new((*source).clone()), all[0].clone());
        cache.change(Rc::clone(&source), Change::Icon(IconOp::from_function(0), sheet(24), 0, 0));
        assert_eq!(cache.hits, 0);
        cache.change(Rc::clone(&source), all[0].clone());
        assert_eq!(cache.hits, 1);
    }

    #[test]
    fn editing_a_kept_result_leaves_it_alone() {
        let source = sheet(40);
        let mut cache = Recolored::new(true, KEEP_BYTES);
        let change = Change::Intensity([0.5; 3]);
        let mut mine = cache.change(Rc::clone(&source), change.clone());
        Icon::edit(&mut mine).states[0].tiles[3][5] = [1, 2, 3, 4];
        let kept = cache.change(source, change);
        assert_eq!(cache.hits, 1);
        assert!(!Rc::ptr_eq(&mine, &kept));
        assert_ne!(kept.states[0].tiles[3][5], [1, 2, 3, 4]);
    }

    #[test]
    fn small_icons_are_not_kept_and_large_ones_stay_under_the_limit() {
        let mut cache = Recolored::new(true, 4 << 20);
        cache.change(sheet(8), Change::Intensity([0.5; 3]));
        assert!(cache.kept.is_empty());
        for _ in 0..40 {
            cache.change(sheet(40), Change::Intensity([0.5; 3]));
            assert!(cache.bytes <= cache.limit);
            assert_eq!(cache.bytes, cache.kept.iter().map(|kept| kept.bytes).sum::<usize>());
        }
        assert!(cache.kept.len() > 4);
    }
}
