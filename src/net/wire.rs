//! VM-derived desktop wire snapshot.
//!
//! This module reads the modular VM's map, objects and atom variables and
//! turns them into the plaintext s2c bodies stock DreamSeeker expects. The
//! captured minimal-world bodies in `world.rs` are kept only as appearance
//! templates and as regression fixtures; no world content is replayed here.

mod extent;
mod field_plan;
pub(crate) use field_plan::AppearanceFieldSchema;
pub(super) use field_plan::{AppearanceFieldPlan, PreparedAppearanceFields, PreparedAppearanceSource};

use std::collections::{BTreeMap, HashMap, HashSet};

use super::appearance::{
    appearance, color_matrix, short_label, sort_layered, AppearanceParams, AppearanceRecord,
    AppearanceVars, ColorValue, FilterRecord, MatrixEntry, Pointer, IDENTITY_COLOR_MATRIX,
    IDENTITY_TRANSFORM,
};
use super::bytes::Writer;
use super::ids::{AppidAllocator, ObjectIndex, Table, WireRefs};
use super::server::ResourceFile;
use super::world;
use crate::format::MobVision;
use crate::runtime::{class_default_value, text_macro_bytes, AppearanceBits, Val, Vm, APPEARANCE};

#[path = "particles.rs"]
pub(super) mod particles;

pub const DIR_NORTH: u8 = 1;
pub const DIR_SOUTH: u8 = 2;
pub const DIR_EAST: u8 = 4;
pub const DIR_WEST: u8 = 8;
pub const DIR_NORTHEAST: u8 = DIR_NORTH | DIR_EAST;
pub const DIR_SOUTHEAST: u8 = DIR_SOUTH | DIR_EAST;
pub const DIR_NORTHWEST: u8 = DIR_NORTH | DIR_WEST;
pub const DIR_SOUTHWEST: u8 = DIR_SOUTH | DIR_WEST;
pub const ALL_DIRS: [u8; 8] = [
    DIR_NORTH, DIR_SOUTH, DIR_EAST, DIR_WEST,
    DIR_NORTHEAST, DIR_SOUTHEAST, DIR_NORTHWEST, DIR_SOUTHWEST,
];

/// `world.map_format` constants as stored in the DMB tail.
#[cfg(test)]
pub const MAP_TOPDOWN: u16 = 0;
pub const MAP_ISOMETRIC: u16 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct VisualKey {
    kind: u8,
    name: Vec<u8>,
    icon: u32,
    icon_state: String,
    dir: u8,
    layer_bits: u32,
    extra: VisualExtra,
    /// Overlay then underlay appids (with a separator), so atoms that differ
    /// only in their overlays get their own appearance.
    layered: Vec<u32>,
}

/// An atom's overlay and underlay `(appid, layer)` lists for its record.
#[derive(Clone, Debug, Default)]
struct Layered {
    over: Vec<(u32, f32)>,
    under: Vec<(u32, f32)>,
}

impl Layered {
    fn key(&self) -> Vec<u32> {
        let mut out: Vec<u32> = self.over.iter().map(|e| e.0).collect();
        if !self.under.is_empty() {
            out.push(u32::MAX);
            out.extend(self.under.iter().map(|e| e.0));
        }
        out
    }
}

/// Appearance fields beyond the visual basics that still change the body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct VisualExtra {
    suffix: String,
    /// The atom's own `text`; empty means the derived label.
    text: String,
    opaque: bool,
}

#[derive(Clone, Debug)]
pub struct WireObject {
    pub pixel: [i16; 4],
    pub object_id: u32,
    pub appid: u32,
    pub x: u16,
    pub y: u16,
    pub z: u16,
    pub dir: u8,
    pub kind: u8,
    /// Wire record id in this atom's table (mob or obj), from `WireWorld::refs`.
    pub reference: u32,
    /// Monotonic generation key paired with `reference` in inview records.
    pub key: u16,
}

/// Viewport geometry for one client. The DMB supplies the boot defaults, but
/// Base post-refresh `0x003e` overscan margins: `[left, bottom, right, top]`.
pub const BASE_MARGIN: [u16; 4] = [2, 2, 2, 2];

/// Stock DD's per-side `0x003e` overscan margin for client pixel offsets
/// (`pixel_x + pixel_w` on X, `pixel_y + pixel_z` on Y) and active client
/// animation endpoints. Each side grows immediately to `2 + ceil(dist / tile)`
/// and shrinks only when the needed margin falls at least two tiles below the
/// current one (one-tile hysteresis per side).
pub fn overscan_margin(
    current: [u16; 4],
    tile_w: u16,
    tile_h: u16,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
) -> [u16; 4] {
    let tw = i32::from(tile_w.max(1));
    let th = i32::from(tile_h.max(1));
    let tiles = |dist: i32, size: i32| -> u16 {
        if dist <= 0 { 0 } else { ((dist + size - 1) / size).min(128) as u16 }
    };
    let need = [
        BASE_MARGIN[0].saturating_add(tiles((-min_x).max(0), tw)),
        BASE_MARGIN[1].saturating_add(tiles((-min_y).max(0), th)),
        BASE_MARGIN[2].saturating_add(tiles(max_x.max(0), tw)),
        BASE_MARGIN[3].saturating_add(tiles(max_y.max(0), th)),
    ];
    let mut out = current;
    for i in 0..4 {
        if need[i] > current[i] || current[i].saturating_sub(need[i]) >= 2 {
            out[i] = need[i];
        }
    }
    out
}

/// TG changes `client.view` at runtime (square/widescreen and zoom), so the wire
/// bodies that depend on view size take this explicitly instead of reading the
/// snapshot's baked-in dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub view_w: u16,
    pub view_h: u16,
    pub win_w: u16,
    pub win_h: u16,
    /// Per-side post-refresh overscan margins `[left, bottom, right, top]`.
    pub margin: [u16; 4],
}

impl Viewport {
    /// Stock derives the wire extents from the client's view diameter: the
    /// displayed view adds two tiles and the window adds ten.
    pub fn from_view(view_w: u16, view_h: u16) -> Self {
        Self {
            view_w: view_w.saturating_add(2),
            view_h: view_h.saturating_add(2),
            win_w: view_w.saturating_add(10),
            win_h: view_h.saturating_add(10),
            margin: BASE_MARGIN,
        }
    }

    pub fn with_margin(mut self, margin: [u16; 4]) -> Self {
        self.margin = margin;
        self
    }

    fn extra_x(&self) -> u16 {
        self.margin[0].saturating_add(self.margin[2]).saturating_sub(2)
    }

    fn extra_y(&self) -> u16 {
        self.margin[1].saturating_add(self.margin[3]).saturating_sub(2)
    }

    pub fn live_view_w(&self) -> u16 {
        self.view_w.saturating_add(self.extra_x())
    }

    pub fn live_view_h(&self) -> u16 {
        self.view_h.saturating_add(self.extra_y())
    }

    /// Expanded window sent in the second `0x003e`, which is also the footprint
    /// armed by the following `0x0061`.
    fn cache(&self) -> (u16, u16) {
        (self.win_w.saturating_add(self.extra_x()), self.win_h.saturating_add(self.extra_y()))
    }
}

use super::snapshot::{AreaAppids, LevelGrid, Looks, Shared};

#[derive(Clone, Debug)]
pub struct WireWorld {
    pub width: u16,
    pub height: u16,
    pub depth: u16,
    pub win_w: u16,
    pub win_h: u16,
    pub view_w: u16,
    pub view_h: u16,
    /// Live `world.name`, sent by the `0x0072` world-info frame.
    pub world_name: String,
    /// `world.tick_lag` in milliseconds, the first word of `0x0037`.
    pub tick_ms: u32,
    /// Per-level VM turf object id (row-major `y * width + x`); `u32::MAX` means
    /// no turf. An empty inner `Vec` represents a uniform all-zero level.
    pub turf_ids: LevelGrid,
    /// Per-level appearance id (row-major `y * width + x`). `0` is the implicit
    /// default turf; no cell uses the `0xffff` sentinel in a normal map cache.
    /// An empty inner `Vec` represents a uniform all-zero level.
    pub turf_appids: LevelGrid,
    /// Per-level compact area index (row-major `y * width + x`), matching the
    /// first word of an `area_appids` binding. `0` is the implicit default area
    /// and `0xffff` means no area. An empty inner `Vec` represents a uniform
    /// all-zero level.
    pub turf_area_index: LevelGrid,
    /// `(compact area index, appearance id)` bindings sent by `0x0020`.
    pub area_appids: Shared<AreaAppids>,
    /// Compact area index (the area's wire id) per VM area object.
    pub area_index: HashMap<u32, u32>,
    /// Every map movable on a turf, keyed by VM object id. The boot preview
    /// player is kept in `player` instead.
    pub objects: ObjectIndex,
    /// The boot snapshot's preview mob. Its mob-table ref is 0, which the
    /// single-client captures use for the self record. Live clients bind their
    /// own `client.mob` and carry its ref in their `SelfRec`.
    pub player: WireObject,
    /// The boot preview's appearance. Live frames name each client's own
    /// identity appid instead; this stays with the captured scene for tests.
    #[allow(dead_code)]
    pub base_appid: u32,
    /// Player appearance id for each of the four BYOND directions.
    pub player_apps: Shared<HashMap<u8, u32>>,
    pub client_appid: u32,
    /// Every appearance body the scene can reference, by id.
    pub appearances: Looks,
    /// The server's single appearance-id allocator (boot, HUD, client verb
    /// refreshes and journaled map changes all draw from it).
    pub appids: AppidAllocator,
    /// Record refs and generation keys per atom table.
    pub refs: WireRefs,
    /// Current appearance id per VM turf/area object.
    pub visual_appids: HashMap<u32, u32>,
    /// Projection reported by `0x0007`'s eye block. This is the wire camera
    /// mode, not the DM `world.map_format` constant.
    pub view_mode: u8,
    /// Raw `world.icon_size` components sent by `0x00c8`.
    pub tile_w: u16,
    pub tile_h: u16,
    /// Raw `world.map_format` constant sent by `0x00c8`. Tiled icons use
    /// `0x8000`.
    pub map_format: u16,
    /// The eye's `glide_size` (TG: 8.0, minimal world: 0.0).
    pub glide_size: f32,
    /// The mob's `sight` mask (minimal world: 0, stock TG: 0x3c).
    pub sight: u32,
    /// The mob's `see_in_dark`, the vision block's first payload byte.
    pub see_in_dark: u8,
    /// The mob's `see_invisible`, the vision block's second payload byte.
    pub see_invisible: u8,
    /// The player's `appearance_flags` for the initial frame: the same word its
    /// `0x0026` record carries (minimal world 0x86, stock TG 0x60200000).
    pub eye_flags: u32,
    /// VM appearance value -> appid of its current overlay body and the value's
    /// layer (see `LiveOverlays`). A body that named an undeclared icon is not
    /// kept here, so the value is rebuilt once the ordinal arrives.
    pub layered_appids: HashMap<u32, (u32, f32)>,
    /// The appid an overlay value's last body went out under while it missed
    /// a run-time icon ordinal. Both value indices are weak hints.
    pub layered_missed: HashMap<u32, u32>,
    overlays: OverlayOwners,
    /// Geometry only needed by the VM-side object index writer.
    draw_geometry: extent::DrawGeometry,
}

#[derive(Clone, Debug, Default)]
struct OverlayOwners {
    // Binding -> VM lookup keys; forgotten before an ID can be reused.
    aliases: HashMap<u32, Vec<u32>>,
    // Additional descriptors of a shared body can miss different resources.
    // Keep a single repair marker for probes that didn't get a lookup key.
    unindexed_missed: HashSet<u32>,
    // One edge per distinct dynamic member, independent of how many atoms
    // currently share this exact encoded parent.
    members: HashMap<u32, Vec<u32>>,
    // A raw parent body can be held between building it and interning or
    // publishing it. One owner per ID spans that entire publication.
    building: HashSet<u32>,
}

/// Pending rectangle rows, keyed by stable one-based tile coordinates. A scene
/// only resolves the bits covered by an actual viewport.
#[derive(Default)]
pub(super) struct PendingTiles {
    // (pending cells, cells needing a live look even if a prototype is cached)
    rows: HashMap<(u16, u16, u16), (u64, u64)>,
    pub looks: HashMap<(crate::engine::level::LookKey, u64), u32>,
}
impl PendingTiles {
    pub fn mark(&mut self, z: u16, x: u16, y: u16, w: u16, h: u16) {
        for row in y..y + h {
            for chunk in (x - 1) / 64..=(x + w - 2) / 64 {
                let start = (x - 1).saturating_sub(chunk * 64);
                let end = (x + w - 2 - chunk * 64).min(63);
                self.rows.entry((z, row, chunk)).or_default().0 |=
                    (u64::MAX << start) & (u64::MAX >> (63 - end));
            }
        }
    }
    pub fn any(&self) -> bool { !self.rows.is_empty() }
    pub fn mark_liquid(&mut self, z: u16, x: u16, y: u16) {
        let row = self.rows.entry((z, y, (x - 1) / 64)).or_default();
        row.0 |= 1u64 << ((x - 1) % 64);
    }
    pub fn mark_chunk_mask(&mut self, z: u16, cx: u16, cy: u16, w: u16, h: u16, bits: [u64; 4]) {
        let base_x = cx.saturating_mul(16);
        let base_y = cy.saturating_mul(16);
        if base_x >= w || base_y >= h {
            return;
        }
        let valid_w = w.saturating_sub(base_x).min(16);
        let clip = if valid_w == 16 { 0xFFFFu64 } else { (1u64 << valid_w) - 1 };
        let word_chunk = cx / 4;
        let shift = u32::from(cx % 4) * 16;
        for ly in 0..16usize {
            let y = base_y + ly as u16 + 1;
            if y > h {
                break;
            }
            let row_bits = ((bits[ly / 4] >> ((ly % 4) * 16)) & 0xFFFF) & clip;
            if row_bits != 0 {
                self.rows.entry((z, y, word_chunk)).or_default().0 |= row_bits << shift;
            }
        }
    }
    pub fn mark_visual(&mut self, z: u16, x: u16, y: u16) {
        let row = self.rows.entry((z, y, (x - 1) / 64)).or_default();
        let bit = 1u64 << ((x - 1) % 64);
        row.0 |= bit;
        row.1 |= bit;
    }

    /// Drain only the set bits in a zero-based wire viewport, in row order.
    pub fn drain_view(&mut self, z: u16, x: u16, y: u16, w: u16, h: u16) -> Vec<(u32, bool)> {
        let mut cells = Vec::new();
        if w == 0 || h == 0 { return cells; }
        let right = x + w - 1;
        for cy in y..y + h {
            for chunk in x / 64..=right / 64 {
                let key = (z + 1, cy + 1, chunk);
                let Some(row) = self.rows.get_mut(&key) else { continue };
                let start = x.saturating_sub(chunk * 64);
                let end = (right - chunk * 64).min(63);
                let mut bits = row.0 & (u64::MAX << start) & (u64::MAX >> (63 - end));
                let exact = row.1;
                row.0 &= !bits;
                row.1 &= !bits;
                if row.0 == 0 { self.rows.remove(&key); }
                while bits != 0 {
                    let bit = bits.trailing_zeros() as u16;
                    bits &= bits - 1;
                    let turf = crate::engine::tiles::tile_id(chunk * 64 + bit + 1, cy + 1, z + 1);
                    cells.push((turf, exact & (1u64 << bit) != 0));
                }
            }
        }
        cells
    }
    #[cfg(test)]
    fn take(&mut self, z: u16, x: u16, y: u16) -> bool {
        !self.drain_view(z-1, x-1, y-1, 1, 1).is_empty()
    }
}

#[test]
fn deferred_visuals_overlap_a_replacement_and_cross_a_view_edge() {
    let mut pending = PendingTiles::default();
    pending.mark(2, 63, 5, 4, 1);
    pending.mark_visual(2, 64, 5);
    pending.mark_visual(2, 64, 5);
    let cells = pending.drain_view(1, 63, 4, 2, 1);
    assert_eq!(cells, vec![(crate::engine::tiles::tile_id(64, 5, 2), true),
                           (crate::engine::tiles::tile_id(65, 5, 2), false)]);
    assert!(pending.take(2, 63, 5));
    assert!(pending.take(2, 66, 5));
    assert!(!pending.any());
}

#[test]
fn pending_rectangles_merge_bits_and_preserve_other_levels() {
    let mut tiles = PendingTiles::default();
    tiles.mark(1, 63, 3, 4, 2);
    tiles.mark(1, 64, 4, 2, 1);
    tiles.mark(2, 64, 4, 1, 1);
    assert!(!tiles.take(1, 62, 4));
    for y in 3..5 {
        for x in 63..67 {
            assert!(tiles.take(1, x, y));
            assert!(!tiles.take(1, x, y));
        }
    }
    assert!(tiles.any());
    assert!(tiles.take(2, 64, 4));
    assert!(!tiles.any());
}

/// The typed value DD writes for an explicit `client.eye` map record.
/// The tag is the eye atom's DM value tag: 2 for an obj, 3 for a mob
/// (byond-re 101e4d00, 101d8480).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EyeRef {
    pub tag: u8,
    pub reference: u32,
}

/// The eye/vision values a `0x0007` frame carries.
#[derive(Clone, Copy, Default)]
pub struct EyeState {
    pub eye_flags: u32,
    pub see_in_dark: u8,
    pub see_invisible: u8,
    /// `client.mob`'s sight word: `sight` (0..=65535) in the low 16 bits,
    /// `see_infrared` at bit 16.
    pub sight: u32,
    pub view_mode: u8,
    pub glide_size: f32,
    /// `client.pixel_x`, `pixel_y`, `pixel_w`, `pixel_z`: the vision block's
    /// view offset (sub 0x10 carries x/y, sub 0x20 all four).
    pub pixel: [i16; 4],
    /// Typed wire ref of `client.eye` when it differs from `client.mob`. DD
    /// writes `tag`/`reference` as the kind-0 descriptor's typed value; the VM
    /// object id is only a fallback for an eye with no map record. Vision
    /// diffs ignore it.
    pub eye_ref: Option<EyeRef>,
    /// A turf eye has a map cell rather than a movable record. Preserve its
    /// coordinates for the map publisher when it chooses the self-record look.
    pub turf_eye: Option<(u16, u16, u16)>,
}

// Map captures include this text in their per-link cache checkpoints. Preserve
// existing checkpoints for ordinary eyes and expose the projected cell for turf eyes.
impl std::fmt::Debug for EyeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut state = f.debug_struct("EyeState");
        state.field("eye_flags", &self.eye_flags)
            .field("see_in_dark", &self.see_in_dark)
            .field("see_invisible", &self.see_invisible)
            .field("sight", &self.sight)
            .field("view_mode", &self.view_mode)
            .field("glide_size", &self.glide_size)
            .field("pixel", &self.pixel)
            .field("eye_ref", &self.eye_ref);
        if let Some(cell) = self.turf_eye {
            state.field("turf_eye", &cell);
        }
        state.finish()
    }
}

impl PartialEq for EyeState {
    fn eq(&self, other: &Self) -> bool {
        self.eye_flags == other.eye_flags
            && self.see_in_dark == other.see_in_dark
            && self.see_invisible == other.see_invisible
            && self.sight == other.sight
            && self.view_mode == other.view_mode
            && self.glide_size.to_bits() == other.glide_size.to_bits()
            && self.pixel == other.pixel
    }
}

/// How the self record is written in a `0x0007` object-array tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelfRecordMode {
    /// The full positioned record: the named atom still has a map appearance
    /// (the mob on a turf, or a different mob used as `client.eye`).
    Full,
    /// A bare `new` record, which replaces the positioned one without drawing
    /// an atom that just left the map. Sent once when `client.mob` moves into a
    /// container's `.contents` (dd.exe transit-tube capture).
    BareNew,
    /// No self record at all: a contained mob with no mapped eye mob, or an
    /// eye atom whose appearance is carried by `0x0008`.
    Empty,
}

/// What the engine last sent one client in the vision part of `0x0007`
/// (flag 0x20 and the 0x80 sub-block). DD keeps this per link and diffs the
/// client's mob against it on every map tick, so a mid-session change of
/// `sight`, `see_in_dark`, `see_invisible` or `client.pixel_*` goes out in the
/// next `0x0007`, with or without movement (byond-re 101e4d00, reset in
/// ClearLink 101c7f60). A new mob does not reset it; its values are diffed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VisionSent {
    sight: u32,
    see_in_dark: u8,
    see_invisible: u8,
    /// `None` until the first frame: a new link marks the pixel offset dirty.
    pixel: Option<[i16; 4]>,
    /// Force bits a fresh link sets: 1 sight, 2 see_in_dark, 4 see_invisible.
    force: u8,
}

impl Default for VisionSent {
    fn default() -> Self {
        Self::fresh()
    }
}

impl VisionSent {
    /// The state of a new link: sight 0, see_in_dark 2, see_invisible 0, with
    /// all three forced so the first frame carries each of them.
    pub fn fresh() -> Self {
        Self { sight: 0, see_in_dark: 2, see_invisible: 0, pixel: None, force: 7 }
    }

    /// The fields of `eye` the next `0x0007` must carry.
    pub fn delta(&self, eye: &EyeState) -> VisionDelta {
        VisionDelta {
            sight: (self.force & 1 != 0 || self.sight != eye.sight).then_some(eye.sight),
            see_in_dark: (self.force & 2 != 0 || self.see_in_dark != eye.see_in_dark)
                .then_some(eye.see_in_dark),
            see_invisible: (self.force & 4 != 0 || self.see_invisible != eye.see_invisible)
                .then_some(eye.see_invisible),
            pixel: (self.pixel != Some(eye.pixel)).then_some(eye.pixel),
            bounds: false,
            view_origin_sent: None,
            position_sent: None,
            force_eye: false,
            area_changed: false,
        }
    }

    /// Record that `delta` went out.
    pub fn commit(&mut self, delta: &VisionDelta) {
        if let Some(sight) = delta.sight {
            self.sight = sight;
            self.force &= !1;
        }
        if let Some(v) = delta.see_in_dark {
            self.see_in_dark = v;
            self.force &= !2;
        }
        if let Some(v) = delta.see_invisible {
            self.see_invisible = v;
            self.force &= !4;
        }
        if let Some(pixel) = delta.pixel {
            self.pixel = Some(pixel);
        }
    }
}

/// The vision fields one `0x0007` carries; `None` leaves a field out.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VisionDelta {
    /// Flag 0x20 (u8) below 0x100, else sub 0x04 (u32).
    pub sight: Option<u32>,
    /// Sub 0x01.
    pub see_in_dark: Option<u8>,
    /// Sub 0x02.
    pub see_invisible: Option<u8>,
    /// Subs 0x10 (x, y) and 0x20 (x, y, w, z).
    pub pixel: Option<[i16; 4]>,
    /// Sub 0x40, the eye bounds; only in a frame with the eye block.
    pub bounds: bool,
    /// The view origin this client was last sent. A movement frame adds
    /// 0x08/0x10 for an axis whose origin differs (dd.exe, the
    /// `check_vision.py` walk: 0x0b frames once the origin leaves 0).
    pub view_origin_sent: Option<(u16, u16)>,
    /// The tile pair the previous `0x0007` named. DD compares x and y against
    /// it for the 0x02/0x04 axis bits, independently of `dir` (101e4d00).
    pub position_sent: Option<(u16, u16)>,
    /// Force the `0x02 | 0x04` eye coordinates and eye descriptor even when
    /// `(x, y)` matches `position_sent` (used on viewport resize `0x003e`).
    pub force_eye: bool,
    /// Flag `0x40`: the eye moved onto a turf in a different area than the
    /// last area sent to this client.
    pub area_changed: bool,
}

impl VisionDelta {
    pub fn is_empty(&self) -> bool {
        self.sight.is_none() && self.see_in_dark.is_none() && self.see_invisible.is_none()
            && self.pixel.is_none() && !self.bounds
    }

    /// The `0x0007` flag bits this delta adds (0x20, 0x40, 0x80).
    fn flags(&self) -> u8 {
        let narrow = self.sight.is_some_and(|s| s < 0x100);
        (if narrow { 0x20 } else { 0 })
            | (if self.area_changed { 0x40 } else { 0 })
            | (if self.sub() != 0 { 0x80 } else { 0 })
    }

    fn sub(&self) -> u8 {
        let wide = self.sight.is_some_and(|s| s >= 0x100);
        let mut sub = 0;
        if self.see_in_dark.is_some() { sub |= 0x01; }
        if self.see_invisible.is_some() { sub |= 0x02; }
        if wide { sub |= 0x04; }
        if self.pixel.is_some() { sub |= 0x30; }
        if self.bounds { sub |= 0x40; }
        sub
    }

    /// Flag 0x20's payload: the sight byte, when it fits one.
    fn write_sight(&self, w: &mut Writer) {
        if let Some(sight) = self.sight.filter(|&s| s < 0x100) {
            w.u8(sight as u8);
        }
    }

    /// The 0x80 sub-block, `bounds` being the eye bounds' far corner.
    fn write_sub(&self, w: &mut Writer, bounds: (u16, u16)) {
        let sub = self.sub();
        if sub == 0 {
            return;
        }
        w.u8(sub);
        if let Some(v) = self.see_in_dark { w.u8(v); }
        if let Some(v) = self.see_invisible { w.u8(v); }
        if let Some(sight) = self.sight.filter(|&s| s >= 0x100) { w.u32le(sight); }
        if let Some([px, py, pw, pz]) = self.pixel {
            w.u16le(px as u16).u16le(py as u16);
            w.u16le(px as u16).u16le(py as u16).u16le(pw as u16).u16le(pz as u16);
        }
        if self.bounds {
            w.u16le(0).u16le(0).u16le(bounds.0).u16le(bounds.1);
        }
    }
}

/// One live `/client/screen` entry, ready for an `0x0076` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireHudPlacement {
    /// VM object this placement tracks. Runtime `flick()` targets name it.
    pub object_id: u32,
    /// Stable inview record id, allocated after the snapshot's map objects.
    pub ref_id: u32,
    /// Generation key published alongside `ref_id` in boot `0x0008`.
    pub key: u16,
    pub ver: u16,
    pub appid: u32,
    /// Wire atom kind used by `0x00c7`/`0x006c`: 1 turf, 2 obj, 3 mob, 4 area.
    pub kind: u8,
    /// Resource ordinal of this placement's current icon, reused by `0x006c`.
    pub icon: u32,
}

impl WireHudPlacement {
    /// `op` is 2 for an initial add and 3 for a later update. The end offset
    /// is cumulative from the body start, not relative to the record.
    fn append_body(&self, w: &mut Writer, op: u8) {
        let start = w.len();
        w.u8(op).u16le(0).u8(2).u32le(self.ref_id).u16le(self.ver).u32le(self.appid);
        let end = w.len() as u16;
        w.buf[start + 1..start + 3].copy_from_slice(&end.to_le_bytes());
    }

    #[cfg(test)]
    pub(crate) fn body(&self, op: u8) -> Vec<u8> {
        let mut w = Writer::with_capacity(14);
        self.append_body(&mut w, op);
        w.into_vec()
    }
}

/// Per-client HUD appearances and the frames that place them in screen order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WireHud {
    pub appearances: Vec<(u32, Vec<u8>)>,
    pub placements: Vec<WireHudPlacement>,
}

/// Reverse lookup for refs DreamSeeker echoes in click and verb input, keyed
/// by table: an obj and a mob can share a ref number. Built per command from
/// what that connection actually holds, so a client can only name atoms it was
/// sent (see `Server::resolve_ref`).
pub type WireRefMap = HashMap<(Table, u32), u32>;

fn append_removal(w: &mut Writer, position: usize) {
    let start = w.len();
    w.u8(1).u16le(0).u32le(position as u32).u16le(1);
    let end = w.len() as u16;
    w.buf[start + 1..start + 3].copy_from_slice(&end.to_le_bytes());
}

/// Stock DreamDaemon flushes `0x0076` at 72 placements (1008 bytes) per frame.
pub const HUD_MAX_OPS_PER_FRAME: usize = 72;

impl WireHud {
    /// `op` is 2 for an initial add and 3 for a later update.
    pub fn placement_body(&self, op: u8) -> Vec<u8> {
        let mut w = Writer::with_capacity(self.placements.len() * 14);
        for p in &self.placements {
            p.append_body(&mut w, op);
        }
        w.into_vec()
    }

    /// Split placements into stock-sized `0x0076` frames (at most 72 ops each).
    pub fn placement_bodies(&self, op: u8) -> Vec<Vec<u8>> {
        self.placements
            .chunks(HUD_MAX_OPS_PER_FRAME)
            .map(|chunk| {
                let mut w = Writer::with_capacity(chunk.len() * 14);
                for p in chunk {
                    p.append_body(&mut w, op);
                }
                w.into_vec()
            })
            .collect()
    }

    /// Build `0x0076` op 1 records. The index is a list position, not a ref, so
    /// callers remove positions in descending order to keep earlier ones valid.
    #[cfg(test)]
    pub fn removal_body(positions: &[usize]) -> Vec<u8> {
        let mut w = Writer::with_capacity(positions.len() * 9);
        for &position in positions {
            append_removal(&mut w, position);
        }
        w.into_vec()
    }
}

/// One stock-shaped `0x0076` refresh plus the appearances it references.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WireHudDiff {
    pub body: Vec<u8>,
    /// Stock-sized `0x0076` frames (at most `HUD_MAX_OPS_PER_FRAME` ops each).
    pub bodies: Vec<Vec<u8>>,
    /// Appids in the order their records appear, for sending `0x0026` bodies
    /// before the `0x0076` frame that points at them.
    pub appids: Vec<u32>,
    pub removals: usize,
    pub adds: usize,
    pub updates: usize,
    /// Object ids DD gives fresh screen nodes in this frame, for `animate()`.
    pub added_ids: Vec<u32>,
}

impl WireHudDiff {
    /// Diff two screen snapshots the way stock DD does. DD walks its screen
    /// delta list with a cursor: each new entry is matched against the next
    /// node at or after the cursor with the same `(kind, object_id)`, and the
    /// cursor advances past that node. If nothing matches, DD appends a new
    /// node *and advances the cursor past it*. That last rule matters when a
    /// UI block is replaced in place: the fresh UI nodes are appended ahead of
    /// the old trailing item nodes, so those items can no longer be matched
    /// and DD removes/re-adds them too.
    ///
    /// The frame first walks the resulting list (positional removals, updates
    /// and appended adds in list order), all in one `0x0076` frame.
    pub fn between(old: Option<&WireHud>, new: &WireHud) -> Self {
        let old_placements: &[WireHudPlacement] = old
            .map(|h| h.placements.as_slice())
            .unwrap_or(&[]);
        // The reconciler's list is the old delta list plus nodes appended
        // during this pass. Appended nodes are searchable by the cursor.
        let mut nodes: Vec<WireHudPlacement> = old_placements.to_vec();
        let mut node_new_index: Vec<Option<usize>> = vec![None; nodes.len()];
        let mut cursor = 0usize;
        let same_atom = |p: &WireHudPlacement, q: &WireHudPlacement| {
            p.kind == q.kind && p.object_id == q.object_id
        };
        for (new_index, q) in new.placements.iter().enumerate() {
            let mut found = None;
            let mut position = cursor;
            while position < nodes.len() {
                if same_atom(&nodes[position], q) {
                    found = Some(position);
                    break;
                }
                position += 1;
            }
            let node = match found {
                Some(position) => position,
                None => {
                    nodes.push(*q);
                    node_new_index.push(None);
                    nodes.len() - 1
                }
            };
            node_new_index[node] = Some(new_index);
            cursor = node + 1;
        }

        let mut diff = Self::default();
        let mut w = Writer::with_capacity(nodes.len().min(HUD_MAX_OPS_PER_FRAME) * 14);
        let mut ops_in_chunk = 0usize;
        let flush_chunk = |w: &mut Writer, ops: &mut usize, bodies: &mut Vec<Vec<u8>>| {
            if *ops >= HUD_MAX_OPS_PER_FRAME {
                bodies.push(std::mem::replace(
                    w,
                    Writer::with_capacity(HUD_MAX_OPS_PER_FRAME * 14),
                ).into_vec());
                *ops = 0;
            }
        };
        // Stock's removal index is the number of surviving nodes before the
        // removed one, so runs of deletes repeat the same index.
        let mut survivors = 0usize;

        for (node_index, p) in nodes.iter().enumerate() {
            let Some(new_index) = node_new_index[node_index] else {
                flush_chunk(&mut w, &mut ops_in_chunk, &mut diff.bodies);
                append_removal(&mut w, survivors);
                ops_in_chunk += 1;
                diff.removals += 1;
                continue;
            };
            let q = &new.placements[new_index];
            if node_index < old_placements.len() {
                if q != p {
                    flush_chunk(&mut w, &mut ops_in_chunk, &mut diff.bodies);
                    q.append_body(&mut w, 3);
                    ops_in_chunk += 1;
                    diff.push_appid(q.appid);
                    diff.updates += 1;
                }
            } else {
                flush_chunk(&mut w, &mut ops_in_chunk, &mut diff.bodies);
                q.append_body(&mut w, 2);
                ops_in_chunk += 1;
                diff.push_appid(q.appid);
                diff.adds += 1;
                diff.added_ids.push(q.object_id);
            }
            survivors += 1;
        }
        let tail = w.into_vec();
        if !tail.is_empty() {
            diff.bodies.push(tail);
        }
        diff.body = if diff.bodies.len() == 1 {
            diff.bodies[0].clone()
        } else {
            diff.bodies.concat()
        };
        diff
    }

    fn push_appid(&mut self, appid: u32) {
        if !self.appids.contains(&appid) {
            self.appids.push(appid);
        }
    }
}

struct Builder<'a, 'b> {
    vm: &'a Vm<'b>,
    resources: &'a [ResourceFile],
    next_appid: u32,
    /// Current appid per screen object, used to detect appearance changes.
    by_object: HashMap<u32, u32>,
    /// Last body sent for each appid, so a changed appearance gets a new appid
    /// the way stock DD does instead of reusing the old one.
    old_bodies: HashMap<u32, &'a [u8]>,
    by_key: HashMap<VisualKey, u32>,
    /// Appids whose `0x0026` is already on the wire. Invisible objects still
    /// consume an id, but stock does not send their appearance body.
    sent_appids: HashSet<u32>,
    default_turf_registered: bool,
    default_area_registered: bool,
    appearances: Vec<(u32, Vec<u8>)>,
    /// VM object ids whose appearance is inside the current map footprint.
    visible_objects: HashSet<u32>,
    /// Compact `0x0020` indices. Index 0 is always the implicit default area;
    /// custom areas are numbered in creation order from 1.
    area_appids: Vec<(u32, u32)>,
    bound_areas: HashSet<u32>,
    by_area: HashMap<u32, u32>,
    next_area_index: u32,
    /// A map cell holding the world's default turf (`world.turf`), whose look
    /// the implicit appearance 0 carries.
    default_turf_instance: Option<u32>,
    /// Overlay appearance bodies (without their id) already given an appid.
    layered_bodies: HashMap<Vec<u8>, u32>,
    /// VM appearance value -> the appid its overlay body went out under, and
    /// its layer. Only bodies that named every icon are current here.
    layered_values: HashMap<u32, (u32, f32)>,
    /// Bodies built before a run-time icon had an ordinal. They are sent in the
    /// snapshot, but the value must be rebuilt once the ordinal arrives.
    layered_missed: HashMap<u32, (u32, f32)>,
    /// Miss-built bodies reused within this one snapshot build, so the same
    /// value does not intern twice before the resource list catches up.
    layered_passing: HashMap<u32, (u32, f32)>,
    provisional_reuses: u64,
}

impl OverlaySink for Builder<'_, '_> {
    fn provisional_reuses(&self) -> u64 { self.provisional_reuses }

    fn known(&mut self, value: u32) -> Option<(u32, f32)> {
        if let Some(known) = self.layered_passing.get(&value) {
            self.provisional_reuses += 1;
            return Some(*known);
        }
        if self.layered_missed.contains_key(&value) {
            return None;
        }
        self.layered_values.get(&value).copied()
    }

    fn intern(&mut self, value: u32, body: Vec<u8>, layer: f32, keep: bool) -> u32 {
        let appid = self.intern_layered(body);
        if keep {
            self.layered_missed.remove(&value);
            self.layered_values.insert(value, (appid, layer));
        } else {
            self.layered_passing.insert(value, (appid, layer));
            self.layered_missed.insert(value, (appid, layer));
            self.layered_values.remove(&value);
        }
        appid
    }
}

/// Where the overlay and underlay bodies of a `0x0026` record go. An appearance
/// value is immutable, so its body is built and interned once and later records
/// find it by the value's id.
pub trait OverlaySink {
    /// Reusing an incomplete child during a build is also a miss for the
    /// parent, even though the VM did not perform another ordinal lookup.
    fn provisional_reuses(&self) -> u64 { 0 }

    /// The appid appearance value `value` already went out under, with its layer.
    fn known(&mut self, value: u32) -> Option<(u32, f32)>;
    /// Intern `body` (built with id 0) for appearance value `value`; returns its
    /// appid. `keep` is false for a body that names a run-time icon without
    /// an ordinal yet: it goes out, but the value is built again next time.
    fn intern(&mut self, value: u32, body: Vec<u8>, layer: f32, keep: bool) -> u32;
}

/// Published parent bodies own their nested members. VM value lookups survive
/// only while their numeric binding does. The VM descriptor can build it again.
pub struct LiveOverlays<'w> {
    pub world: &'w mut WireWorld,
    /// Ids interning recycled from another body: clients must take them again.
    pub recycled: Vec<u32>,
    /// Temporary lookup also used by the read-only second HUD pass. The
    /// boolean says whether every nested icon had an ordinal.
    passing: HashMap<u32, (u32, f32, bool)>,
    provisional_reuses: u64,
}

impl<'w> LiveOverlays<'w> {
    pub fn new(world: &'w mut WireWorld) -> Self {
        Self { world, recycled: Vec::new(), passing: HashMap::new(), provisional_reuses: 0 }
    }
}

impl OverlaySink for LiveOverlays<'_> {
    fn provisional_reuses(&self) -> u64 { self.provisional_reuses }

    fn known(&mut self, value: u32) -> Option<(u32, f32)> {
        // A body built earlier this pass is current even when its icon still has
        // no ordinal. A body cached before that, however, must be rebuilt as soon
        // as `declare_vm_resources` gives its icon one; `layered_missed` records
        // exactly those values.
        if let Some(&(id,layer,complete)) = self.passing.get(&value) {
            if !complete { self.provisional_reuses += 1; }
            return Some((id,layer));
        }
        if self.world.layered_missed.contains_key(&value) {
            return None;
        }
        let known = self.world.layered_appids.get(&value).copied()?;
        self.world.pin_overlay(known.0);
        Some(known)
    }

    fn intern(&mut self, value: u32, body: Vec<u8>, layer: f32, keep: bool) -> u32 {
        let (appid, _, recycled) = self.world.intern_appearance(body);
        if recycled {
            self.recycled.push(appid);
        }
        // Transfer the acquisition from intern_appearance to the build phase,
        // or drop the duplicate if another sink already owns it for this pass.
        self.world.release_after_publication(appid);
        self.world.forget_overlay_value(value);
        let aliases = self.world.overlays.aliases.entry(appid).or_default();
        // Many VM values with different non-wire fields can all map to one
        // permanent boot body. A full bucket rebuilds further values and
        // finds the same ID. The HUD's two-pass builder still needs a lookup
        // for this build.
        if aliases.len() >= 8 {
            self.passing.insert(value, (appid, layer, keep));
            if !keep { self.world.overlays.unindexed_missed.insert(appid); }
            return appid;
        }
        aliases.push(value);
        if keep {
            self.world.layered_appids.insert(value, (appid, layer));
        } else {
            self.passing.insert(value, (appid, layer, false));
            self.world.layered_missed.insert(value, appid);
        }
        appid
    }
}


/// Field source for one wire appearance. Snapshot encoding must not install historical
/// references in the live heap or enqueue their owners for reclamation.
pub(super) trait AppearanceSource<'a> {
    fn vm(&self) -> &Vm<'a>;

    fn prepared(&self, _id: u32) -> Option<&PreparedAppearanceFields> { None }

    fn recorded(&self, _id: u32) -> Option<&crate::runtime::Fields> { None }

    fn recorded_filters(&self, _owner: u32) -> Option<&[(u32, crate::runtime::Fields)]> { None }

    fn named_own(&self, id: u32, ids: &[u32], skip_null: bool) -> Option<Val> {
        let accept = |value: Val| !skip_null || value.tag != 0;
        if let Some(snapshot) = self.recorded(id) {
            return ids.iter().find_map(|field| snapshot.get(field).copied().filter(|v| accept(*v)));
        }
        let heap = self.vm().heap();
        ids.iter().find_map(|&field| heap.allocated_own(id, field).filter(|v| accept(*v)))
    }

    fn layers(&self, value: Val) -> (Vec<Val>, Vec<Val>) {
        let vm = self.vm();
        if value.tag == 0x29 && let Some(snapshot) = self.recorded(value.data)
            && let Some(class) = vm.heap().class_of(value.data) {
            let ids = vm.appearance_var_ids();
            let list = |field| snapshot.get(&field).copied()
                .or_else(|| class_default_value(&vm.world.class_defaults, &vm.world.class_tags,
                    class, field))
                .filter(|v| v.tag == 0x28)
                .map(|v| vm.lists().items(v.data)).unwrap_or_default();
            (list(ids.overlays), list(ids.underlays))
        } else {
            vm.layered_appearances(value)
        }
    }
}

impl<'a> AppearanceSource<'a> for Vm<'a> {
    fn vm(&self) -> &Vm<'a> { self }
}

pub(super) struct RecordedAppearance<'v, 'a> {
    pub vm: &'v Vm<'a>,
    pub object: u32,
    pub fields: &'v crate::runtime::Fields,
    pub filters: &'v [(u32, crate::runtime::Fields)],
}

impl<'a> AppearanceSource<'a> for RecordedAppearance<'_, 'a> {
    fn vm(&self) -> &Vm<'a> { self.vm }

    fn recorded(&self, id: u32) -> Option<&crate::runtime::Fields> {
        (id == self.object).then_some(self.fields)
    }

    fn recorded_filters(&self, owner: u32) -> Option<&[(u32, crate::runtime::Fields)]> {
        (owner == self.object && !self.filters.is_empty()).then_some(self.filters)
    }
}

fn field_id(vm: &Vm<'_>, name: &str) -> Option<u32> {
    vm.strings.iter().position(|s| s == name).map(|i| i as u32)
}

/// Every interned id for a var name. DMBs can intern built-in names more than
/// once, so structural reads must consider all of them. The result is cached:
/// these names are fixed by the DMB, and scanning its ~386k strings once per
/// screen atom per tick is orders of magnitude more expensive than the lookup.
fn field_ids(vm: &Vm<'_>, name: &str) -> std::rc::Rc<[u32]> {
    if let Some(ids) = vm.wire_field_ids.borrow().get(name) {
        return ids.clone();
    }
    let base = vm.strings.len() as u32;
    let mut ids = vm.string_ids(name);
    ids.retain(|&id| id < base);
    ids.extend(vm.world.dyn_strings.borrow().iter().enumerate()
        .filter_map(|(i, text)| (text == name).then_some(base + i as u32)));
    let ids: std::rc::Rc<[u32]> = ids.into();
    vm.wire_field_ids.borrow_mut().insert(name.to_owned(), ids.clone());
    ids
}

/// The current `world.name` as DM sees it. Listen snapshots are taken before
/// TG's MC initialization completes, so the boot scene's name is still the DMB
/// value; the serve loop polls this and republishes 0x72 on every later change.
pub(crate) fn live_world_name(vm: &Vm<'_>) -> String {
    field_ids(vm, "name").iter().copied()
        .map(|id| text_of(vm, Some(vm.world.get(id))))
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "Rustyond Test".to_string())
}

/// Read the live `world.hub` text for `0x00ef` (`skin_resource`) and `0x00af`
/// (`skin_text`). Returns `""` when unset or non-text.
pub(crate) fn live_world_hub(vm: &Vm<'_>) -> String {
    field_ids(vm, "hub").iter().copied()
        .map(|id| vm.world.get(id))
        .find(|v| v.tag == 0x06)
        .map(|v| vm.string_of(v.data))
        .unwrap_or_default()
}

fn non_null(value: Val) -> Option<Val> {
    (value.tag != 0).then_some(value)
}

/// A value set on the instance itself, without falling back to inherited class
/// defaults. dd.exe's appearance snapshot omits several compiled defaults
/// (notably TG plane masters' `blend_mode` and `color` matrices).
fn own_field<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> Option<Val> {
    let vm = source.vm();
    if let Some(value) = source.prepared(id).and_then(|row| row.own(name)) {
        return value.and_then(non_null);
    }
    let ids = field_ids(vm, name);
    source.named_own(id, &ids, false).and_then(non_null)
}

fn own_number<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> Option<f32> {
    own_field(source, id, name)
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32())
        .filter(|v| v.is_finite())
}

// Both runtime and compiled wire default rows are sorted by their unique field ID.
// Use the raw value here: wire lookup preserves type tags and alias precedence.
fn wire_default(row: &[(u32, Val)], field: u32) -> Option<Val> {
    row.binary_search_by_key(&field, |&(id, _)| id).ok().map(|index| row[index].1)
}

fn alias_default(row: &[(u32, Val)], ids: &[u32], keep_null: bool) -> Option<Val> {
    ids.iter().find_map(|&field| wire_default(row, field).filter(|v| keep_null || v.tag != 0))
}

fn field_any_ex<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str, honor_null_own: bool) -> Option<Val> {
    if let Some(value) = source.prepared(id).and_then(|row| row.field(name, honor_null_own)) {
        return value;
    }
    let vm = source.vm();
    let ids = field_ids(vm, name);
    if ids.is_empty() { return None; }
    let class_id = object_class_id(vm, id)?;
    if let Some(value) = source.named_own(id, &ids, !honor_null_own) {
        return Some(value);
    }
    cached_default(vm, class_id, &ids, honor_null_own, false)
}

fn cached_default(vm: &Vm<'_>, class: u32, ids: &[u32], keep_null: bool, compiled_only: bool) -> Option<Val> {
    let key = (class, *ids.first()?, keep_null, compiled_only);
    if let Some(value) = vm.wire_defaults.borrow().get(&key) { return *value; }
    let result = find_wire_default(&vm.world.class_defaults, &vm.dmb_defaults, &vm.world.class_parents,
        class, ids, keep_null, compiled_only);
    vm.wire_defaults.borrow_mut().insert(key, result);
    result
}

fn find_wire_default(
    live: &[Vec<(u32, Val)>], compiled: &[Vec<(u32, Val)>], parents: &[u32], mut class_id: u32,
    ids: &[u32], keep_null: bool, compiled_only: bool,
) -> Option<Val> {
    if ids.is_empty() { return None; }
    for _ in 0..64 {
        if !compiled_only && let Some(row) = live.get(class_id as usize)
            && let Some(value) = alias_default(row, ids, keep_null) {
            return Some(value);
        }
        // Compile-time DMB defaults are a separate map: applying them to the
        // runtime broke TG initialization, but the wire still needs values such
        // as `screen_loc` that failed to materialize on the live instance.
        if let Some(defaults) = compiled.get(class_id as usize) {
            if let Some(value) = alias_default(defaults, ids, keep_null) {
                return Some(value);
            }
        }
        let Some(parent) = parents.get(class_id as usize).copied()
            .filter(|&parent| parent != 0xFFFF) else { break };
        class_id = parent;
    }
    None
}

/// Own field or inherited class default. A null own field is ignored so a
/// failed runtime proc cannot hide a DMB default from the wire snapshot.
fn field_any<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> Option<Val> {
    field_any_ex(source, id, name, false)
}

/// Like `field_any`, but explicit nulls stop inheritance. TG clears inherited
/// appearance fields this way, including HUD positions and colour.

fn field_any_live<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> Option<Val> {
    field_any_ex(source, id, name, true)
}

/// Structural class defaults only. TG's runtime often leaves HUD vars at a
/// class value that DD materialises from the DMB, so these win over a live zero
/// when the live object did not actually initialise the var.
fn dmb_any(vm: &Vm<'_>, id: u32, name: &str) -> Option<Val> {
    let ids = field_ids(vm, name);
    if ids.is_empty() { return None; }
    cached_default(vm, object_class_id(vm, id)?, &ids, false, true)
}

/// A live zero can be an unmaterialised var rather than a deliberate wire value.
/// Prefer an explicit live value, then fall back to a nonzero DMB class default.
fn hud_number<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> Option<f32> {
    let vm = source.vm();
    let nonzero = |v: f32| v.is_finite() && v != 0.0;
    number_any(source, id, name).filter(|&v| nonzero(v)).or_else(|| {
        dmb_any(vm, id, name)
            .filter(|v| v.tag == 0x2A)
            .map(|v| v.as_f32())
            .filter(|&v| nonzero(v))
    })
}

fn field_of(vm: &Vm<'_>, id: u32, field: Option<u32>) -> Option<Val> {
    vm.heap().allocated_get(id, field?)
}

fn text_of(vm: &Vm<'_>, value: Option<Val>) -> String {
    match value {
        Some(Val { tag: 0x06 | 0x0d, data }) => vm.string_of(data),
        _ => String::new(),
    }
}

fn text_bytes_of(vm: &Vm<'_>, value: Option<Val>) -> Vec<u8> {
    match value {
        // Static DMB strings already have their exact bytes, including any
        // `FF xx` text macro. Dynamic strings only exist as rustyond's U+FFFD
        // marker form, so rebuild the raw pair on its way to the client.
        Some(Val { tag: 0x06 | 0x0d, data }) => vm.string_raw.get(data as usize)
            .cloned().unwrap_or_else(|| text_macro_bytes(&vm.string_of(data))),
        _ => Vec::new(),
    }
}

fn num_of(value: Option<Val>, default: f32) -> f32 {
    value
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

fn number_any<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> Option<f32> {
    field_any(source, id, name)
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32())
        .filter(|v| v.is_finite())
}

/// BYOND stores extended `sight`, `see_in_dark` and `see_invisible` in the DMB
/// mob type table, not in class defaults. Resolve the nearest class with an
/// extended entry so a player mob inherits its base mob's vision.
fn mob_vision(vm: &Vm<'_>, id: u32) -> Option<MobVision> {
    let mut class_id = object_class_id(vm, id)?;
    for _ in 0..64 {
        if let Some(vision) = vm.mob_vision.get(class_id as usize).copied().flatten() {
            return Some(vision);
        }
        let Some(parent) = vm.world.class_parents.get(class_id as usize).copied()
            .filter(|&parent| parent != 0xFFFF) else { break };
        class_id = parent;
    }
    None
}

/// Eye/vision vars are frequently left at an inherited or DMB default on the
/// live instance. DD sends the effective value, so gather every nonzero numeric
/// candidate from the live field, the runtime class chain and the DMB defaults.
/// A zero own field is an unmaterialised var here, not an override: BYOND's
/// `field_any` stops at it, which hid TG's inherited appearance and vision vars.
fn eye_values(vm: &Vm<'_>, id: u32, name: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let ids = field_ids(vm, name);
    if let Some(vision) = mob_vision(vm, id) {
        let value = match name {
            "sight" => Some(vision.sight() as f32),
            "see_in_dark" => Some(vision.see_in_dark as f32),
            "see_invisible" => Some(vision.see_invisible as f32),
            _ => None,
        };
        if let Some(value) = value.filter(|n| *n != 0.0) {
            out.push(value);
        }
    }
    let mut push = |value: Option<Val>| {
        if let Some(value) = value {
            if value.tag == 0x2a {
                let n = value.as_f32();
                if n.is_finite() && n != 0.0 {
                    out.push(n);
                }
            }
        }
    };

    let Some(mut class_id) = object_class_id(vm, id) else { return out };
    for &field in ids.iter() {
        push(vm.heap().allocated_own(id, field));
    }
    for _ in 0..64 {
        if let Some(row) = vm.world.class_defaults.get(class_id as usize) {
            for &field in ids.iter() {
                push(wire_default(row, field));
            }
        }
        if let Some(row) = vm.dmb_defaults.get(class_id as usize) {
            for &field in ids.iter() {
                push(wire_default(row, field));
            }
        }
        let Some(parent) = vm.world.class_parents.get(class_id as usize).copied()
            .filter(|&parent| parent != 0xFFFF) else { break };
        class_id = parent;
    }
    out
}

/// A materialised live value wins; only an unmaterialised zero falls back to
/// inherited defaults. Taking the largest of every candidate would pin TG's
/// `glide_size` at its compiled `/atom/movable` value of 8 no matter what
/// `/client/Move()` set for this step.
fn effective_eye_number(own: Option<f32>, inherited: &[f32], fallback: f32) -> f32 {
    if let Some(own) = own.filter(|v| v.is_finite() && *v != 0.0) {
        return own;
    }
    inherited.iter().copied()
        .chain(std::iter::once(fallback))
        .fold(0.0, f32::max)
}

fn eye_number(vm: &Vm<'_>, id: u32, name: &str, fallback: f32) -> f32 {
    let ids = field_ids(vm, name);
    let own = ids.iter().filter_map(|&field| vm.heap().allocated_own(id, field))
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32())
        .find(|v| v.is_finite() && *v != 0.0);
    effective_eye_number(own, &eye_values(vm, id, name), fallback)
}

/// Fallback for the boot player when the snapshot has no live class record.
fn reserved_flags(vm: &Vm<'_>) -> u32 {
    if vm.large_ids { 0 } else { 0x86 }
}

/// The eye descriptor carries the eye atom's packed appearance word. Each DMB
/// prototype already contains its inherited defaults, including explicit
/// clears. DM appearance_flags live at bit 21, outside the low atom flags.
fn eye_flags(vm: &Vm<'_>, id: u32) -> u32 {
    let base = object_class_id(vm, id)
        .and_then(|class| vm.class_flags_rc.get(class as usize).copied())
        .unwrap_or_else(|| reserved_flags(vm));
    let mut word = live_word(vm, id, base);
    if let Some(invisibility) = own_number(vm, id, "invisibility") {
        word = (word & !0x04) | (u32::from(clamp_i8(invisibility) == 0) << 2);
    }
    if let Some(luminosity) = own_number(vm, id, "luminosity") {
        word = (word & !0x38) | ((luminosity.clamp(0.0, 7.0) as u32) << 3);
    }
    if let Some(gender) = own_field(vm, id, "gender").filter(|v| v.tag == 0x06) {
        let bits = match vm.string_of(gender.data).as_str() {
            "male" => 1,
            "female" => 2,
            "plural" => 3,
            _ => 0,
        };
        word = (word & !0xc0) | (bits << 6);
    }
    word
}

/// Effective eye/vision values read from one live VM atom. DD takes
/// `sight`/`see_in_dark`/`see_invisible` from `client.mob` but the appearance and
/// glide size from `client.eye`; with the single combined `EyeState` the caller
/// supplies the atom it wants sampled and fills the explicit-eye ref. The boot
/// snapshot is built before `/client/New` runs, so TG's initial preview mob
/// would otherwise supply the first `0x0007` even after the client has switched
/// to its real (/observer) mob.
pub fn eye_state_for_vm(vm: &Vm<'_>, id: u32, view_mode: u8) -> Option<EyeState> {
    if id == 0 || id == u32::MAX {
        return None;
    }
    vm.heap().class_of(id)?;
    let vision = live_vision(vm, id);
    Some(EyeState {
        eye_flags: eye_flags(vm, id),
        see_in_dark: vision.see_in_dark,
        see_invisible: vision.see_invisible,
        sight: vision.sight,
        view_mode,
        glide_size: eye_number(vm, id, "glide_size", 0.0),
        // The caller fills the bound client's offset and explicit-eye wire ref.
        pixel: [0; 4],
        eye_ref: None,
        turf_eye: None,
    })
}

/// The live vision values of `client.mob` as the engine stores them: `sight`
/// clamped to 0..=65535 and truncated, with `see_infrared` as bit 16;
/// `see_in_dark` and `see_invisible` clamped to 0..=255 and truncated
/// (byond-re: the mob var writer 10175b20, FloatTou1c 1024ba50).
pub struct LiveVision {
    pub sight: u32,
    pub see_in_dark: u8,
    pub see_invisible: u8,
}

pub fn live_vision(vm: &Vm<'_>, mob: u32) -> LiveVision {
    let vars = vm.mob_vision_vars(mob);
    let clamp = |v: f32, max: f32| if v.is_finite() { v.clamp(0.0, max) as u32 } else if v > 0.0 { max as u32 } else { 0 };
    LiveVision {
        sight: clamp(vars.sight, 65535.0) | if vars.see_infrared != 0.0 { 0x1_0000 } else { 0 },
        see_in_dark: clamp(vars.see_in_dark, 255.0) as u8,
        see_invisible: clamp(vars.see_invisible, 255.0) as u8,
    }
}

fn text_any<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> String {
    let vm = source.vm();
    text_of(vm, field_any(source, id, name))
}

fn text_any_live<'a>(source: &impl AppearanceSource<'a>, id: u32, name: &str) -> String {
    let vm = source.vm();
    text_of(vm, field_any_live(source, id, name))
}

/// The plain colour word an atom's `color` and `alpha` give: RGB from a colour
/// string (any form `rgb()` and the colour names accept), alpha from `alpha`
/// when it is set, else from the string's alpha, else opaque.
fn color_any<'a>(source: &impl AppearanceSource<'a>, id: u32) -> [u8; 4] {
    let mut rgba = [255u8; 4];
    let text = text_any_live(source, id, "color");
    if let Some((rgb, alpha)) = crate::runtime::colors::parse(&text) {
        rgba[..3].copy_from_slice(&rgb.to_be_bytes()[1..]);
        if let Some(alpha) = alpha {
            rgba[3] = alpha;
        }
    }
    if let Some(alpha) = number_any(source, id, "alpha") {
        rgba[3] = alpha.clamp(0.0, 255.0) as u8;
    }
    rgba
}

/// `color = list(...)`: the colour matrix (or the plain colour it reduces to).
fn color_value_from(vm: &Vm<'_>, value: Val, rgba: [u8; 4]) -> Option<ColorValue> {
    if value.tag != 0x28 {
        return None;
    }
    color_matrix(&filter_matrix_entries(vm, value), rgba)
}

fn color_value_own<'a>(source: &impl AppearanceSource<'a>, id: u32, rgba: [u8; 4]) -> Option<ColorValue> {
    let vm = source.vm();
    let value = own_field(source, id, "color")?;
    color_value_from(vm, value, rgba)
}

/// The atom's `transform`: the six components (a..f) of its `/matrix`, or
/// `None` for the identity, which the record does not send.
fn transform_any<'a>(source: &impl AppearanceSource<'a>, id: u32) -> Option<[f32; 6]> {
    let matrix = field_any(source, id, "transform").filter(|v| v.tag == 0x29)?;
    let mut out = IDENTITY_TRANSFORM;
    for (slot, name) in out.iter_mut().zip(["a", "b", "c", "d", "e", "f"]) {
        if let Some(value) = number_any(source, matrix.data, name) {
            *slot = value;
        }
    }
    (out != IDENTITY_TRANSFORM).then_some(out)
}

/// The wire's filter kind for a DM `filter(type = ...)` string.
fn filter_kind(name: &str) -> Option<u8> {
    Some(match name {
        "blur" => 1,
        "outline" => 2,
        "drop_shadow" => 3,
        "motion_blur" => 4,
        "wave" => 5,
        "ripple" => 6,
        "alpha" => 7,
        "displace" => 8,
        "color" => 9,
        "radial_blur" => 10,
        "angular_blur" => 11,
        "rays" => 12,
        "layer" => 13,
        "bloom" => 14,
        _ => return None,
    })
}

/// A direct filter colour slot, as little-endian RGBA. `alpha` is a separate
/// parameter on `bloom`, so it overrides the alpha parsed from the colour.
fn filter_color_word(vm: &Vm<'_>, value: Option<Val>, alpha: Option<f32>) -> Option<u32> {
    let (rgb, parsed_alpha) = crate::runtime::colors::parse(&text_of(vm, value))?;
    let bytes = rgb.to_be_bytes();
    let alpha = alpha
        .map(|a| a.clamp(0.0, 255.0) as u8)
        .or(parsed_alpha)
        .unwrap_or(255);
    Some(u32::from_le_bytes([bytes[1], bytes[2], bytes[3], alpha]))
}

fn filter_matrix_entries(vm: &Vm<'_>, value: Val) -> Vec<MatrixEntry> {
    if value.tag != 0x28 {
        return Vec::new();
    }
    let lists = vm.lists();
    lists.with_positions(value.data, |items| items.iter().map(|item| match item.tag {
        0x2a => MatrixEntry::Num(item.as_f32()),
        0x06 | 0x0d => MatrixEntry::Color(crate::runtime::colors::parse(&vm.string_of(item.data))
            .map(|(rgb, alpha)| {
                let b = rgb.to_be_bytes();
                ([b[1], b[2], b[3]], alpha)
            })),
        0x28 => MatrixEntry::Row(lists.with_positions(item.data, |row| row.iter()
            .map(|v| if v.tag == 0x2a { v.as_f32() } else { 0.0 }).collect())),
        _ => MatrixEntry::Other,
    }).collect())
}

fn plain_color_matrix(c: [u8; 4]) -> [f32; 20] {
    let mut matrix = [0.0; 20];
    for (row, value) in c.iter().enumerate() {
        matrix[row * 5] = f32::from(*value) / 255.0;
    }
    matrix
}

/// The 20-float matrix carried by a filter's `color` slot. A plain colour is
/// expanded to its diagonal matrix; unlike an atom's `color`, a filter matrix
/// is always sent even when it is the identity.
fn filter_color_matrix(vm: &Vm<'_>, value: Option<Val>, fallback: [f32; 20]) -> [f32; 20] {
    let Some(value) = value else { return fallback };
    let text = text_of(vm, Some(value));
    if !text.is_empty() {
        if let Some((rgb, alpha)) = crate::runtime::colors::parse(&text) {
            let b = rgb.to_be_bytes();
            return plain_color_matrix([b[1], b[2], b[3], alpha.unwrap_or(255)]);
        }
    }
    let entries = filter_matrix_entries(vm, value);
    match color_matrix(&entries, [255; 4]) {
        Some(ColorValue::Matrix(m)) => m,
        Some(ColorValue::Plain(c)) => plain_color_matrix(c),
        None => fallback,
    }
}

fn filter_transform<'a>(source: &impl AppearanceSource<'a>, value: Option<Val>) -> Option<[f32; 6]> {
    let matrix = value.filter(|v| v.tag == 0x29)?;
    let mut out = IDENTITY_TRANSFORM;
    for (slot, name) in out.iter_mut().zip(["a", "b", "c", "d", "e", "f"]) {
        if let Some(value) = number_any(source, matrix.data, name) {
            *slot = value;
        }
    }
    Some(out)
}

fn filters_any<'a>(source: &impl AppearanceSource<'a>, resources: &[ResourceFile], id: u32) -> Option<Vec<FilterRecord>> {
    // An animation endpoint owns the filter slots, in order, as well as their
    // parameters. The live list may have lost an entry or been rebuilt since.
    if let Some(slots) = source.recorded_filters(id) {
        let records: Vec<_> = slots.iter().filter_map(|(filter, fields)| {
            VmFilter { source, resources, id: *filter, fields: Some(fields) }.record()
        }).collect();
        return (!records.is_empty()).then_some(records);
    }
    let vm = source.vm();
    let items = {
        let list = field_any(source, id, "filters").filter(|v| v.tag == 0x28)?;
        vm.lists().with_positions(list.data, <[Val]>::to_vec)
    };
    filter_records(source, resources, items)
}

fn filter_records<'a>(source: &impl AppearanceSource<'a>, resources: &[ResourceFile], items: Vec<Val>) -> Option<Vec<FilterRecord>> {
    let records: Vec<FilterRecord> = items.into_iter()
        .filter(|&value| source.vm().is_filter(value))
        .filter_map(|value| VmFilter { source, resources, id: value.data, fields: None }.record())
        .collect();
    (!records.is_empty()).then_some(records)
}

/// What a filter record reads from one filter object, so the per-type slot
/// sets can be tested without a VM.
trait FilterParams {
    fn num(&self, name: &str) -> Option<f32>;
    /// A colour slot as little-endian RGBA; `alpha` replaces the top byte.
    fn colour(&self, name: &str, alpha: Option<f32>) -> Option<u32>;
    fn matrix(&self) -> [f32; 20];
    fn icon(&self, default: u32) -> u32;
    fn render_source(&self) -> String;
    fn transform(&self) -> Option<[f32; 6]>;
    fn half_icon_width(&self) -> f32;
}

struct VmFilter<'v, S> {
    source: &'v S,
    resources: &'v [ResourceFile],
    id: u32,
    fields: Option<&'v crate::runtime::Fields>,
}

impl<S> VmFilter<'_, S> {
    fn field<'a>(&self, name: &str) -> Option<Val> where S: AppearanceSource<'a> {
        if let Some(fields) = self.fields {
            return field_ids(self.source.vm(), name).iter().find_map(|id| {
                fields.get(id).copied().filter(|value| value.tag != 0)
            });
        }
        field_any(self.source, self.id, name)
    }

    /// A filter keeps its type, tag and name as the client interpolates its parameters.
    fn record<'a>(&self) -> Option<FilterRecord> where S: AppearanceSource<'a> {
        let vm = self.source.vm();
        let kind = filter_kind(&text_of(vm, self.field("type")))?;
        let tag = match self.fields {
            Some(fields) => fields.get(&vm.alloc_name("__filter_tag")).map_or(0, |v| v.as_f32() as u8),
            None => vm.filter_tag(Val::object(self.id)),
        };
        let name = self.field("name")
            .filter(|v| matches!(v.tag, 0x06 | 0x0d) && !vm.string_of(v.data).is_empty())
            .map_or(0, |v| v.data);
        filter_slots(kind, tag.max(1), name, self)
    }
}

impl<'a, S: AppearanceSource<'a>> FilterParams for VmFilter<'_, S> {
    fn num(&self, name: &str) -> Option<f32> {
        self.field(name).filter(|v| v.tag == 0x2a).map(|v| v.as_f32()).filter(|v| v.is_finite())
    }
    fn colour(&self, name: &str, alpha: Option<f32>) -> Option<u32> {
        filter_color_word(self.source.vm(), self.field(name), alpha)
    }
    fn matrix(&self) -> [f32; 20] { filter_color_matrix(self.source.vm(), self.field("color"), IDENTITY_COLOR_MATRIX) }
    fn icon(&self, default: u32) -> u32 {
        self.field("icon").map_or(default, |v| icon_ordinal(self.source.vm(), self.resources, Some(v)))
    }
    fn render_source(&self) -> String { text_of(self.source.vm(), self.field("render_source")) }
    fn transform(&self) -> Option<[f32; 6]> { filter_transform(self.source, self.field("transform")) }
    fn half_icon_width(&self) -> f32 { f32::from(self.source.vm().world.tile_w) * 0.5 }
}

/// The record for a filter of wire type `kind` with tag byte `tag` and name
/// string id `name`: every slot of the type's mask, from `p`.
fn filter_slots(kind: u8, tag: u8, name: u32, p: &dyn FilterParams) -> Option<FilterRecord> {
    let mut rec = FilterRecord::new(kind);
    rec.flags = tag;
    rec.id = name;
    let num = |name: &str, default: f32| Some(p.num(name).unwrap_or(default));
    let flags = |name: &str, default: u16| {
        Some(p.num(name).map_or(default, |v| v.clamp(0.0, 65535.0) as u16))
    };
    let colour = |name: &str, alpha: Option<f32>, default: [u8; 4]| {
        Some(p.colour(name, alpha).unwrap_or_else(|| color_word(default)))
    };
    let matrix = || Some(Some(p.matrix()));
    let source = || Some(p.render_source());
    match kind {
        1 => { // blur
            rec.num_1 = num("size", 1.0);
        }
        2 => { // outline
            rec.num_1 = num("size", 1.0);
            rec.color_2 = colour("color", p.num("alpha"), [0, 0, 0, 255]);
            rec.flags_20 = flags("flags", 0);
        }
        3 => { // drop_shadow
            rec.num_1 = num("size", 0.0);
            rec.color_2 = colour("color", p.num("alpha"), [0, 0, 0, 128]);
            rec.num_4 = num("x", 1.0);
            rec.num_8 = num("y", -1.0);
            rec.num_10 = num("offset", 0.0);
        }
        4 => { // motion_blur
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
        }
        5 => { // wave
            rec.num_1 = num("size", 1.0);
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.num_10 = num("offset", 0.0);
            rec.flags_20 = flags("flags", 0);
        }
        6 => { // ripple: `radius` is the offset slot
            rec.num_1 = num("size", 1.0);
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.num_10 = num("radius", 0.0);
            rec.flags_20 = flags("flags", 0);
            rec.num_40 = num("repeat", 2.0);
            rec.num_800 = num("falloff", 1.0);
        }
        7 => { // alpha
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.flags_20 = flags("flags", 0);
            rec.icon_100 = Some(p.icon(65535));
            rec.name_200 = source();
        }
        8 => { // displace
            rec.num_1 = num("size", 0.0);
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.flags_20 = flags("flags", 0);
            rec.icon_100 = Some(p.icon(0));
            rec.name_200 = source();
        }
        9 => { // color: `space` is the flags slot
            rec.flags_20 = flags("space", 0);
            rec.matrix_400 = matrix();
        }
        10 | 11 => { // radial_blur, angular_blur
            rec.num_1 = num("size", if kind == 11 { 0.01 } else { 1.0 });
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.num_10 = num("offset", 0.0);
        }
        12 => { // rays: `density` is the repeat slot, `threshold` the falloff slot
            rec.num_1 = num("size", p.half_icon_width());
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.num_10 = num("offset", 0.0);
            rec.flags_20 = flags("flags", 3);
            rec.num_40 = num("density", 20.0);
            rec.matrix_400 = matrix();
            rec.num_800 = num("threshold", 0.5);
            rec.num_1000 = num("factor", 0.0);
        }
        13 => { // layer
            rec.num_4 = num("x", 0.0);
            rec.num_8 = num("y", 0.0);
            rec.flags_20 = flags("flags", 0);
            rec.icon_100 = Some(p.icon(65535));
            rec.name_200 = source();
            rec.matrix_400 = matrix();
            rec.byte_2000 = Some(p.num("blend_mode").map_or(0, |v| v.clamp(0.0, 255.0) as u8));
            rec.transform_4000 = Some(p.transform());
        }
        14 => { // bloom: `threshold` is the colour slot, `alpha` its top byte
            rec.num_1 = num("size", 0.0);
            rec.color_2 = colour("threshold", p.num("alpha"), [0, 0, 0, 0]);
            rec.num_10 = num("offset", 0.0);
        }
        _ => return None,
    }
    Some(rec)
}

fn color_word(rgba: [u8; 4]) -> u32 {
    u32::from_le_bytes(rgba)
}

fn clamp_i8(v: f32) -> i8 {
    v.clamp(-128.0, 127.0) as i8
}

fn clamp_i16(v: f32) -> i16 {
    v.clamp(-32768.0, 32767.0) as i16
}

/// An object's `pixel_x`, `pixel_y`, `pixel_w`, `pixel_z`: a movable's
/// inview record offsets (the fifth `0x0008` array) or a client's view offset.
pub(super) fn pixel_offsets<'a>(source: &impl AppearanceSource<'a>, id: u32) -> [i16; 4] {
    ["pixel_x", "pixel_y", "pixel_w", "pixel_z"]
        .map(|name| number_any(source, id, name).map_or(0, clamp_i16))
}

/// Fast conservative check for whether a deferred movable may extend beyond
/// the +/-16-tile (512 px) spatial chunk halo used by `PendingObjects`.
/// Objects returning `true` stay in the per-z `whole_z` bucket so remote
/// visibility is never missed; normal world objects stay in their 16x16 chunk.
pub(super) fn is_potentially_wide(vm: &Vm<'_>, id: u32) -> bool {
    if let Some(flags) = number_any(vm, id, "appearance_flags")
        && ((flags.clamp(0.0, 65535.0) as u32) & 0x100) != 0
    {
        return false; // TILE_BOUND never draws outside its own tile.
    }
    let [px, py, pw, pz] = pixel_offsets(vm, id);
    if (i32::from(px) + i32::from(pw)).abs() > 256 || (i32::from(py) + i32::from(pz)).abs() > 256 {
        return true;
    }
    if number_any(vm, id, "icon_w").is_some_and(|v| v.abs() > 256.0)
        || number_any(vm, id, "icon_z").is_some_and(|v| v.abs() > 256.0)
    {
        return true;
    }
    if field_any(vm, id, "transform").is_some_and(|v| v.tag == 0x29) {
        return true;
    }
    if !vm.vis_contents_of(id).is_empty() {
        return true;
    }
    if let Some(mt) = field_any(vm, id, "maptext").filter(|v| v.tag == 0x06)
        && !vm.string_of(mt.data).is_empty()
    {
        let w = number_any(vm, id, "maptext_width").unwrap_or(32.0).abs();
        let h = number_any(vm, id, "maptext_height").unwrap_or(32.0).abs();
        let x = number_any(vm, id, "maptext_x").unwrap_or(0.0).abs();
        let y = number_any(vm, id, "maptext_y").unwrap_or(0.0).abs();
        if w + x > 256.0 || h + y > 256.0 {
            return true;
        }
    }
    false
}

/// Where a live record's pixel offsets come from. An `/image` also sends its other
/// vars exactly as DM reads them: a null or a zero written over a type's value is
/// sent, never the type's value again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PixelOffsets { Hud, Direct, Zero, Image }

impl PixelOffsets {
    fn for_atom(role: AtomRole, kind: u8) -> Self {
        match (role, kind) {
            (AtomRole::AnimationStep, _) => Self::Direct,
            (AtomRole::Map, 0x08 | 0x09) => Self::Zero,
            _ => Self::Hud,
        }
    }
}

#[cfg(test)]
#[test]
fn pixel_offsets_follow_record_role_and_atom_kind() {
    assert_eq!(PixelOffsets::for_atom(AtomRole::Screen, 0x09), PixelOffsets::Hud);
    assert_eq!(PixelOffsets::for_atom(AtomRole::Map, 0x0a), PixelOffsets::Hud);
    assert_eq!(PixelOffsets::for_atom(AtomRole::Map, 0x08), PixelOffsets::Zero);
    assert_eq!(PixelOffsets::for_atom(AtomRole::AnimationStep, 0x09), PixelOffsets::Direct);
}

/// Fill an appearance record's text fields, word and variable tail from the
/// live atom. A var that is not set anywhere (own field or class default)
/// keeps the record's template value, which is that var's built-in default.
fn fill_live_record<'a>(source: &impl AppearanceSource<'a>, resources: &[ResourceFile], id: u32, record: &mut AppearanceRecord, offsets: PixelOffsets) {
    let image = offsets == PixelOffsets::Image;
    let text_var = |name: &str| if image { text_any_live(source, id, name) } else { text_any(source, id, name) };
    let hud_var = |name: &str| if image { number_any(source, id, name) } else { hud_number(source, id, name) };
    record.suffix = text_var("suffix");
    let text = text_var("text");
    if !text.is_empty() {
        record.text = text;
    }
    record.maptext = text_var("maptext");
    for (slot, name) in record.maptext_size.iter_mut().zip(["maptext_width", "maptext_height"]) {
        if let Some(v) = number_any(source, id, name) {
            *slot = v.clamp(0.0, 65535.0) as u16;
        }
    }
    for (slot, name) in record.maptext_offset.iter_mut().zip(["maptext_x", "maptext_y"]) {
        if let Some(v) = number_any(source, id, name) {
            *slot = clamp_i16(v);
        }
    }
    record.word = live_word(source, id, record.word);

    let v = &mut record.vars;
    if let Some(n) = number_any(source, id, "infra_luminosity") {
        v.infra_luminosity = clamp_i8(n) as u8;
    }
    if let Some(n) = number_any(source, id, "luminosity") {
        v.luminosity = clamp_i8(n);
    }
    if let Some(n) = number_any(source, id, "invisibility") {
        v.invisibility = clamp_i8(n) as u8;
    }
    // Map movables carry offsets in the inview record. Animation endpoints
    // preserve an explicit zero, while HUD records use compiled defaults.
    v.pixel = match offsets {
        PixelOffsets::Zero => [0; 4],
        mode => ["pixel_x", "pixel_y", "pixel_w", "pixel_z"].map(|name| {
            let number = if mode == PixelOffsets::Direct { number_any(source, id, name) }
                else { hud_var(name) };
            number.map_or(0, clamp_i16)
        }),
    };
    if let Some(glide) = hud_var("glide_size") {
        v.glide_size = glide.abs();
    }
    v.transform = transform_any(source, id);
    let rgba = color_any(source, id);
    match color_value_own(source, id, rgba) {
        Some(ColorValue::Matrix(m)) => {
            v.color = [255, 255, 255, rgba[3]];
            v.color_matrix = Some(m);
        }
        Some(ColorValue::Plain(c)) => v.color = c,
        None => v.color = rgba,
    }
    if let Some(n) = number_any(source, id, "blend_mode") {
        v.blend_mode = n.clamp(0.0, 255.0) as u8;
    }
    if let Some(n) = hud_var("plane") {
        v.plane = clamp_i16(n);
    }
    v.render_source = text_var("render_source");
    v.render_target = text_var("render_target");
    if let Some(n) = number_any(source, id, "vis_flags") {
        v.vis_flags = n.clamp(0.0, 65535.0) as u16;
    }
    if let Some(n) = number_any(source, id, "appearance_flags") {
        v.flags2 = (v.flags2 & !1) | ((n.clamp(0.0, 65535.0) as u32 >> 11) & 1);
    }
    for (slot, name) in v.icon_wz.iter_mut().zip(["icon_w", "icon_z"]) {
        if let Some(n) = number_any(source, id, name) {
            *slot = clamp_i16(n);
        }
    }
    v.filters = filters_any(source, resources, id);
}

/// `animate_movement` as BYOND packs it into the appearance word
/// (`Appearance::SetAnimVar`): a saturating float-to-u32, bits 14-15 from
/// `value - 1`, and bit 10 when the value is zero (NO_STEPS).
fn animate_movement_bits(value: f32) -> u32 {
    // `f32 as u32` matches FloatTou4c: negative/NaN become 0 and large values
    // saturate at u32::MAX. The subtraction wraps before the two-bit mask.
    let value = value as u32;
    (u32::from(value == 0) << 10) | ((value.wrapping_sub(1) & 3) << 14)
}

/// `mouse_drop_zone` in the appearance word, the bit the compiled class word
/// uses for it (`format::layout`, flags 0x100).
const MOUSE_DROP_ZONE: u32 = 0x100;

/// The appearance word bits a live atom's vars change from its compiled class
/// word: bit 0 from `opacity`, bit 1 from `density`, bit 8 from
/// `mouse_drop_zone`, bits 12-13 from
/// `mouse_opacity` (stored as value - 1), bit 10 and bits 14-15 from
/// `animate_movement`, bits 21-31 from `appearance_flags` bits 0-10. A var
/// that is not set on the instance keeps `base`, which is the class word DD
/// compiled into the DMB and already carries the engine defaults.
///
/// Reading class defaults here would add bits DD never sends: a plain `/obj`
/// has no density bit on the wire even though the VM reports the movable
/// default. Only vars set on the instance after boot should override `base`.
fn live_word<'a>(source: &impl AppearanceSource<'a>, id: u32, base: u32) -> u32 {
    let mut word = base;
    if let Some(opacity) = own_number(source, id, "opacity") {
        word = (word & !1) | u32::from(opacity != 0.0);
    }
    if let Some(density) = own_number(source, id, "density") {
        word = (word & !2) | (u32::from(density != 0.0) << 1);
    }
    if let Some(zone) = own_number(source, id, "mouse_drop_zone") {
        word = (word & !MOUSE_DROP_ZONE) | (u32::from(zone != 0.0) << 8);
    }
    if let Some(mouse) = own_number(source, id, "mouse_opacity") {
        let encoded = (i32::from(clamp_i8(mouse)) - 1) as u32 & 3;
        word = (word & !0x3000) | (encoded << 12);
    }
    if let Some(animation) = own_number(source, id, "animate_movement") {
        word = (word & !0xc400) | animate_movement_bits(animation);
    }
    if let Some(flags) = own_number(source, id, "appearance_flags") {
        word = (word & !(0x7ff << 21)) | ((flags.clamp(0.0, 65535.0) as u32 & 0x7ff) << 21);
    }
    word
}

/// Encode a live atom's record over a kind template.
fn live_record_body(vm: &Vm<'_>, record: &AppearanceRecord) -> Vec<u8> {
    record.encode([vm.world.tile_w, vm.world.tile_h])
}

fn opaque_any(vm: &Vm<'_>, id: u32) -> bool {
    number_any(vm, id, "opacity").is_some_and(|v| v != 0.0)
}

fn visual_extra(vm: &Vm<'_>, id: u32) -> VisualExtra {
    VisualExtra {
        suffix: text_any(vm, id, "suffix"),
        text: text_any(vm, id, "text"),
        opaque: opaque_any(vm, id),
    }
}

/// Collect the procpath values in a DM `verbs` list. Stock DD puts these ids in
/// the 0x0026 appearance record in the same newest-first order as DM `.verbs`.
fn verb_ids(vm: &Vm<'_>, value: Option<Val>) -> Vec<u32> {
    let Some(value) = value else { return Vec::new() };
    if value.tag != 0x28 {
        return Vec::new();
    }
    let wide = super::appearance::wide_verb_ids();
    vm.lists().with_positions(value.data, |items| items.iter()
        .filter(|item| item.tag == 0x26 && (wide || item.data <= u32::from(u16::MAX)))
        .map(|item| item.data)
        .collect())
}

/// Extract the proc ids from an object's live `verbs` field, for dynamic updates.
/// TG's `add_verb` can add the same proc more than once across a round; stock DD
/// advertises each id once per appearance.
pub fn live_verb_ids(vm: &Vm<'_>, object: Val) -> Vec<u32> {
    let mut ids = verb_ids(vm, vm.field_by_name(object, "verbs"));
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(*id));
    ids
}

fn verbs_for_class(vm: &Vm<'_>, path: &str) -> Vec<u32> {
    let Some(class_id) = vm.class_paths.iter().position(|p| p == path) else {
        return Vec::new();
    };
    let field = field_id(vm, "verbs");
    let value = vm.world.class_defaults.get(class_id).and_then(|defaults| {
        defaults.iter().find(|(key, _)| Some(*key) == field).map(|(_, value)| *value)
    });
    verb_ids(vm, value)
}

fn default_layer(kind: u8) -> f32 {
    match kind {
        0x0b => 1.0,
        0x0a => 2.0,
        0x09 => 3.0,
        0x08 => 4.0,
        _ => 0.0,
    }
}

/// Atom kind used by the desktop appearance tail. The DMB class tag marks both
/// `/obj` and `/mob` as 0x08, so the class path disambiguates them.
fn visual_kind(vm: &Vm<'_>, class_id: u32, fallback: u8) -> u8 {
    let path = vm.class_paths.get(class_id as usize).map_or("", String::as_str);
    match crate::runtime::class_type_tag(path) {
        0x20 => fallback,
        kind => kind,
    }
}

/// Map the DMB class tag used by appearances to the atom kind named by the
/// flick frames. `0x08`/`0x09` are the desktop's obj/screen and mob records.
fn flick_target_kind(kind: u8) -> u8 {
    match kind {
        0x08 => 3,
        0x09 => 2,
        0x0A => 1,
        0x0B => 4,
        _ => 2,
    }
}

fn template(kind: u8, dir: u8) -> &'static [u8] {
    match kind {
        0x0b => world::APP_AREA,
        0x0a => world::APP_FLOOR,
        0x09 => world::APP_OBSTACLE,
        0x08 => match dir {
            DIR_NORTH => world::APP_DIR_NORTH,
            DIR_EAST => world::APP_DIR_EAST,
            DIR_WEST => world::APP_DIR_WEST,
            _ => world::APP_DIR_SOUTH,
        },
        0x20 => world::APP_CLIENT,
        _ => world::APP_OBSTACLE,
    }
}

/// Ordinals in the immutable manifest used by the server's appearance writers.
pub(crate) struct StaticResourceOrdinals {
    files: std::sync::Arc<[ResourceFile]>,
    first: HashMap<u32, u32>,
}

impl StaticResourceOrdinals {
    pub(crate) fn new(files: std::sync::Arc<[ResourceFile]>) -> Self {
        let mut first = HashMap::with_capacity(files.len());
        for (i, file) in files.iter().enumerate() {
            first.entry(file.id).or_insert(i as u32);
        }
        Self { files, first }
    }
}

fn static_resource_ordinal(index: Option<&StaticResourceOrdinals>, files: &[ResourceFile], id: u32) -> Option<u32> {
    if let Some(index) = index && std::ptr::eq(index.files.as_ref(), files) {
        return index.first.get(&id).copied();
    }
    files.iter().position(|file| file.id == id).map(|i| i as u32)
}

#[cfg(test)]
#[test]
fn static_ordinals_follow_the_supplied_manifest_and_its_first_duplicate() {
    let a = ResourceFile::new("a", vec![1]);
    let b = ResourceFile::new("b", vec![2]);
    let files = std::sync::Arc::from(vec![a.clone(), b.clone(), a.clone()]);
    let index = StaticResourceOrdinals::new(files);
    assert_eq!(static_resource_ordinal(Some(&index), &index.files, a.id), Some(0));
    assert_eq!(static_resource_ordinal(Some(&index), &index.files, b.id), Some(1));
    assert_eq!(static_resource_ordinal(Some(&index), &index.files[1..], a.id), Some(1));
    assert_eq!(static_resource_ordinal(Some(&index), &[], b.id), None);
}

/// Resolve a VM icon value to the ordinal a `0x0026` body carries. A
/// run-time icon (a dynamic cache entry) has one once the server declared it
/// (`Server::declare_vm_resources`); before that it is queued for the next
/// declaration, counted as missed (`IconStore::missed_ordinals`) and sent as
/// 0xffff. A compiled resource is found by its cache key in the static list.
fn icon_ordinal(vm: &Vm<'_>, resources: &[ResourceFile], value: Option<Val>) -> u32 {
    let Some(value) = value.map(|value| vm.appearance_icon(value)) else { return 0xffff };
    if !matches!(value.tag, 0x0c | 0x27) {
        return 0xffff;
    }
    if value.data & 0x8000_0000 != 0 {
        return vm.icon_store.client_ordinal(value.data).unwrap_or(0xffff);
    }
    let Some((crc, _)) = vm.icon_store.resources().ok().and_then(|r| r.cache_key(value.data)) else {
        return 0xffff;
    };
    static_resource_ordinal(vm.wire_resource_ordinals.as_ref(), resources, crc).unwrap_or(0xffff)
}

impl<'a, 'b> Builder<'a, 'b> {
    fn icon_ordinal(&self, value: Option<Val>) -> u32 {
        icon_ordinal(self.vm, self.resources, value)
    }

    fn alloc_appid(&mut self) -> u32 {
        // As in the live allocator, 0xffff means "no appearance" on the wire.
        let appid = if self.next_appid == 0xffff { 0x10000 } else { self.next_appid };
        self.next_appid = appid.saturating_add(1);
        appid
    }

    fn visual_key(
        kind: u8,
        name: &[u8],
        icon: u32,
        icon_state: &str,
        dir: u8,
        layer: f32,
        extra: &VisualExtra,
        layered: &Layered,
    ) -> VisualKey {
        VisualKey {
            kind,
            name: name.to_owned(),
            icon,
            icon_state: icon_state.to_owned(),
            dir,
            layer_bits: layer.to_bits(),
            extra: extra.clone(),
            layered: layered.key(),
        }
    }

    /// Give an overlay body an appid (one per distinct body) and keep it with
    /// the snapshot's appearances.
    fn intern_layered(&mut self, mut body: Vec<u8>) -> u32 {
        if body.len() < 4 {
            return 0xffff;
        }
        if let Some(&appid) = self.layered_bodies.get(&body[4..]) {
            return appid;
        }
        let appid = self.alloc_appid();
        self.layered_bodies.insert(body[4..].to_vec(), appid);
        body[..4].copy_from_slice(&appid.to_le_bytes());
        self.appearances.push((appid, body));
        self.sent_appids.insert(appid);
        appid
    }

    /// `opaque` sets bit 0 of the appearance word: DreamSeeker computes line
    /// of sight from it. `aflags` is the class word DD compiled into the DMB;
    /// atom appearances start from it instead of the captured template.
    fn put_visual(
        &mut self,
        appid: u32,
        kind: u8,
        name: Vec<u8>,
        icon: u32,
        icon_state: String,
        dir: u8,
        layer: f32,
        verbs: &[u32],
        visible: bool,
        extra: &VisualExtra,
        aflags: Option<u32>,
        vars: Option<&AppearanceVars>,
        layered: &Layered,
    ) -> u32 {
        self.by_key.insert(
            Self::visual_key(kind, &name, icon, &icon_state, dir, layer, extra, layered),
            appid,
        );
        // Every visual key owns one body. Hidden atoms keep theirs in the
        // snapshot too: a later viewport scroll can expose a turf whose body
        // was outside the snapshot's original cache footprint. The login burst
        // and resyncs filter `appearances` down to the ids they actually send.
        // A visible reuse refreshes the cached body because `verbs` is not part
        // of the visual key and must match the atom that is actually published.
        if self.sent_appids.contains(&appid) && !visible {
            return appid;
        }
        let short = if extra.text.is_empty() {
            short_label(kind, &icon_state, &String::from_utf8_lossy(&name))
        } else {
            extra.text.clone()
        };
        let body = appearance(&AppearanceParams {
            template: template(kind, dir),
            id: appid,
            raw_name: Some(&name),
            suffix: &extra.suffix,
            opaque: extra.opaque,
            icon,
            icon_state: &icon_state,
            short: &short,
            dir,
            layer: Some(layer),
            verbs,
            overlays: &layered.over,
            underlays: &layered.under,
            aflags,
            vars,
            ..Default::default()
        }).unwrap_or_else(|| world::APP_OBSTACLE.to_vec());
        if let Some(slot) = self.appearances.iter_mut().find(|(id, _)| *id == appid) {
            slot.1 = body;
        } else {
            self.appearances.push((appid, body));
        }
        self.sent_appids.insert(appid);
        appid
    }

    /// Appearance 0 is the implicit default `/turf`. Stock only puts its
    /// `0x0026` on the wire when a map cell actually uses it.
    fn register_default_turf(&mut self, visible: bool) -> u32 {
        if self.default_turf_registered && !visible {
            return 0;
        }
        self.default_turf_registered = true;
        // Appearance 0 is `world.turf`, not a bare `/turf`: stock sends the
        // default turf's own name and icon (a world with `turf = /turf/floor`
        // gets a "floor" body for id 0).
        let (name, icon, icon_state, layer) = match self.default_turf_instance {
            Some(id) => {
                let class = object_class_id(self.vm, id);
                let class_name = class
                    .and_then(|class| self.vm.class_paths.get(class as usize))
                    .and_then(|p| p.rsplit('/').next())
                    .unwrap_or("turf")
                    .to_string();
                // Appearance 0 is `world.turf`. Use its own name, else the DMB
                // class record's initial object name, else the type leaf. Reading
                // inherited `name` here made a default `/turf/open/floor/iron`
                // report the base "/turf" name instead of "floor".
                let own_name = own_field(self.vm, id, "name");
                let mut name = match own_name {
                    Some(value) => text_bytes_of(self.vm, Some(value)),
                    None => class
                        .and_then(|class| self.vm.class_obj_names.get(class as usize))
                        .map(|name| name.clone().into_bytes())
                        .unwrap_or_default(),
                };
                if name.is_empty() && own_name.is_none() {
                    name = class_name.into_bytes();
                }
                (
                    name,
                    self.icon_ordinal(field_any_live(self.vm, id, "icon")),
                    text_any_live(self.vm, id, "icon_state"),
                    num_of(field_any(self.vm, id, "layer"), default_layer(0x0a)),
                )
            }
            None => (b"turf".to_vec(), 0xffff, String::new(), default_layer(0x0a)),
        };
        let extra = self.default_turf_instance
            .map(|id| visual_extra(self.vm, id))
            .unwrap_or_default();
        // Like every atom, the default turf's word is its class's compiled word.
        let aflags = self.default_turf_instance
            .and_then(|id| object_class_id(self.vm, id))
            .and_then(|class| self.vm.class_flags_rc.get(class as usize).copied());
        let verbs = self.default_turf_instance
            .map(|id| verb_ids(self.vm, field_any(self.vm, id, "verbs")))
            .unwrap_or_default();
        // A default-turf cell is a real live atom: its appearance tail must be
        // built from that atom just like a map-loaded turf's is. The old
        // `put_visual` path copied only the class template's empty tail, which
        // left TG's default `/turf/open/space/basic` on plane 0 instead of
        // PLANE_SPACE (-21), so isolated default cells painted over every game
        // plane. Carry the same live vars as `map_appearance_body()`.
        let mut vars = AppearanceVars::default();
        if let Some(id) = self.default_turf_instance
            && let Some(mut record) = AppearanceRecord::template(template(0x0a, DIR_SOUTH))
        {
            fill_live_record(self.vm, self.resources, id, &mut record, PixelOffsets::Hud);
            vars = record.vars;
        }
        self.put_visual(0, 0x0a, name, icon, icon_state, DIR_SOUTH, layer, &verbs, visible, &extra, aflags, Some(&vars), &Layered::default())
    }

    /// Appearance 1 is always the implicit default `/area`, even when no cell
    /// uses it. Stock only puts its `0x0026` on the wire when a cell binds it.
    fn register_default_area(&mut self, visible: bool) -> u32 {
        if self.default_area_registered {
            if visible {
                let _ = self.put_visual(
                    1,
                    0x0b,
                    b"area".to_vec(),
                    0xffff,
                    String::new(),
                    DIR_SOUTH,
                    default_layer(0x0b),
                    &[],
                    true,
                    &VisualExtra::default(),
                    None,
                    None,
                    &Layered::default(),
                );
            }
            return 1;
        }
        self.default_area_registered = true;
        self.put_visual(
            1,
            0x0b,
            b"area".to_vec(),
            0xffff,
            String::new(),
            DIR_SOUTH,
            default_layer(0x0b),
            &[],
            visible,
            &VisualExtra::default(),
            None,
            None,
            &Layered::default(),
        )
    }

    /// Build one live `/client/screen` entry. Stock DD keeps a fresh appid for
    /// each appearance change; the `0x0076` version is the atom's inview key and
    /// is supplied by the caller so it stays with the atom for its lifetime.
    fn register_hud(&mut self, object_id: u32, fields: Option<&PreparedAppearanceFields>, sink: &mut dyn OverlaySink) -> Option<(u32, u8, u32)> {
        let class_id = object_class_id(self.vm, object_id)?;
        let tag = self.vm.world.class_tags.get(class_id as usize).copied().unwrap_or(0x20);
        let kind = visual_kind(self.vm, class_id, tag);
        let source = PreparedAppearanceSource { source: self.vm, object: object_id, fields };
        let icon = self.icon_ordinal(field_any(&source, object_id, "icon"));

        let existing = self.by_object.get(&object_id).copied();
        let mut body = atom_record_body(&source, self.resources, object_id, existing.unwrap_or(0), AtomRole::Screen, sink)?;
        // The body starts with its u32 id; a changed one takes a fresh id.
        let unchanged = existing.and_then(|old| self.old_bodies.get(&old))
            .is_some_and(|old| old.get(4..) == body.get(4..));
        let appid = match existing {
            Some(old) if unchanged => old,
            _ => self.alloc_appid(),
        };
        body[..4].copy_from_slice(&appid.to_le_bytes());
        self.by_object.insert(object_id, appid);
        if self.sent_appids.insert(appid) {
            self.appearances.push((appid, body));
        }
        Some((appid, flick_target_kind(kind), icon))
    }

    fn appid_for(&mut self, id: u32) -> u32 {
        if let Some(&appid) = self.by_object.get(&id) {
            return appid;
        }
        let (vm, resources) = (self.vm, self.resources);
        let Some(body) = map_appearance_body(vm, resources, id, 0, self) else {
            return 0xffff;
        };
        // Initial publication and later updates must encode the same appearance.
        // The complete body includes planes, colours, transforms and filters.
        let appid = self.intern_layered(body);
        self.by_object.insert(id, appid);
        appid
    }

    /// Return the compact `0x0020` index for an area object id. The appid is
    /// allocated in creation order; every mapped area keeps its `(index, appid)`
    /// binding in the snapshot so later viewport scrolls, remote anchors and
    /// live visual updates can bind it on demand (per-link `0x0020` trailers
    /// filter to the cells sent).
    fn area_appid(&mut self, id: u32) -> u32 {
        // Object id 0 is a valid mapped area. Only the explicit sentinel means
        // "no area".
        if id == u32::MAX {
            return 0xffff;
        }
        let visible = self.visible_objects.contains(&id);
        let (index, appid) = if let Some(&index) = self.by_area.get(&id) {
            let appid = if id == 0 {
                self.register_default_area(visible)
            } else {
                self.appid_for(id)
            };
            (index, appid)
        } else if id == 0 {
            let appid = self.register_default_area(visible);
            self.by_area.insert(id, 0);
            (0, appid)
        } else {
            let appid = self.appid_for(id);
            let index = self.next_area_index;
            self.next_area_index = self.next_area_index.saturating_add(1);
            self.by_area.insert(id, index);
            (index, appid)
        };
        if appid != 0xffff && self.bound_areas.insert(index) {
            self.area_appids.push((index, appid));
        }
        index
    }
}

/// `world.tick_lag` (deciseconds) as whole milliseconds.
///
/// Also used by a live `client.fps` / `client.tick_lag` write: dd.exe's
/// `FUN_101e1f60` puts the current world tick first in the same `0x0037`.
pub(crate) fn tick_ms(vm: &Vm<'_>) -> u32 {
    let lag = vm.world.tick_lag.get();
    if lag.is_finite() && lag > 0.0 { (lag * 100.0).clamp(1.0, 60_000.0) as u32 } else { 50 }
}

fn grid_index(x: usize, y: usize, z: usize, width: usize, height: usize) -> usize {
    (z * height + y) * width + x
}

fn level_index(x: usize, y: usize, width: usize) -> usize {
    y * width + x
}

fn split_levels(flat: Vec<u32>, plane: usize, depth: usize) -> Vec<Vec<u32>> {
    let mut levels = Vec::with_capacity(depth);
    if plane == 0 {
        levels.resize_with(depth, Vec::new);
        return levels;
    }
    for z in 0..depth {
        let start = z * plane;
        if start >= flat.len() {
            levels.push(Vec::new());
            continue;
        }
        let end = (start + plane).min(flat.len());
        let slice = &flat[start..end];
        if slice.len() == plane && slice.iter().all(|&v| v == 0) {
            levels.push(Vec::new());
        } else {
            levels.push(slice.to_vec());
        }
    }
    levels
}

fn resize_level_plane(
    levels: &mut LevelGrid,
    old_w: usize,
    old_h: usize,
    new_w: usize,
    new_h: usize,
    new_d: usize,
) {
    if new_d < levels.len() {
        levels.truncate(new_d);
    }
    if (old_w, old_h) != (new_w, new_h) {
        let copy_w = old_w.min(new_w);
        let copy_h = old_h.min(new_h);
        let new_plane = new_w * new_h;
        let pure_growth = new_w >= old_w && new_h >= old_h;
        let y_only_growth = old_w == new_w && new_h > old_h;
        for level in levels.iter_mut() {
            if level.is_empty() {
                continue;
            }
            if y_only_growth && level.len() == old_w * old_h {
                level.resize(new_plane, 0);
                continue;
            }
            let mut next = vec![0u32; new_plane];
            for y in 0..copy_h {
                let old_row = y * old_w;
                if old_row >= level.len() {
                    break;
                }
                let avail = (level.len() - old_row).min(copy_w);
                let new_row = y * new_w;
                next[new_row..new_row + avail].copy_from_slice(&level[old_row..old_row + avail]);
            }
            if !pure_growth && next.iter().all(|&v| v == 0) {
                *level = Default::default();
            } else {
                *level = next.into();
            }
        }
    }
    if levels.len() < new_d {
        levels.resize_with(new_d, Default::default);
    }
}

fn object_class_id(vm: &Vm<'_>, id: u32) -> Option<u32> {
    vm.heap().allocated_class(id)
}

fn object_created(vm: &Vm<'_>, id: u32) -> Option<u32> {
    vm.heap().allocated_created_seq(id)
}

fn object_visual_kind(vm: &Vm<'_>, id: u32) -> Option<u8> {
    let class = object_class_id(vm, id)?;
    let tag = vm.world.class_tags.get(class as usize).copied().unwrap_or(0x20);
    Some(visual_kind(vm, class, tag))
}

/// Public entry point for the network journal, which needs the same atom-kind
/// mapping the snapshot builder uses.
pub fn live_object_kind(vm: &Vm<'_>, id: u32) -> Option<u8> {
    object_visual_kind(vm, id)
}

/// Whether `mob` has a map appearance of its own.
///
/// BYOND draws an atom directly on a turf; moving it into a locker, a transit
/// pod or any other atom's `.contents` removes that appearance even though its
/// outermost turf is unchanged (TG `reset_perspective`, byond-re 101e4d00's
/// `GetLocsAppearance` on `client.mob`). This is what decides whether the
/// `0x0007` self record stays full or becomes a bare `new` and then empty.
pub fn mob_has_map_appearance(vm: &Vm<'_>, mob: u32) -> bool {
    let loc = vm.field_by_name(Val::object(mob), "loc")
        .filter(|value| value.tag == 0x29 && value.data != u32::MAX);
    let Some(loc) = loc else { return false };
    if live_object_kind(vm, loc.data) != Some(0x0a) {
        return false;
    }
    vm.world.grid.borrow().positions.get(&loc.data)
        .is_some_and(|&(x, y, z)| x >= 1 && y >= 1 && z >= 1)
}

fn object_area_id(vm: &Vm<'_>, id: u32) -> Option<u32> {
    let value = field_of(vm, id, Some(vm.world.loc_id_spatial))?;
    (value.tag == 0x29 && value.data != u32::MAX).then_some(value.data)
}

/// Read the current VM state into a wire-serializable snapshot.
///
/// `preview` is the mob the self record starts from before a client binds its
/// own. The initial listener uses a wire-only placeholder. Map mobs are never borrowed: a
/// wandering NPC used as the placeholder disappeared from the map and lent its
/// look to every connecting client.
pub fn from_vm(vm: &Vm<'_>, resources: &[ResourceFile], preview: Option<u32>) -> WireWorld {
    #[derive(Clone, Copy)]
    struct VisualRecord {
        created: u32,
        id: u32,
        is_area: bool,
    }

    let (grid_w, grid_h, depth) = vm.world.grid.borrow().dimensions;
    // TG expands `world.maxx/maxy` at boot when map templates are loaded. The
    // static DMB grid is only the initial 17x30 lobby; stock DD sends the
    // expanded 25x32 world, so the wire snapshot must follow the live fields.
    let runtime_dim = |name: &str, fallback: i32| -> i32 {
        field_id(vm, name)
            .map(|id| vm.world.get(id))
            .and_then(|value| {
                let n = num_of(Some(value), fallback as f32);
                (n.is_finite() && n >= 1.0).then_some(n as i32)
            })
            .unwrap_or(fallback)
            .max(1)
    };
    let width = runtime_dim("maxx", grid_w).max(1).min(u16::MAX as i32) as u16;
    let height = runtime_dim("maxy", grid_h).max(1).min(u16::MAX as i32) as u16;
    let depth = depth.max(1).min(u16::MAX as i32) as u16;
    // The DMB stores the client's odd view diameter (world.view * 2 + 1).
    // Stock DD's bounds frame adds two tiles for the inner view and ten for
    // the initial window, then expands both by two after resource refresh.
    let clamp_view = |n: i32| n.max(1).min(0x7fff) as u16;
    let client_view_w = clamp_view(vm.view_size.0);
    let client_view_h = clamp_view(vm.view_size.1);
    let viewport = Viewport::from_view(client_view_w, client_view_h);
    let view_w = viewport.view_w;
    let view_h = viewport.view_h;
    let win_w = viewport.win_w;
    let win_h = viewport.win_h;
    let world_name = live_world_name(vm);
    let tile_w = vm.world.tile_w;
    let tile_h = vm.world.tile_h;
    let map_format = vm.world.map_format;
    // DD fixes the record's verb id width once, when the DMB loads.
    super::appearance::set_wide_verb_ids(vm.large_ids, vm.procs.len());
    // Stock uses the lazy-eye camera descriptor (48) only when the map fits
    // the viewport. Isometric maps suppress inview camera extras, but keep the
    // normal projection descriptor (3) on a scrolling grid.
    let map_scrolls = width >= view_w && height >= view_h;
    let view_mode = if map_scrolls { 3 } else { 48 };
    let mut turfs = if let Some(tiles) = &vm.world.tiles
        && tiles.dims().2 > 0
        && tiles.dims().0 == width
        && tiles.dims().1 == height
    {
        let mut ids = Vec::with_capacity(width as usize * height as usize * depth as usize);
        for z in 1..=depth {
            for y in 1..=height {
                for x in 1..=width {
                    let id = crate::engine::tiles::tile_id(x, y, z);
                    ids.push(if tiles.class_of(id).is_some() { id } else { u32::MAX });
                }
            }
        }
        ids
    } else {
        let grid = vm.world.grid.borrow();
        grid.turfs.clone()
    };
    if turfs.len() < width as usize * height as usize {
        turfs.resize(width as usize * height as usize, vm.world.default_turf);
    }

    // Split the map into the wire identity used in the grid and the VM object
    // that stores it. Instances of the world's default turf share appid 0 with
    // an empty cell; every other turf owns a creation-ordered appid.
    let mut turf_object_ids = Vec::with_capacity(turfs.len());
    let mut turf_default = Vec::with_capacity(turfs.len());
    let mut turf_area_ids = vec![0u32; turfs.len()];
    for (index, &id) in turfs.iter().enumerate() {
        let empty = id == 0 || id == u32::MAX;
        let default = empty || object_class_id(vm, id) == Some(vm.world.default_turf);
        turf_default.push(default);
        turf_object_ids.push(if default { 0 } else { id });
        if let Some(area) = object_area_id(vm, id) {
            turf_area_ids[index] = area;
        }
    }

    // Movables live in turf contents. Collect every z plane so a client that
    // changes z does not need a new boot snapshot. The preview mob's own
    // appearance is allocated after the client, so it is excluded from map
    // appid allocation.
    let mut movable_items = Vec::new();
    let mut seen_movables = std::collections::HashSet::new();
    let mut player: Option<WireObject> = None;
    {
        let contents = vm.world.contents.borrow();
        for z in 0..depth {
            for y in 0..height {
                for x in 0..width {
                    let index = grid_index(x as usize, y as usize, z as usize, width as usize, height as usize);
                    let Some(&turf) = turfs.get(index) else { continue };
                    for id in contents.get(turf).to_vec() {
                        if id == 0 || id == u32::MAX || !seen_movables.insert(id) {
                            continue;
                        }
                        let Some(kind) = object_visual_kind(vm, id) else { continue };
                        if kind != 0x08 && kind != 0x09 {
                            continue;
                        }
                        let dir = num_of(field_any(vm, id, "dir"), 2.0) as u8;
                        let item = WireObject { pixel: pixel_offsets(vm, id),
                            object_id: id,
                            reference: 0,
                            key: 0,
                            appid: 0,
                            x: x as u16,
                            y: y as u16,
                            z: z as u16,
                            dir,
                            kind,
                        };
                        if Some(id) == preview {
                            player = Some(item.clone());
                        }
                        movable_items.push(item);
                    }
                }
            }
        }
    }

    let mut player = player.unwrap_or_else(|| WireObject { pixel: [0; 4],
        // A preview mob in nullspace still names the body; it just has no tile.
        object_id: preview.filter(|&id| object_class_id(vm, id).is_some()).unwrap_or(0),
        reference: 0,
        key: 1,
        appid: 0,
        x: (width / 2).saturating_sub(1),
        y: (height / 2).saturating_sub(1),
        z: 0,
        dir: DIR_SOUTH,
        kind: 0x08,
    });

    // 0x0061 arms a cache centred on the player and clamped to the world. Its
    // footprint defines which atoms get an appearance body; atoms outside it
    // still reserve a creation-ordered appid.
    let (cache_w, cache_h) = viewport.cache();
    let half_x = cache_w / 2;
    let half_y = cache_h / 2;
    let origin_x = player.x.saturating_sub(half_x).min(width.saturating_sub(cache_w));
    let origin_y = player.y.saturating_sub(half_y).min(height.saturating_sub(cache_h));
    let mut visible_objects = std::collections::HashSet::new();
    let mut default_turf_used = false;
    let mut default_area_used = false;
    {
        let contents = vm.world.contents.borrow();
        for gy in 0..cache_h {
            for gx in 0..cache_w {
                let wx = origin_x as i32 + gx as i32;
                let wy = origin_y as i32 + gy as i32;
                if wx < 0 || wy < 0 || wx >= width as i32 || wy >= height as i32 {
                    continue;
                }
                let index = grid_index(wx as usize, wy as usize, player.z as usize, width as usize, height as usize);
                let Some(&turf) = turfs.get(index) else { continue };
                if turf_default[index] {
                    default_turf_used = true;
                } else {
                    visible_objects.insert(turf);
                }
                let area = turf_area_ids[index];
                if area == 0 {
                    default_area_used = true;
                    visible_objects.insert(0);
                } else if area != u32::MAX {
                    visible_objects.insert(area);
                }
                for id in contents.get(turf).to_vec() {
                    if id != 0 && id != u32::MAX {
                        visible_objects.insert(id);
                    }
                }
            }
        }
    }
    if player.object_id != 0 {
        visible_objects.insert(player.object_id);
    }

    // One list, ordered by VM creation sequence, drives both appid allocation
    // and compact area indexing. A hidden object keeps its id but gets no body.
    let mut records = Vec::new();
    let mut seen_records = std::collections::HashSet::new();
    for index in 0..turfs.len() {
        let turf = turfs[index];
        if turf_default[index] {
            continue;
        }
        if seen_records.insert((turf, false)) {
            if let Some(created) = object_created(vm, turf) {
                records.push(VisualRecord { created, id: turf, is_area: false });
            }
        }
        let area = turf_area_ids[index];
        let default_area = object_class_id(vm, area) == Some(vm.world.default_area);
        if area != 0 && area != u32::MAX && !default_area && seen_records.insert((area, true)) {
            if let Some(created) = object_created(vm, area) {
                records.push(VisualRecord { created, id: area, is_area: true });
            }
        }
    }
    for item in &movable_items {
        if item.object_id == player.object_id {
            continue;
        }
        if seen_records.insert((item.object_id, false)) {
            if let Some(created) = object_created(vm, item.object_id) {
                records.push(VisualRecord { created, id: item.object_id, is_area: false });
            }
        }
    }
    records.sort_by_key(|record| (record.created, record.id, record.is_area));

    let mut builder = Builder {
        vm,
        resources,
        // Appids 0 and 1 are the implicit default turf and area. Stock starts
        // its allocator at 2 even when neither default body is on the wire.
        next_appid: 2,
        by_object: HashMap::new(),
        old_bodies: HashMap::new(),
        by_key: HashMap::new(),
        sent_appids: HashSet::new(),
        default_turf_registered: false,
        default_area_registered: false,
        appearances: Vec::new(),
        visible_objects,
        area_appids: Vec::new(),
        bound_areas: HashSet::new(),
        by_area: HashMap::from([(0, 0)]),
        next_area_index: 1,
        default_turf_instance: None,
        layered_bodies: HashMap::new(),
        layered_values: HashMap::new(),
        layered_missed: HashMap::new(),
        layered_passing: HashMap::new(),
        provisional_reuses: 0,
    };
    builder.default_turf_instance = turfs.iter().enumerate()
        .find(|&(index, &id)| turf_default[index] && id != 0 && id != u32::MAX
            && object_class_id(vm, id).is_some())
        .map(|(_, &id)| id);
    if default_turf_used {
        builder.register_default_turf(true);
    }
    if default_area_used {
        builder.register_default_area(true);
    }
    for record in records {
        if record.is_area {
            builder.area_appid(record.id);
        } else {
            builder.appid_for(record.id);
        }
    }

    let mut turf_appids = Vec::with_capacity(turfs.len());
    for &id in &turf_object_ids {
        let appid = if id == 0 {
            0
        } else {
            builder.by_object.get(&id).copied().unwrap_or(0xffff)
        };
        turf_appids.push(appid);
    }
    let mut turf_area_index = Vec::with_capacity(turf_area_ids.len());
    for &area in &turf_area_ids {
        turf_area_index.push(if area == u32::MAX { 0xffff } else { builder.area_appid(area) });
    }

    // Every movable on the map is part of the scene, not only the ones inside
    // the boot cache: other clients log in elsewhere, and a viewport that moves
    // must find what is already there. Bodies exist for all of them.
    let mut objects: Vec<WireObject> = movable_items
        .into_iter()
        .filter(|item| item.object_id != player.object_id)
        .collect();
    for object in &mut objects {
        object.appid = builder.by_object.get(&object.object_id).copied().unwrap_or(0xffff);
    }
    // Refs are per table (Fugue `model/world.cpp`): the preview player owns
    // mob ref 0, other mobs follow it, and objs count from 0 in their own
    // table. Keys are one generation counter in scan order, with the player's
    // allocated after every movable as stock does (a map with one /obj gives
    // the player key 2).
    let mut refs = WireRefs::default();
    refs.reserve(Table::Mob, 0, 0);
    for object in &mut objects {
        let (reference, key) = refs.ensure(Table::for_kind(object.kind), object.object_id);
        object.reference = reference;
        object.key = key;
    }
    player.reference = 0;
    player.key = refs.next_key();
    if player.object_id != 0 {
        refs.assign(Table::Mob, player.object_id, 0, player.key);
    } else {
        refs.reserve(Table::Mob, 0, player.key);
    }

    let mut player_name = if player.object_id != 0 {
        text_of(vm, field_any(vm, player.object_id, "name"))
    } else {
        String::new()
    };
    if player_name.is_empty() {
        player_name = "player".to_string();
    }
    let player_icon = if player.object_id != 0 {
        builder.icon_ordinal(field_any(vm, player.object_id, "icon"))
    } else {
        0xffff
    };
    let player_state = if player.object_id != 0 {
        text_of(vm, field_any(vm, player.object_id, "icon_state"))
    } else {
        String::new()
    };
    let player_layer = if player.object_id != 0 {
        num_of(field_any(vm, player.object_id, "layer"), 4.0)
    } else {
        4.0
    };
    let player_verbs = if player.object_id != 0 {
        verb_ids(vm, field_any(vm, player.object_id, "verbs"))
    } else {
        Vec::new()
    };
    let client_verbs = verbs_for_class(vm, "/client");
    // The initial bind order is client, one reserved id, then mob. Assigning
    // the bodies directly keeps those ids distinct even if another atom shares
    // the same visual key.
    let client_appid = builder.alloc_appid();
    builder.put_visual(
        client_appid,
        0x20,
        b"client".to_vec(),
        0xffff,
        String::new(),
        DIR_SOUTH,
        0.0,
        &client_verbs,
        true,
        &VisualExtra::default(),
        None,
        None,
        &Layered::default(),
    );
    // Stock reserves two ids between the client and the player's boot
    // appearance. The first is also the allocator's first post-login id (6 in a
    // minimal world), so dynamic appearances land below the player exactly as
    // DreamDaemon's do.
    builder.alloc_appid();
    builder.alloc_appid();
    let player_appid = builder.alloc_appid();
    // Stock DD's initial player record uses the non-directional mob template.
    // The directional variants are only sent after the first movement. The
    // atom flags in that record are also the word the initial `0x0007` eye
    // block reports. TG inherits these from `/atom/movable`; DD reports the
    // inherited value even when the live instance left the var unmaterialised.
    let player_flags = if player.object_id != 0 {
        eye_flags(vm, player.object_id)
    } else {
        reserved_flags(vm)
    };
    let short = short_label(0x08, &player_state, &player_name);
    let player_body = appearance(&AppearanceParams {
        template: world::APP_MOB,
        id: player_appid,
        name: &player_name,
        icon: player_icon,
        icon_state: &player_state,
        short: &short,
        dir: player.dir,
        layer: Some(player_layer),
        verbs: &player_verbs,
        aflags: Some(player_flags),
        ..Default::default()
    }).unwrap_or_else(|| world::APP_MOB.to_vec());
    // A live player mob goes out through the same builder as its later
    // identity refreshes (`live_mob_appearance`), overlays included.
    let player_body = if player.object_id != 0 {
        let role = AtomRole::OwnMob { dir: player.dir, moved: false };
        atom_record_body(vm, resources, player.object_id, player_appid, role, &mut builder)
            .unwrap_or(player_body)
    } else {
        player_body
    };
    builder.appearances.push((player_appid, player_body));
    builder.sent_appids.insert(player_appid);
    let mut player_apps = HashMap::new();
    // Boot starts with one nondirectional look for every facing. Live steps are
    // per-connection and are kept on the connection, not in this shared map.
    for dir in ALL_DIRS {
        player_apps.insert(dir, player_appid);
    }
    player.appid = player_appid;

    // The login burst groups bodies the way stock does (player, client, turfs,
    // areas, movables); here they are only stored by id.
    builder.area_appids.sort_by_key(|(index, _)| *index);
    builder.area_appids.dedup_by_key(|(index, _)| *index);
    let mut visual_appids = builder.by_object.clone();
    for (area_id, index) in &builder.by_area {
        if let Ok(pos) = builder.area_appids.binary_search_by_key(index, |(idx, _)| *idx) {
            visual_appids.insert(*area_id, builder.area_appids[pos].1);
        }
    }
    // Boot ids are permanent. Stock's first post-login visual id is 6 in a
    // minimal world (the first of the two ids it leaves between the client and
    // the player), so the low-range cursor starts there and skips these.
    let mut appids = AppidAllocator::new(6, builder.next_appid);
    appids.reserve_boot(
        builder.appearances.iter().map(|(id, _)| *id).chain([client_appid, player_appid]),
    );
    let appearances: BTreeMap<u32, Vec<u8>> = builder.appearances.into_iter().collect();
    // DD interns every published appearance, including the boot snapshot's.
    // Register their bodies so a live look identical to one of them reuses its
    // id instead of allocating a second appid for the same bytes.
    for (&id, body) in &appearances {
        if body.len() >= 4 {
            appids.remember(id, body[4..].to_vec());
        }
    }

    let plane = width as usize * height as usize;
    let layered_missed: HashMap<_,_> = builder.layered_missed.into_iter()
        .map(|(value, (id,_))| (value,id)).collect();
    let mut overlays = OverlayOwners::default();
    for (&value, &(id,_)) in &builder.layered_values {
        overlays.aliases.entry(id).or_default().push(value);
    }
    for (&value, &id) in &layered_missed {
        overlays.aliases.entry(id).or_default().push(value);
    }
    let mut world = WireWorld {
        width,
        height,
        depth,
        win_w,
        win_h,
        view_w,
        view_h,
        world_name,
        tick_ms: tick_ms(vm),
        turf_ids: split_levels(turfs, plane, depth as usize).into(),
        turf_appids: split_levels(turf_appids, plane, depth as usize).into(),
        turf_area_index: split_levels(turf_area_index, plane, depth as usize).into(),
        area_appids: builder.area_appids.into(),
        area_index: builder.by_area,
        objects: ObjectIndex::default(),
        player: player.clone(),
        base_appid: player_appid,
        player_apps: player_apps.into(),
        client_appid,
        appearances: appearances.into(),
        appids,
        refs,
        visual_appids,
        view_mode,
        tile_w,
        tile_h,
        map_format,
        glide_size: if player.object_id != 0 {
            eye_number(vm, player.object_id, "glide_size", 0.0)
        } else {
            0.0
        },
        sight: if player.object_id != 0 { live_vision(vm, player.object_id).sight } else { 0 },
        see_in_dark: if player.object_id != 0 { live_vision(vm, player.object_id).see_in_dark } else { 2 },
        see_invisible: if player.object_id != 0 { live_vision(vm, player.object_id).see_invisible } else { 0 },
        eye_flags: player_flags,
        layered_appids: builder.layered_values,
        layered_missed,
        overlays,
        draw_geometry: Default::default(),
    };
    for object in objects {
        let id = object.object_id;
        world.objects.insert(object);
        world.refresh_draw_bounds(vm, resources, id);
    }
    world
}

/// Which wire record an atom's `0x0026` body is built for. The engine sends an
/// atom's one appearance wherever the atom goes out (the map cache, the `0x0076`
/// screen list, the client's own mob), overlays and underlays included
/// (ServerSendAppearanceMsg has no gate by kind or record; the screen-list
/// writer and the mob resync both name the atom's own appearance id). The roles
/// differ in how rustyond derives the record's fixed fields, and in whether a
/// movable's pixel offsets belong in the record or its inview entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomRole {
    /// A map turf, area, obj or mob.
    Map,
    /// One end of an `animate()` step. DD interns the atom's effective appearance
    /// here, so a movable's pixel offsets stay in the `0x0026` even though its
    /// ordinary map record carries them in the inview array instead.
    AnimationStep,
    /// A `client.screen` entry (map_view objects in secondary map controls too).
    Screen,
    /// The client's own mob, facing `dir`. `moved` marks the appearance
    /// `Atom_SetDir` creates on a changed nonzero step: raw `dir` plus the
    /// `0x200` movement flag. An unchanged step keeps the earlier appearance.
    OwnMob { dir: u8, moved: bool },
}

/// The `text` initial for a non-mob atom appearance.
///
/// A captured dd.exe 516.1667 `0x0026` sends an empty `text` for an unnamed map
/// obj even when its `icon_state` is `'blank'`; only a real name supplies an
/// initial. DreamSeeker also drops empty-named atoms from its right-click stack.
fn name_initial(name: &str) -> String {
    name.chars().next().map(|c| c.to_string()).unwrap_or_default()
}

/// Build a map atom's current `0x0026` record for a live appearance change.
///
/// Boot appearances come from the snapshot's `Builder`. A journaled change must
/// produce the same body from the live VM, including the variable tail that
/// carries `color`, `alpha`, `plane` and the other appearance vars.
pub fn map_appearance_body(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    object_id: u32,
    appid: u32,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    atom_record_body(vm, resources, object_id, appid, AtomRole::Map, sink)
}

/// Build the `0x0026` record for one end of an `animate()` step.
///
/// Unlike a normal map movable, the effective appearance DD interns for an
/// animation carries its pixel offsets in the variable tail. Keeping them here
/// gives the client distinct `from`/`to` appearances to interpolate, including
/// for nullspace objects reached through `vis_contents`.
pub(super) fn animation_appearance_body<'a>(
    source: &impl AppearanceSource<'a>,
    resources: &[ResourceFile],
    object_id: u32,
    appid: u32,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    atom_record_body(source, resources, object_id, appid, AtomRole::AnimationStep, sink)
}

/// The one `0x0026` record builder for atoms: map atoms, screen objects and the
/// client's own mob. Overlay and underlay members are built and interned through
/// `sink` first; the caller sends each member before the record
/// (`Client::send_appearance`, `ensure_appid`).
pub(super) fn atom_record_body<'a>(
    source: &impl AppearanceSource<'a>,
    resources: &[ResourceFile],
    object_id: u32,
    appid: u32,
    role: AtomRole,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    let vm = source.vm();
    let class_id = object_class_id(vm, object_id)?;
    let class_flags = vm.class_flags_rc.get(class_id as usize).copied().unwrap_or(0);
    let tag = vm.world.class_tags.get(class_id as usize).copied().unwrap_or(0x20);
    let kind = visual_kind(vm, class_id, tag);
    // dd.exe writes the instance's own name, or the DMB class record's initial
    // name when it has none. Inheriting `/turf`'s "turf" or `/obj`'s name here
    // made map-loaded floors/walls report the wrong name to the client hover and
    // right-click stack. An explicitly empty name remains a real value.
    let name_ids = field_ids(vm, "name");
    let own_name = source.named_own(object_id, &name_ids, false);
    let mut name = match own_name {
        Some(value) => text_of(vm, Some(value)),
        None => vm.class_obj_names.get(class_id as usize).cloned().unwrap_or_default(),
    };
    if name.is_empty() && own_name.is_none() && kind == 0x0A {
        name = vm.class_paths.get(class_id as usize)
            .and_then(|path| path.rsplit('/').next())
            .unwrap_or("turf")
            .to_string();
    }
    let icon = icon_ordinal(vm, resources, field_any(source, object_id, "icon"));
    // A runtime `icon_state = null` is a deliberate clear, not a request to
    // inherit the compiled state. TG does this to hide areas after LateInitialize;
    // using the fallback resolver here republished their compiled icons on the
    // 0x00f1 area-binding refresh.
    let icon_state = text_any_live(source, object_id, "icon_state");
    let dir = match role {
        AtomRole::OwnMob { dir, .. } => dir,
        _ => number_any(source, object_id, "dir").unwrap_or(2.0) as u8,
    };
    let layer = number_any(source, object_id, "layer").unwrap_or_else(|| default_layer(kind));
    let (record_template, short, word) = match role {
        // Every atom kind starts from its class's compiled flags word, unmasked
        // (MakeProtoObjAppearance copies it for turfs, objs and mobs, and the
        // area prototype does the same), so a turf compiled with `opacity = 1`
        // sends bit 0. `live_word` then applies the vars set on the instance. A
        // plain `/obj` has no density bit: the compiled word has none, whatever
        // the VM's movable default reads.
        AtomRole::Map | AtomRole::AnimationStep => {
            (template(kind, dir), name_initial(&name), class_flags)
        }
        AtomRole::Screen => {
            // HUD appearances use the first character of the object name, not
            // the icon state; the controlled screen probe pins this down.
            let short = name_initial(&name);
            // `0x200` is set while the screen-list writer sends an obj or mob
            // entry; the class record does not include it. A compile-time
            // invisibility clears the visible bit in `class_flags`, but TG sets
            // it later through `SetInvisibility()`, so clear it again from the
            // live value.
            let mut word = class_flags | 0x200;
            if number_any(source, object_id, "invisibility").is_some_and(|v| v != 0.0) {
                word &= !0x4;
            }
            (template(kind, dir), short, word)
        }
        // Stock DD's player record uses the non-directional mob template, with
        // the same word the `0x0007` eye block reports. A changed nonzero step
        // runs `Atom_SetDir`, which ORs 0x200 into that appearance's flags; an
        // unchanged step leaves the previously interned appearance alone.
        AtomRole::OwnMob { moved, .. } => (
            world::APP_MOB,
            short_label(0x08, &icon_state, &name),
            own_mob_word(eye_flags(vm, object_id), moved),
        ),
    };
    let mut record = AppearanceRecord::template(record_template)?;
    record.id = appid;
    let raw_name = text_bytes_of(vm, field_any(source, object_id, "name"));
    record.name = if raw_name.is_empty() { text_macro_bytes(&name) } else { raw_name };
    record.icon = icon;
    record.icon_state = icon_state;
    record.text = short;
    record.dir = dir;
    record.layer = layer;
    record.word = word;
    for (slot, name) in record.pointers.iter_mut().zip(POINTER_FIELDS) {
        if let Some(value) = field_any_live(source, object_id, name) {
            *slot = cursor_pointer(source, resources, value, sink);
        }
    }
    if role == AtomRole::Screen {
        // `screen_loc = null` is meaningful: TG uses it to hide HUD buttons.
        record.screen_loc = text_any_live(source, object_id, "screen_loc");
    }
    record.verbs = verb_ids(vm, field_any(source, object_id, "verbs"));
    fill_live_record(source, resources, object_id, &mut record, PixelOffsets::for_atom(role, kind));
    let mut layered = layered_ids(source, resources, Val::object(object_id), sink);
    if kind == 0x0A
        && let Some(app) = vm.world.liquid_overlay(vm, object_id)
    {
        layered.over.push(appearance_member(source, resources, app, sink));
    }
    record.overlays = sort_layered(&layered.over, false);
    record.underlays = sort_layered(&layered.under, true);
    Some(live_record_body(vm, &record))
}

fn appearance_var(vm: &Vm<'_>, value: Val, name: &str) -> Val {
    vm.appearance_field(value, vm.alloc_name(name))
}

fn appearance_number(vm: &Vm<'_>, value: Val, name: &str) -> Option<f32> {
    Some(appearance_var(vm, value, name))
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32())
        .filter(|v| v.is_finite())
}

const POINTER_FIELDS: [&str; 3] = ["mouse_over_pointer", "mouse_drag_pointer", "mouse_drop_pointer"];

fn cursor_pointer<'a>(
    source: &impl AppearanceSource<'a>, resources: &[ResourceFile], value: Val, sink: &mut dyn OverlaySink,
) -> Pointer {
    if value.tag == 0 { return Pointer::Number(0); }
    if value.tag == 0x2a {
        let n = value.as_f32();
        return Pointer::Number(if (0.0..=7.0).contains(&n) && n.fract() == 0.0 { n as u8 } else { 0 });
    }
    let app = source.vm().pointer_appearance(value);
    if app.tag != APPEARANCE { return Pointer::Number(0); }
    Pointer::Appearance(appearance_member(source, resources, app, sink).0)
}

fn appearance_member<'a>(
    source: &impl AppearanceSource<'a>, resources: &[ResourceFile], entry: Val, sink: &mut dyn OverlaySink,
) -> (u32, f32) {
    let vm = source.vm();
    if entry.tag != APPEARANCE {
        return (0xffff, f32::NAN);
    }
    // A value is immutable: its appid and layer are looked up once.
    if let Some(known) = sink.known(entry.data) {
        return known;
    }
    let layer = Some(vm.appearance_field(entry, vm.appearance_var_ids().layer))
        .filter(|v| v.tag == 0x2a)
        .map(|v| v.as_f32())
        .filter(|v| v.is_finite())
        .unwrap_or(-1.0);
    let missed = vm.icon_store.missed_ordinals();
    let provisional = sink.provisional_reuses();
    match appearance_value_body(source, resources, entry, sink) {
        Some(body) => {
            let keep = vm.icon_store.missed_ordinals() == missed && sink.provisional_reuses() == provisional;
            (sink.intern(entry.data, body, layer, keep), layer)
        }
        None => (0xffff, f32::NAN),
    }
}

/// The `(appid, layer)` lists for the overlays and underlays of `source` (an atom
/// or an appearance value). Each entry's body is built (its own overlays first)
/// and handed to `intern`, which returns the appid it goes out under. A null
/// entry is sent as 0xffff, as DD does.
fn layered_ids<'a>(
    source: &impl AppearanceSource<'a>,
    resources: &[ResourceFile],
    value: Val,
    sink: &mut dyn OverlaySink,
) -> Layered {
    let (over, under) = source.layers(value);
    let over = over.into_iter().map(|e| appearance_member(source, resources, e, sink)).collect();
    let under = under.into_iter().map(|e| appearance_member(source, resources, e, sink)).collect();
    Layered { over, under }
}

/// The `appearance_flags` part of an appearance value's word: bits 21 and up.
/// The low bits (visible, dir-valid, preserve-explicit-dir) come from the VM's
/// `AppearanceBits`, because dd.exe copies them from an overlay's source; a
/// source-less appearance has none. TILE_MOVER (0x800) does not
/// fit; it travels in the variable tail (ServerSendAppearanceMsg,
/// MakeProtoObjAppearance).
fn overlay_word(appearance_flags: u32) -> u32 {
    (appearance_flags & 0x7ff) << 21
}

fn appearance_word(appearance_flags: u32, bits: AppearanceBits) -> u32 {
    overlay_word(appearance_flags) | bits.word()
}

/// `Atom_SetDir` (101f9510) sets this bit on the mob's appearance flags when a
/// nonzero direction actually changes. It is part of the interned appearance,
/// so the `0x0026` and the `0x0007` appid both describe the same flagged look.
fn own_mob_word(base: u32, moved: bool) -> u32 {
    if moved { base | 0x200 } else { base }
}

/// Stock binds a /client appearance containing its current verb list and
/// mouse_pointer_icon in the first cursor slot, including the null default.
/// `client.color` rides on it the way an atom's colour rides on the atom's
/// appearance: a plain colour in the colour var, a matrix in the matrix var.
/// Stock's frame for `client.color = "#88aaff"` on a client with no verbs
/// carries 56 bytes, this record with the four colour bytes.
pub(super) fn client_appearance_body<'a>(
    source: &impl AppearanceSource<'a>, resources: &[ResourceFile], client: u32, verbs: &[u32],
    cursor: Val, pixel: [i16; 4], transform: Option<[f32; 6]>, sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    let mut record = AppearanceRecord::template(world::APP_CLIENT)?;
    record.id = 0;
    record.verbs = verbs.to_vec();
    record.pointers[0] = cursor_pointer(source, resources, cursor, sink);
    // A desktop bind carries its offsets in the eye state. Only animation
    // endpoints put all four offsets directly on the client appearance.
    record.vars.pixel = pixel;
    record.vars.transform = transform;
    let rgba = color_any(source, client);
    match color_value_own(source, client, rgba) {
        Some(ColorValue::Matrix(matrix)) => {
            record.vars.color = [255, 255, 255, rgba[3]];
            record.vars.color_matrix = Some(matrix);
        }
        Some(ColorValue::Plain(plain)) => record.vars.color = plain,
        None => record.vars.color = rgba,
    }
    Some(live_record_body(source.vm(), &record))
}

/// The `0x0026` body (id 0) of an appearance value: what an overlay or underlay
/// goes out as. Its own overlays are interned first.
fn appearance_value_body<'a>(
    source: &impl AppearanceSource<'a>,
    resources: &[ResourceFile],
    value: Val,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    let vm = source.vm();
    let text = |name: &str| text_of(vm, Some(appearance_var(vm, value, name)));
    let num = |name: &str| appearance_number(vm, value, name);
    let name = text("name");
    let icon_state = text("icon_state");
    let icon = icon_ordinal(vm, resources, non_null(appearance_var(vm, value, "icon")));
    let dir = num("dir").unwrap_or(2.0) as u8;
    let mut record = AppearanceRecord::template(template(0x09, dir))?;
    record.id = 0;
    record.text = short_label(0x09, &icon_state, &name);
    let own_text = text("text");
    if !own_text.is_empty() {
        record.text = own_text;
    }
    record.name = text_bytes_of(vm, Some(appearance_var(vm, value, "name")));
    record.suffix = text("suffix");
    record.icon = icon;
    record.icon_state = icon_state;
    record.dir = dir;
    // DD writes any negative (floating) layer as -1; the client resolves it.
    record.layer = num("layer").unwrap_or(-1.0);
    let flags = num("appearance_flags").map_or(0, |v| v as u32);
    for (slot, field) in record.pointers.iter_mut().zip(POINTER_FIELDS) {
        *slot = cursor_pointer(source, resources, appearance_var(vm, value, field), sink);
    }
    record.word = appearance_word(flags, vm.appearance_bits(value));
    let v = &mut record.vars;
    v.invisibility = num("invisibility").map_or(0, |n| clamp_i8(n) as u8);
    v.pixel = ["pixel_x", "pixel_y", "pixel_w", "pixel_z"].map(|n| num(n).map_or(0, clamp_i16));
    v.transform = vm.appearance_transform(value).filter(|m| *m != IDENTITY_TRANSFORM);
    let alpha = num("alpha").map(|a| a.clamp(0.0, 255.0) as u8);
    let mut rgba = [255u8; 4];
    if let Some((rgb, color_alpha)) = crate::runtime::colors::parse(&text("color")) {
        rgba[..3].copy_from_slice(&rgb.to_be_bytes()[1..]);
        if let Some(color_alpha) = color_alpha {
            rgba[3] = color_alpha;
        }
    }
    if let Some(a) = alpha {
        rgba[3] = a;
    }
    // A `color = list(...)` on an appearance value goes through the same
    // matrix reduction as an atom colour. TG's emissive blockers use an
    // alpha-only matrix, which reduces to plain black; leaving it as white is
    // what paints airlocks and air alarms white on the client.
    let mut matrix = None;
    match color_value_from(vm, appearance_var(vm, value, "color"), rgba) {
        Some(ColorValue::Plain(c)) => rgba = c,
        Some(ColorValue::Matrix(m)) => matrix = Some(m),
        None => {}
    }
    if let Some(a) = alpha {
        rgba[3] = a;
    }
    let has_matrix = matrix.is_some();
    v.color = if has_matrix { [255, 255, 255, rgba[3]] } else { rgba };
    v.color_matrix = matrix;
    v.blend_mode = num("blend_mode").map_or(0, |n| n.clamp(0.0, 255.0) as u8);
    v.plane = num("plane").map_or(0, clamp_i16);
    v.render_source = text("render_source");
    v.render_target = text("render_target");
    v.vis_flags = num("vis_flags").map_or(0, |n| n.clamp(0.0, 65535.0) as u16);
    // TILE_MOVER does not fit the word; it is bit 0 of the second flag word.
    v.flags2 = (flags >> 11) & 1;
    v.filters = filter_records(source, resources, vm.appearance_filters(value));
    let layered = layered_ids(source, resources, value, sink);
    record.overlays = sort_layered(&layered.over, false);
    record.underlays = sort_layered(&layered.under, true);
    Some(live_record_body(vm, &record))
}

/// Appearance-word bit for `image.override` (the image replaces its loc's own
/// appearance on that client).
pub const IMAGE_OVERRIDE_BIT: u32 = 0x40000;

/// The `0x0026` body of a `/image`. An image is not an atom: no name fallback
/// to the type, no density, opacity, verbs or mouse-proc bits, so its word is
/// the visible bit plus `override`. `text` is only what the image sets.
pub(super) fn image_appearance_body<'a>(
    source: &impl AppearanceSource<'a>,
    resources: &[ResourceFile],
    object_id: u32,
    appid: u32,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    let vm = source.vm();
    let mut record = AppearanceRecord::template(world::APP_OBSTACLE)?;
    record.id = appid;
    record.name = text_bytes_of(vm, field_any_live(source, object_id, "name"));
    record.icon = icon_ordinal(vm, resources, field_any_live(source, object_id, "icon"));
    record.icon_state = text_any_live(source, object_id, "icon_state");
    record.dir = number_any(source, object_id, "dir").unwrap_or(2.0) as u8;
    record.layer = number_any(source, object_id, "layer").unwrap_or(-1.0);
    // No derived label: `text` is only what the image sets (filled below).
    record.text = String::new();
    let overrides = field_any(source, object_id, "override").is_some_and(|v| v.truthy());
    record.word = 0x04 | if overrides { IMAGE_OVERRIDE_BIT } else { 0 };
    for (slot, name) in record.pointers.iter_mut().zip(POINTER_FIELDS) {
        if let Some(value) = field_any_live(source, object_id, name) {
            *slot = cursor_pointer(source, resources, value, sink);
        }
    }
    fill_live_record(source, resources, object_id, &mut record, PixelOffsets::Image);
    let layered = layered_ids(source, resources, Val::object(object_id), sink);
    record.overlays = sort_layered(&layered.over, false);
    record.underlays = sort_layered(&layered.under, true);
    Some(live_record_body(vm, &record))
}

/// Build one screen atom's `0x0026` body (id 0) from the live VM, as the HUD
/// builder does, for appearances that live outside a client's HUD table
/// (animate() steps).
pub(super) fn screen_appearance_body<'a>(
    source: &impl AppearanceSource<'a>,
    resources: &[ResourceFile],
    object_id: u32,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    atom_record_body(source, resources, object_id, 0, AtomRole::Screen, sink)
}

/// Read one client's live `screen` list into generated HUD frames.
///
/// `appid_base` is the first unused id of the shared allocator: stock DD gives
/// screen atoms the next appearance ids after the scene it has published.
/// `alloc_ref(object, wire_kind)` returns the atom's table ref and generation
/// key; the `0x0076` version is that key.
fn hud_from_vm_with(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    objects: &[u32],
    fields: &HashMap<u32, PreparedAppearanceFields>,
    previous: Option<&WireHud>,
    unchanged: &HashSet<u32>,
    appid_base: u32,
    alloc_ref: &mut dyn FnMut(u32, u8) -> (u32, u16),
    sink: &mut dyn OverlaySink,
    rebuilt_out: &mut usize,
) -> WireHud {
    let mut by_object = HashMap::new();
    let mut old_bodies = HashMap::new();
    let mut sent_appids = HashSet::new();
    let mut prev_placements = HashMap::new();
    let mut next_appid = appid_base;
    if let Some(previous) = previous {
        for (appid, body) in &previous.appearances {
            old_bodies.insert(*appid, body.as_slice());
            sent_appids.insert(*appid);
            next_appid = next_appid.max(appid.saturating_add(1));
        }
        for p in &previous.placements {
            by_object.insert(p.object_id, p.appid);
            if !unchanged.is_empty() {
                prev_placements.entry(p.object_id).or_insert(*p);
            }
        }
    }
    let mut builder = Builder {
        vm,
        resources,
        next_appid,
        by_object,
        old_bodies,
        by_key: HashMap::new(),
        sent_appids,
        default_turf_registered: false,
        default_area_registered: false,
        appearances: Vec::new(),
        visible_objects: HashSet::new(),
        area_appids: Vec::new(),
        bound_areas: HashSet::new(),
        by_area: HashMap::new(),
        next_area_index: 1,
        default_turf_instance: None,
        layered_bodies: HashMap::new(),
        layered_values: HashMap::new(),
        layered_missed: HashMap::new(),
        layered_passing: HashMap::new(),
        provisional_reuses: 0,
    };
    let mut placements = Vec::with_capacity(objects.len());
    for &object_id in objects {
        if unchanged.contains(&object_id)
            && let Some(&old_p) = prev_placements.get(&object_id)
            && builder.old_bodies.contains_key(&old_p.appid)
        {
            let (ref_id, key) = alloc_ref(object_id, old_p.kind);
            placements.push(WireHudPlacement {
                object_id, ref_id, key, ver: key,
                appid: old_p.appid, kind: old_p.kind, icon: old_p.icon,
            });
            continue;
        }
        *rebuilt_out += 1;
        if let Some((appid, kind, icon)) = builder.register_hud(object_id, fields.get(&object_id), sink) {
            let (ref_id, key) = alloc_ref(object_id, kind);
            // Stock's `0x0076` version is the same generation key published in
            // boot `0x0008` for that inview record.
            placements.push(WireHudPlacement { object_id, ref_id, key, ver: key, appid, kind, icon });
        }
    }
    builder.appearances.sort_by_key(|(id, _)| *id);
    WireHud { appearances: builder.appearances, placements }
}

/// The atoms in a client's `screen` list, in list order; `None` when it has no list.
pub(super) fn screen_objects(vm: &Vm<'_>, client_id: u32) -> Option<Vec<u32>> {
    let screen = vm.field_by_name(Val::object(client_id), "screen").filter(|v| v.tag == 0x28)?;
    Some(vm.lists().with_positions(screen.data, |items| items.iter()
        .filter(|item| item.tag == 0x29).map(|item| item.data).collect()))
}

/// A digest of everything a client's HUD snapshot is built from: the `screen`
/// list in order and, for each atom on it, its class, creation number and
/// every stored field. List-valued fields (overlays, verbs, a `color` matrix
/// and its rows, filters) add their items two levels deep; the datums in
/// `filters` and a `transform` matrix add their own fields, with their lists
/// and matrices. Equal digests mean `hud_from_vm` would build the same
/// snapshot. Everything is read in place with an Fx-style mix, so an
/// unchanged HUD costs a walk over its fields.
#[cfg(test)]
pub fn hud_fingerprint(vm: &Vm<'_>, client_id: u32) -> Option<u64> {
    let screen = screen_list(vm, client_id)?;
    let ids = vm.appearance_var_ids();
    Some(Digest { read: vm, transform: ids.transform, filters: ids.lists[3] }.screen(screen))
}

/// Digest of a single atom's appearance-relevant physical state (same basis as
/// `hud_fingerprint`), used to skip rebuilding unchanged own-mob identities.
pub fn atom_appearance_digest(vm: &Vm<'_>, object: u32) -> u64 {
    let ids = vm.appearance_var_ids();
    Digest { read: vm, transform: ids.transform, filters: ids.lists[3] }.object(object, 2, true)
}

#[derive(Debug)]
pub(super) enum HudFingerprintResult {
    Unchanged(u64),
    Changed(u64, Vec<(u32, u64)>),
}

impl HudFingerprintResult {
    pub(super) fn screen(&self) -> u64 {
        match *self {
            Self::Unchanged(fp) | Self::Changed(fp, _) => fp,
        }
    }
}

pub(super) fn hud_fingerprint_with_objects(
    vm: &Vm<'_>,
    client_id: u32,
    previous: Option<u64>,
) -> Option<HudFingerprintResult> {
    let screen = screen_list(vm, client_id)?;
    let ids = vm.appearance_var_ids();
    Some(Digest { read: vm, transform: ids.transform, filters: ids.lists[3] }
        .screen_with_objects(screen, previous))
}

fn screen_list(vm: &Vm<'_>, client_id: u32) -> Option<u32> {
    vm.field_by_name(Val::object(client_id), "screen").filter(|v| v.tag == 0x28).map(|v| v.data)
}

#[cfg(test)]
pub(super) fn prepare_hud_fields(
    vm: &Vm<'_>, clients: impl IntoIterator<Item = u32>, workers: &crate::engine::jobs::LinkWorkers,
) -> HashMap<u32, PreparedAppearanceFields> {
    let mut objects = HashSet::new();
    for client_id in clients {
        if let Some(items) = screen_objects(vm, client_id) {
            objects.extend(items);
        }
    }
    prepare_hud_fields_for_objects(vm, objects, workers)
}

/// Prepare fields only for HUD objects whose individual digest changed (or are
/// new). Shared objects need one row for the whole flush. Workers never intern
/// icons or wire IDs.
pub(super) fn prepare_hud_fields_for_objects(
    vm: &Vm<'_>, objects: HashSet<u32>, workers: &crate::engine::jobs::LinkWorkers,
) -> HashMap<u32, PreparedAppearanceFields> {
    if objects.is_empty() { return HashMap::new(); }
    let objects: Vec<_> = objects.into_iter().collect();
    let plan = AppearanceFieldPlan::new(vm);
    let batches: Vec<_> = objects.chunks(16).map(|_| std::sync::OnceLock::new()).collect();
    let jobs = &vm.engine.jobs;
    jobs.with_frozen_world(vm.world.shared(), |world, _| {
        jobs.run_link_jobs(workers, batches.len(), |i| {
            let batch: Vec<_> = objects[i * 16..].iter().take(16)
                .filter_map(|&id| Some((id, plan.prepare(world, id, None)?))).collect();
            assert!(batches[i].set(batch).is_ok(), "one result per HUD batch");
        });
    });
    batches.into_iter().flat_map(|batch| batch.into_inner().expect("joined HUD preparation")).collect()
}

/// Resolve DM names before reservation. Each worker writes a distinct result
/// slot, so publication can keep the original link and allocator order.
pub(super) fn hud_fingerprints_with_objects(
    vm: &Vm<'_>, clients: &[(u64, u32, Option<u64>)], workers: &crate::engine::jobs::LinkWorkers,
) -> Vec<Option<HudFingerprintResult>> {
    let screens: Vec<_> = clients.iter().map(|&(_, id, prev)| (screen_list(vm, id), prev)).collect();
    let results: Vec<_> = screens.iter().map(|_| std::sync::OnceLock::new()).collect();
    if screens.iter().any(|(s, _)| s.is_some()) {
        let ids = vm.appearance_var_ids();
        let (transform, filters) = (ids.transform, ids.lists[3]);
        let jobs = &vm.engine.jobs;
        jobs.with_frozen_world(vm.world.shared(), |world, _| {
            jobs.run_link_jobs(workers, screens.len(), |i| {
                if let (Some(screen), prev) = screens[i] {
                    let reader = FrozenHud { world, retry: std::cell::Cell::new(false) };
                    let digest = Digest { read: &reader, transform, filters }.screen_with_objects(screen, prev);
                    if !reader.retry.get() {
                        results[i].set(digest).expect("one digest per link");
                    }
                }
            });
        });
    }
    results.into_iter().map(std::sync::OnceLock::into_inner).collect()
}

#[cfg(test)]
pub(super) fn hud_fingerprints(
    vm: &Vm<'_>, clients: &[(u64, u32)], workers: &crate::engine::jobs::LinkWorkers,
) -> Vec<Option<u64>> {
    let wrapped: Vec<_> = clients.iter().map(|&(conn, id)| (conn, id, None)).collect();
    hud_fingerprints_with_objects(vm, &wrapped, workers)
        .into_iter()
        .map(|res| res.map(|r| r.screen()))
        .collect()
}

/// FxHash's step: rotate, xor, multiply.
fn mix(h: u64, x: u64) -> u64 {
    (h.rotate_left(5) ^ x).wrapping_mul(0x517c_c1b7_2722_0a95)
}

fn val_word(v: Val) -> u64 {
    (u64::from(v.tag) << 32) | u64::from(v.data)
}

trait HudRead {
    fn positions<R>(&self, id: u32, f: impl FnOnce(&[Val]) -> R) -> R;
    fn fields(&self, object: u32, visit: impl FnMut(u32, Val)) -> Option<(u32, u32)>;
}

impl HudRead for Vm<'_> {
    fn positions<R>(&self, id: u32, f: impl FnOnce(&[Val]) -> R) -> R {
        self.lists().with_positions(id, f)
    }
    fn fields(&self, object: u32, mut visit: impl FnMut(u32, Val)) -> Option<(u32, u32)> {
        let heap = self.heap();
        let class = heap.allocated_class(object)?;
        let serial = heap.allocated_created_seq(object).expect("allocated slot");
        let mut fields = Vec::new();
        heap.allocated_own_fields(object, &mut fields);
        for (field, value) in fields {
            visit(field, value);
        }
        Some((class, serial))
    }
}

struct FrozenHud<'w, 'r> {
    world: &'w crate::engine::world_read::WorldRead<'r>,
    retry: std::cell::Cell<bool>,
}

impl HudRead for FrozenHud<'_, '_> {
    fn positions<R>(&self, id: u32, f: impl FnOnce(&[Val]) -> R) -> R {
        match self.world.lists().positions(id) {
            Some(items) => f(items),
            // The live digest reads physical positions, even for a retired list.
            None => { self.retry.set(true); f(&[]) }
        }
    }
    fn fields(&self, object: u32, visit: impl FnMut(u32, Val)) -> Option<(u32, u32)> {
        if crate::engine::tiles::is_tile(object) {
            // The frozen tile projection omits erased coordinate creation stamps.
            self.retry.set(true);
            return None;
        }
        self.world.allocated_arena_fields(object, visit)
    }
}

/// Fingerprint every physical field, including detached values outside the wire-name cache.
fn digest_object(read: &impl HudRead, object: u32, field_hash: impl Fn(u32, Val) -> u64) -> u64 {
    let mut fields = 0u64;
    let header = read.fields(object, |field, v| fields = fields.wrapping_add(field_hash(field, v)));
    header.map_or(0, |(class, serial)| mix(u64::from(class), u64::from(serial)).wrapping_add(fields))
}

#[cfg(test)]
#[test]
fn hud_digest_includes_the_serial_and_every_physical_tombstone_field() {
    crate::runtime::with_test_vm(|vm| {
        let heap = vm.heap();
        let id = heap.alloc(0, &[]);
        let serial = heap.created_seq(id);
        heap.tombstone(id);
        let header = mix(u64::from(crate::runtime::DELETED_CLASS), u64::from(serial));
        let entry = |field, value| mix(u64::from(field), val_word(value));
        let digest = || digest_object(vm, id, entry);
        assert_eq!(digest(), header);
        // Two aliases carry different values. The third field has never been resolved by the wire.
        for (field, value) in [(41, 7.0), (42, 9.0), (1001, 12.0)] {
            heap.allocated_set(id, field, Val::num(value));
        }
        let expected = header.wrapping_add(entry(41, Val::num(7.0)))
            .wrapping_add(entry(42, Val::num(9.0))).wrapping_add(entry(1001, Val::num(12.0)));
        assert_eq!(digest(), expected);
        heap.allocated_set(id, 1001, Val::null());
        assert_ne!(digest(), expected);
        assert_eq!(digest_object(vm, heap.arena_len(), entry), 0);
    });
}

struct Digest<'r, R> {
    read: &'r R,
    transform: u32,
    filters: u32,
}

#[cfg(test)]
#[test]
fn batched_hud_digest_matches_live_rows_and_retries_packed_coordinates() {
    use crate::engine::{jobs::{JobSystem, LinkWorkers}, tiles::{Proto, TileMap, tile_id}};
    use std::rc::Rc;
    crate::runtime::with_test_vm(|vm| {
        vm.engine.jobs = JobSystem::new(2);
        let workers = LinkWorkers::default();
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto { class: vm.world.default_turf, area };
        let map = Rc::new(TileMap::new(vm.type_field, vm.density_id, vm.opacity_id, vec![],
            vm.world.ref_counts.clone(), vm.world.next_object_creation.clone()));
        map.resize_xy(1, 1);
        map.grow_z(1, proto);
        Rc::get_mut(&mut vm.world).unwrap().tiles = Some(map.clone());
        let tile = tile_id(1, 1, 1);

        let ids = vm.appearance_var_ids();
        let screen_id = vm.alloc_name("screen");
        let scalar = vm.alloc_name("hud_fixture_value");
        let list = |items| Val { tag: 0x28, data: vm.lists().create(items, false) };
        let heap = vm.heap();
        let tombstone = heap.alloc(0, &[]);
        heap.tombstone(tombstone);
        heap.allocated_set(tombstone, scalar, Val::num(9.0));
        let matrix = heap.alloc(0, &[(scalar, Val::num(2.0))]);
        let filters = list(vec![Val::object(tombstone)]);
        let rows = list(vec![list(vec![Val::num(5.0)])]);
        let atom = heap.alloc(0, &[(ids.transform, Val::object(matrix)), (ids.lists[3], filters), (scalar, rows)]);
        let make_client = |items| heap.alloc(0, &[(screen_id, list(items))]);
        let a = make_client(vec![Val::object(atom), Val::object(tombstone)]);
        let b = make_client(vec![Val::object(tombstone), Val::object(atom)]);
        let c = make_client(vec![Val::object(tile)]);
        let clients = [(1, a), (2, b), (3, c)];
        let check = || {
            let digests = hud_fingerprints(vm, &clients, &workers);
            assert_eq!(digests[0], hud_fingerprint(vm, a));
            assert_eq!(digests[1], hud_fingerprint(vm, b));
            assert_ne!(digests[0], digests[1], "screen list order");
            assert!(digests[2].is_none());
            [digests[0].unwrap(), hud_fingerprint(vm, c).unwrap()]
        };
        let before = check();
        heap.allocated_set(tombstone, scalar, Val::num(11.0));
        map.erase(tile);
        let after = check();
        assert_ne!(before[0], after[0], "nested physical tombstone field");
        assert_ne!(before[1], after[1], "erased turf fallback retains its physical identity");
    });
}

impl<R: HudRead> Digest<'_, R> {
    #[cfg(test)]
    fn screen(&self, id: u32) -> u64 {
        self.read.positions(id, |items| {
            let mut h = 0;
            for item in items.iter().filter(|item| item.tag == 0x29) {
                h = mix(h, u64::from(item.data));
                h = mix(h, self.object(item.data, 2, true));
            }
            h
        })
    }

    fn screen_with_objects(&self, id: u32, previous: Option<u64>) -> HudFingerprintResult {
        self.read.positions(id, |items| {
            let mut h = 0;
            let mut objects = Vec::with_capacity(items.len());
            for item in items.iter().filter(|item| item.tag == 0x29) {
                let obj = self.object(item.data, 2, true);
                h = mix(h, u64::from(item.data));
                h = mix(h, obj);
                objects.push((item.data, obj));
            }
            if previous == Some(h) {
                HudFingerprintResult::Unchanged(h)
            } else {
                HudFingerprintResult::Changed(h, objects)
            }
        })
    }
    /// An object's class, creation number and fields, order-independent (a
    /// field map need not iterate in a fixed order). `atom` marks a screen
    /// atom, whose `filters` and `transform` datums are followed.
    fn object(&self, object: u32, depth: u32, atom: bool) -> u64 {
        digest_object(self.read, object, |id, v| {
            let mut e = mix(u64::from(id), val_word(v));
            if depth > 0 {
                match v.tag {
                    0x28 => e = mix(e, self.list(v.data, depth - 1, !atom || id == self.filters)),
                    0x29 if !atom || id == self.transform => e = mix(e, self.object(v.data, depth - 1, false)),
                    _ => {}
                }
            }
            e
        })
    }

    /// A list's items in order; nested lists to `depth`, and datum items when
    /// `datums`.
    fn list(&self, list: u32, depth: u32, datums: bool) -> u64 {
        self.read.positions(list, |items| {
            let mut h = 0;
            for &item in items {
                h = mix(h, val_word(item));
                match item.tag {
                    0x28 if depth > 0 => h = mix(h, self.list(item.data, depth - 1, false)),
                    0x29 if datums => h = mix(h, self.object(item.data, depth, false)),
                    _ => {}
                }
            }
            h
        })
    }
}

/// An `OverlaySink` that only reads overlay ids already interned into the scene.
/// The HUD builder takes a contiguous run of ids from the shared allocator, so
/// its overlay members are interned (with `LiveOverlays`) before that run is
/// chosen, and the build itself must not allocate.
struct InternedOverlays<'a>(&'a HashMap<u32, (u32, f32)>, &'a HashMap<u32, (u32, f32, bool)>);

impl OverlaySink for InternedOverlays<'_> {
    fn known(&mut self, value: u32) -> Option<(u32, f32)> {
        self.0.get(&value).copied().or_else(|| self.1.get(&value).map(|&(id, layer, _)| (id, layer)))
    }

    fn intern(&mut self, _value: u32, _body: Vec<u8>, _layer: f32, _keep: bool) -> u32 {
        // Unreachable: `WireWorld::hud_from_vm` interns every member first.
        debug_assert!(false, "HUD overlay member was not interned before the build");
        0xffff
    }
}

fn encode_rle(w: &mut Writer, ids: &[u32]) {
    // The decoder holds a current value. Stock DD emits that value once per
    // chunk (up to 256 cells), followed by a repeat marker for the remaining
    // cells in the chunk. It only omits the very first literal when the value
    // already equals the decoder's initial 0xffff.
    let mut current = 0xffffu32;
    let mut emitted = false;
    let mut i = 0usize;
    while i < ids.len() {
        let value = ids[i];
        let mut run = 1usize;
        while i + run < ids.len() && ids[i + run] == value {
            run += 1;
        }
        let mut remaining = run;
        let mut first_chunk = true;
        while remaining > 0 {
            let omit_literal = first_chunk && !emitted && value == current;
            if !omit_literal {
                w.u32le(value);
            }
            let n = remaining.min(256);
            if n > 1 {
                w.u32le(0xffff_ffff).u8((n - 2) as u8);
            }
            remaining -= n;
            first_chunk = false;
        }
        current = value;
        emitted = true;
        i += run;
    }
}

/// Build the `0x0026` body for a live `/client/mob`.
///
/// `appid` is already the id this appearance will be published under. Movement
/// callers build at 0 and let the server intern the result on that connection,
/// so identical directional looks share one appid as DD's appearance tree does.
/// The boot snapshot's player atom and its inview record use the base id, so
/// identity refreshes can still build at that existing id.
pub fn live_mob_appearance(
    vm: &Vm<'_>,
    resources: &[ResourceFile],
    mob: u32,
    appid: u32,
    dir: u8,
    moved: bool,
    sink: &mut dyn OverlaySink,
) -> Option<Vec<u8>> {
    atom_record_body(vm, resources, mob, appid, AtomRole::OwnMob { dir, moved }, sink)
}

impl WireWorld {
    /// Only the stores read by a map encoder. Allocation tables and VM-side
    /// caches stay with the live scene. Large read stores share their version.
    pub(super) fn send_snapshot(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            depth: self.depth,
            win_w: self.win_w,
            win_h: self.win_h,
            view_w: self.view_w,
            view_h: self.view_h,
            world_name: String::new(),
            tick_ms: self.tick_ms,
            turf_ids: Default::default(),
            turf_appids: self.turf_appids.clone(),
            turf_area_index: self.turf_area_index.clone(),
            area_appids: self.area_appids.clone(),
            area_index: Default::default(),
            objects: self.objects.clone(),
            player: self.player.clone(),
            base_appid: self.base_appid,
            player_apps: self.player_apps.clone(),
            client_appid: self.client_appid,
            appearances: self.appearances.clone(),
            appids: Default::default(),
            refs: Default::default(),
            visual_appids: Default::default(),
            view_mode: self.view_mode,
            tile_w: self.tile_w,
            tile_h: self.tile_h,
            map_format: self.map_format,
            glide_size: self.glide_size,
            sight: self.sight,
            see_in_dark: self.see_in_dark,
            see_invisible: self.see_invisible,
            eye_flags: self.eye_flags,
            layered_appids: Default::default(),
            layered_missed: Default::default(),
            overlays: Default::default(),
            draw_geometry: Default::default(),
        }
    }

    pub fn viewport(&self) -> Viewport {
        Viewport {
            view_w: self.view_w,
            view_h: self.view_h,
            win_w: self.win_w,
            win_h: self.win_h,
            margin: BASE_MARGIN,
        }
    }

    /// 0x003e map/view bounds. `second` is the post-refresh expansion stock DD
    /// sends after the client has loaded its resources.
    #[cfg(test)]
    pub fn bounds_body(&self, second: bool) -> Vec<u8> {
        self.bounds_body_with(second, self.viewport())
    }

    pub fn bounds_body_with(&self, second: bool, view: Viewport) -> Vec<u8> {
        let (margin, ww, wh, vw, vh) = if second {
            let (cw, ch) = view.cache();
            (view.margin, cw, ch, view.live_view_w(), view.live_view_h())
        } else {
            ([1, 1, 1, 1], view.win_w, view.win_h, view.view_w, view.view_h)
        };
        let mut w = Writer::with_capacity(24);
        w.u16le(self.width)
            .u16le(self.height)
            .u16le(ww)
            .u16le(wh)
            .u16le(vw)
            .u16le(vh)
            .u16le(view.view_w.saturating_sub(2))
            .u16le(view.view_h.saturating_sub(2))
            .u16le(margin[0])
            .u16le(margin[1])
            .u16le(margin[2])
            .u16le(margin[3]);
        w.into_vec()
    }

    /// Side of the square map cache Stock DD sends in `0x0061`/`0x0020`.
    /// Kept for the capture tests; live bodies use the rectangular `Viewport`.
    #[cfg(test)]
    fn map_span(&self) -> u16 {
        self.view_w.saturating_add(10)
    }

    fn footprint(&self, origin_x: u16, origin_y: u16, view: Viewport) -> Vec<(u16, u16)> {
        let (cache_w, cache_h) = view.cache();
        let cap = usize::from(cache_w.min(self.width)).saturating_mul(usize::from(cache_h.min(self.height)));
        let mut cells = Vec::with_capacity(cap);
        for y in 0..cache_h {
            for x in 0..cache_w {
                let wx = origin_x as i32 + x as i32;
                let wy = origin_y as i32 + y as i32;
                if wx >= 0 && wy >= 0 && wx < self.width as i32 && wy < self.height as i32 {
                    cells.push((wx as u16, wy as u16));
                }
            }
        }
        cells
    }

    /// Top-left of the map cache. Stock DD centres the expanded cache on the
    /// player using the left/bottom overscan margins, then clamps to the world.
    fn origin(&self, x: u16, y: u16, view: Viewport) -> (u16, u16) {
        let (cache_w, cache_h) = view.cache();
        let left_half = (view.win_w.saturating_add(2) / 2)
            .saturating_add(view.margin[0])
            .saturating_sub(2);
        let bottom_half = (view.win_h.saturating_add(2) / 2)
            .saturating_add(view.margin[1])
            .saturating_sub(2);
        (
            x.saturating_sub(left_half).min(self.width.saturating_sub(cache_w)),
            y.saturating_sub(bottom_half).min(self.height.saturating_sub(cache_h)),
        )
    }

    /// The cells of the cache centred on `(x, y)` that a client holding the
    /// cache at `old` (its origin) does not have, in wire order. The client
    /// keeps the overlap and drops the rest by geometry.
    pub fn cache_gain(&self, x: u16, y: u16, view: Viewport, old: (u16, u16)) -> Vec<(u16, u16)> {
        let (ox, oy) = self.origin(x, y, view);
        let (cache_w, cache_h) = view.cache();
        let kept = |cx: u16, cy: u16| {
            cx >= old.0 && u32::from(cx - old.0) < u32::from(cache_w)
                && cy >= old.1 && u32::from(cy - old.1) < u32::from(cache_h)
        };
        self.footprint(ox, oy, view).into_iter().filter(|&(cx, cy)| !kept(cx, cy)).collect()
    }

    /// `0x0014` for a cache recentred on `(x, y)` from origin `old`, and the
    /// `0x0020` that follows it, over the same new cells. DD sends this when
    /// the view centre drifts more than 4 tiles from where the cache was last
    /// centred on the same z (byond-re 101e3f60 recentre test, 101dc390 turf
    /// message).
    pub fn cache_delta_bodies(
        &self,
        x: u16,
        y: u16,
        z: u16,
        view: Viewport,
        old: (u16, u16),
        bound: &mut HashSet<u32>,
    ) -> (Vec<u8>, Vec<u8>) {
        let (ox, oy) = self.origin(x, y, view);
        let cells = self.cache_gain(x, y, view, old);
        let mut map = Writer::with_capacity(cells.len() * 5 + 8);
        map.u16le(ox).u16le(oy).u16le(z);
        let ids: Vec<u32> = cells.iter().map(|&(cx, cy)| self.turf_appid(cx, cy, z)).collect();
        encode_rle(&mut map, &ids);
        (map.into_vec(), self.area_grid(&cells, z, bound))
    }

    /// The cache origin `(x, y)` a client centred on `(x, y)` gets.
    pub fn cache_origin(&self, x: u16, y: u16, view: Viewport) -> (u16, u16) {
        self.origin(x, y, view)
    }

    /// The view's origin tile as `0x0007` flags 0x08/0x10 and the `0x0008`
    /// header carry it: centred on the eye, clamped to the world, and never
    /// sent for a map that fits the view or an isometric one (`None`).
    pub fn view_origin_clamped(&self, x: u16, y: u16, view: Viewport) -> Option<(u16, u16)> {
        if self.map_format == MAP_ISOMETRIC || !self.scrolls(view) {
            return None;
        }
        let (ox, oy) = self.view_origin(x, y, view);
        let width = view.live_view_w();
        let height = view.live_view_h();
        Some((
            (ox.max(0) as u16).min(self.width.saturating_sub(width)),
            (oy.max(0) as u16).min(self.height.saturating_sub(height)),
        ))
    }

    /// `0x0008` with only the header's origin words that changed and empty
    /// arrays: dd.exe sends one on each step that moves the view origin
    /// (`tests/live/check_vision.py`).
    pub fn view_origin_body(sent: (u16, u16), now: (u16, u16)) -> Option<Vec<u8>> {
        if sent == now {
            return None;
        }
        let mut w = Writer::with_capacity(16);
        let mut flags = 0x01u8;
        if now.0 != sent.0 { flags |= 0x02; }
        if now.1 != sent.1 { flags |= 0x04; }
        w.u8(flags);
        if flags & 0x02 != 0 { w.u16le(now.0); }
        if flags & 0x04 != 0 { w.u16le(now.1); }
        for _ in 0..11 {
            w.u8(0);
        }
        Some(w.into_vec())
    }

    /// Turf and area appids the given cells reference.
    pub fn cell_appids(&self, cells: &[(u16, u16)], z: u16) -> (Vec<u32>, Vec<u32>) {
        let mut turfs = Vec::new();
        let mut areas = Vec::new();
        for &(cx, cy) in cells {
            turfs.push(self.turf_appid(cx, cy, z));
            if let Some(appid) = self.area_appids.get(self.area_index(cx, cy, z)) {
                areas.push(appid);
            }
        }
        for list in [&mut turfs, &mut areas] {
            list.sort_unstable();
            list.dedup();
            list.retain(|&id| id != 0xffff);
        }
        (turfs, areas)
    }

    pub(crate) fn turf_appid(&self, x: u16, y: u16, z: u16) -> u32 {
        if z >= self.depth || x >= self.width || y >= self.height {
            return 0xffff;
        }
        // `turf_appids` is stored per z-level, row-major within each level.
        // An empty level vec represents a uniform default level (appid 0).
        let xy = level_index(x as usize, y as usize, self.width as usize);
        Self::read_level_cell(&self.turf_appids, z as usize, xy).unwrap_or(0xffff)
    }

    /// Initialize a connecting player's map control with the negotiated cache
    /// dimensions. Every cell is empty and there are no area bindings.
    pub(super) fn empty_view_grids(&self, view: Viewport) -> (Vec<u8>, Vec<u8>) {
        let (w, h) = view.cache();
        let cells = usize::from(w.min(self.width)) * usize::from(h.min(self.height));
        let mut runs = Writer::new();
        encode_rle(&mut runs, &vec![0xffff; cells]);
        let mut areas = runs.into_vec();
        let mut turfs = vec![0; 6]; // cache origin and level
        turfs.extend_from_slice(&areas);
        areas.extend_from_slice(&0u16.to_le_bytes()); // area binding count
        (turfs, areas)
    }

    /// 0x0061: y-outer/x-inner RLE of turf appearance ids.
    #[cfg(test)]
    pub fn map_grid_body(&self, x: u16, y: u16, z: u16) -> Vec<u8> {
        self.map_grid_body_with(x, y, z, self.viewport())
    }

    pub fn map_grid_body_with(&self, x: u16, y: u16, z: u16, view: Viewport) -> Vec<u8> {
        let (ox, oy) = self.origin(x, y, view);
        let cells = self.footprint(ox, oy, view);
        let mut w = Writer::with_capacity(cells.len() * 5 + 8);
        w.u16le(ox).u16le(oy).u16le(z);
        let ids: Vec<u32> = cells.iter().map(|&(cx, cy)| self.turf_appid(cx, cy, z)).collect();
        encode_rle(&mut w, &ids);
        w.into_vec()
    }

    /// 0x0020: terrain overlay indices plus area appearance bindings.
    #[cfg(test)]
    pub fn turf_grid_body(&self, x: u16, y: u16, z: u16) -> Vec<u8> {
        self.turf_grid_body_with(x, y, z, self.viewport())
    }

    #[cfg(test)]
    pub fn turf_grid_body_with(&self, x: u16, y: u16, z: u16, view: Viewport) -> Vec<u8> {
        self.turf_grid_body_bound(x, y, z, view, &mut HashSet::new())
    }

    /// `0x0020` over the full cache footprint. `bound` holds the area indices
    /// this client already has an appearance binding for; only the areas in
    /// these cells that it lacks are bound (dd.exe binds an area the first
    /// time a cell of it reaches the client, `tests/live/check_vision.py`).
    pub fn turf_grid_body_bound(&self, x: u16, y: u16, z: u16, view: Viewport, bound: &mut HashSet<u32>) -> Vec<u8> {
        let (ox, oy) = self.origin(x, y, view);
        let cells = self.footprint(ox, oy, view);
        self.area_grid(&cells, z, bound)
    }

    /// The `0x0020` body for `cells`: the area-index RLE, then the bindings
    /// for areas among them not yet in `bound` (which this adds them to).
    /// Unlike 0x0061, 0x0020 has no origin or layer header: the footprint the
    /// preceding map refresh armed is implicit.
    fn area_grid(&self, cells: &[(u16, u16)], z: u16, bound: &mut HashSet<u32>) -> Vec<u8> {
        let mut w = Writer::with_capacity(cells.len() * 5 + 16);
        let ids: Vec<u32> = cells.iter().map(|&(cx, cy)| self.area_index(cx, cy, z)).collect();
        encode_rle(&mut w, &ids);
        let present: HashSet<u32> = ids.iter().copied().collect();
        let binds: Vec<(u32, u32)> = self.area_appids.iter().copied()
            .filter(|(area, _)| present.contains(area) && !bound.contains(area))
            .collect();
        w.u16le(binds.len().min(0xffff) as u16);
        for (area_id, appid) in binds {
            w.u32le(area_id).u32le(appid);
            bound.insert(area_id);
        }
        w.into_vec()
    }

    fn area_index(&self, x: u16, y: u16, z: u16) -> u32 {
        if z >= self.depth || x >= self.width || y >= self.height {
            return 0xffff;
        }
        let xy = level_index(x as usize, y as usize, self.width as usize);
        Self::read_level_cell(&self.turf_area_index, z as usize, xy).unwrap_or(0xffff)
    }

    /// Appearance ids the map grids and inview records at `(x, y, z)` reference.
    ///
    /// `appearances` now contains every visual key in the snapshot, but a login
    /// or viewport refresh must only publish the subset this client can see.
    #[cfg(test)]
    pub fn view_appids(&self, x: u16, y: u16, z: u16) -> HashSet<u32> {
        self.view_appids_with(x, y, z, self.viewport())
    }

    pub fn view_appids_with(&self, x: u16, y: u16, z: u16, view: Viewport) -> HashSet<u32> {
        let (ox, oy) = self.origin(x, y, view);
        let mut ids = HashSet::new();
        for (cx, cy) in self.footprint(ox, oy, view) {
            ids.insert(self.turf_appid(cx, cy, z));
            let area = self.area_index(cx, cy, z);
            if area != 0 && area != 0xffff {
                if let Some(appid) = self.area_appids.get(area) {
                    ids.insert(appid);
                }
            }
        }
        for object in self.visible_objects_with(x, y, z, view) {
            ids.insert(object.appid);
        }
        ids.remove(&0xffff);
        ids
    }

    /// The appids a login burst at `(x, y, z)` publishes, grouped the way stock
    /// sends them: turf bodies before `0x0061`, area bodies before `0x0020`,
    /// movable bodies before `0x0008`.
    pub fn view_appid_groups(
        &self,
        x: u16,
        y: u16,
        z: u16,
        view: Viewport,
        visible: &[&WireObject],
    ) -> (std::collections::BTreeSet<u32>, std::collections::BTreeSet<u32>, std::collections::BTreeSet<u32>) {
        let (ox, oy) = self.origin(x, y, view);
        let mut turfs = std::collections::BTreeSet::new();
        let mut areas = std::collections::BTreeSet::new();
        let mut objs = std::collections::BTreeSet::new();
        for (cx, cy) in self.footprint(ox, oy, view) {
            turfs.insert(self.turf_appid(cx, cy, z));
            let area = self.area_index(cx, cy, z);
            if area != 0xffff {
                if let Some(appid) = self.area_appids.get(area) {
                    areas.insert(appid);
                }
            }
        }
        for object in visible {
            if !turfs.contains(&object.appid) {
                objs.insert(object.appid);
            }
        }
        turfs.remove(&0xffff);
        objs.remove(&0xffff);
        (turfs, areas, objs)
    }

    /// Frames that take records out of the client's view: a `pos` record at
    /// the `(0xffff, 0xffff)` OffView sentinel, which keeps the slot so a later
    /// re-entry is a move. There is no separate removal opcode, and `0x000a` is
    /// the `usr.contents` delta. Each record carries its real generation key: a
    /// different key would make the client tear the atom down and rebuild it.
    pub fn offview_frames(table: Table, records: &[(u32, u16)]) -> Vec<(u16, Vec<u8>)> {
        records
            .chunks(MAX_RECORDS)
            .map(|chunk| {
                let mut w = Writer::with_capacity(8 + chunk.len() * 12);
                w.u8(1); // flags
                w.u8(0); // new
                w.u8(chunk.len() as u8);
                for &(reference, key) in chunk {
                    w.u32le(reference).u16le(key).u16le(0xffff).u16le(0xffff).u16le(0);
                }
                w.u8(0).u8(0).u8(0).u8(0).u8(0);
                table_frame(table, w.into_vec())
            })
            .collect()
    }

    /// `0x006a` statpanel naming the client's own mob, as dd.exe sends it in
    /// the login burst: flags `0x09` (section 1, the statobj, and section 8,
    /// the statobj's loc), token 1, then a kind-3 value
    /// `[ref u32][key u16][appid u32]` for the mob and a kind-1 turf value
    /// `[cell u32][appid u32]` for its loc, no rows and no clears.
    pub fn stat_panel_body(me: SelfRec, appid: u32, loc: (u32, u32)) -> Vec<u8> {
        let mut w = Writer::with_capacity(26);
        w.u8(0x09).u8(0x01);
        w.u8(0x03).u32le(me.reference).u16le(me.key).u32le(appid);
        w.u8(0x01).u32le(loc.0).u32le(loc.1);
        w.u16le(0).u16le(0);
        w.into_vec()
    }

    /// A turf as a stat-panel value: its flat cell (the turf id; the index
    /// `turf_appids` uses) and its appearance.
    pub fn turf_stat_ref(&self, x: u16, y: u16, z: u16) -> (u32, u32) {
        let index = grid_index(x as usize, y as usize, z as usize, self.width as usize, self.height as usize);
        (index as u32, self.turf_appid(x, y, z))
    }

    /// `0x0071`: the client's own mob-table ref.
    pub fn self_ref_body(reference: u32) -> Vec<u8> {
        reference.to_le_bytes().to_vec()
    }

    /// `0x0009`: bind a mob-table ref to an appearance.
    pub fn refbind_body(reference: u32, appid: u32) -> Vec<u8> {
        let mut w = Writer::with_capacity(9);
        w.u32le(reference).u32le(appid).u8(0);
        w.into_vec()
    }

    /// The self record of the boot preview player (mob ref 0).
    pub fn preview_self(&self) -> SelfRec {
        SelfRec {
            reference: self.player.reference,
            key: if self.player.key != 0 { self.player.key } else { 1 },
        }
    }

    pub fn clientbind_body(appid: u32) -> Vec<u8> {
        let mut w = Writer::with_capacity(12);
        w.u32le(appid).u16le(0).u16le(0).u16le(0).u16le(0);
        w.into_vec()
    }

    pub fn appearance_body(&self, appid: u32) -> Option<&[u8]> {
        self.appearances.get(&appid).map(|body| body.as_slice())
    }

    /// Rebase the wire map cache onto a new VM grid after `world.maxx/maxy/maxz`
    /// changed. This is only a layout operation: old cells keep their published
    /// appearance and area bindings, while newly exposed cells use the implicit
    /// default turf/area. Atom changes are still delivered by journaled deltas.
    pub fn resize_from_vm(&mut self, vm: &Vm<'_>) -> bool {
        let (grid_w, grid_h, grid_z) = vm.world.grid.borrow().dimensions;
        let width = grid_w.max(1).min(u16::MAX as i32) as u16;
        let height = grid_h.max(1).min(u16::MAX as i32) as u16;
        let depth = grid_z.max(1).min(u16::MAX as i32) as u16;
        self.resize_grid(width, height, depth)
    }

    /// Re-index the per-level map arrays without rebuilding appearances or
    /// reallocating untouched levels when only `depth` changes.
    pub(super) fn resize_grid(&mut self, width: u16, height: u16, depth: u16) -> bool {
        if (width, height, depth) == (self.width, self.height, self.depth) {
            return false;
        }
        let (old_w, old_h) = (self.width as usize, self.height as usize);
        let (new_w, new_h, new_d) = (width as usize, height as usize, depth as usize);
        if new_w < old_w || new_h < old_h || depth < self.depth {
            // An explicitly populated cell holds one appearance user. Visit
            // only the parts being cropped, before the arrays are rebased.
            for z in 0..self.depth as usize {
                if z < new_d && new_w >= old_w && new_h >= old_h { continue; }
                if self.turf_appids.get(z).is_none_or(|p| p.is_empty())
                    && self.turf_ids.get(z).is_none_or(|p| p.is_empty()) { continue; }
                for y in 0..old_h {
                    let kept = if z < new_d && y < new_h { new_w.min(old_w) } else { 0 };
                    for x in kept..old_w {
                        let xy = y * old_w + x;
                        if let Some(id) = Self::read_level_cell(&self.turf_ids, z, xy).filter(|&id| id != 0) {
                            self.visual_appids.remove(&id);
                        }
                        if let Some(id) = Self::read_level_cell(&self.turf_appids, z, xy).filter(|&id| id != 0) {
                            self.release_appearance(id);
                        }
                    }
                }
            }
        }
        resize_level_plane(&mut self.turf_ids, old_w, old_h, new_w, new_h, new_d);
        resize_level_plane(&mut self.turf_appids, old_w, old_h, new_w, new_h, new_d);
        resize_level_plane(&mut self.turf_area_index, old_w, old_h, new_w, new_h, new_d);
        self.width = width;
        self.height = height;
        self.depth = depth;
        if !self.area_appids.contains(0)
            && self.has_default_area_cell()
        {
            self.area_appids.insert_front(0, 1);
        }
        self.view_mode = if self.width >= self.view_w && self.height >= self.view_h {
            3
        } else {
            48
        };
        true
    }

    fn has_default_area_cell(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        // Check from the top level down so a newly appended uniform level is
        // found in O(1) without scanning existing dense levels.
        self.turf_area_index.iter().rev().any(|level| {
            level.is_empty() || level.iter().any(|&index| index == 0)
        })
    }

    /// First id of an unused contiguous run, where the HUD builder starts.
    pub fn next_appid(&self) -> u32 {
        self.appids.high_water()
    }

    /// Reserve ids already owned by another visual source, such as a client's
    /// `screen` atoms. Later allocations continue past them.
    pub fn reserve_appids(&mut self, ids: impl IntoIterator<Item = u32>) -> u32 {
        self.appids.reserve(ids)
    }

    /// Allocate a permanent appearance id from the shared allocator.
    pub fn alloc_appid(&mut self) -> u32 {
        self.appids.alloc()
    }

    /// Replace or add an appearance body without changing its id.
    pub fn set_appearance_body(&mut self, appid: u32, body: Vec<u8>) {
        self.draw_geometry.forget(appid);
        if let Some(previous) = self.appearances.get(&appid) && previous.as_slice() != body.as_slice() {
            self.forget_overlay_id(appid);
            self.appids.replace_remembered(appid, &body);
        }
        let children = self.acquire_members(appid, &body);
        let old = if children.is_empty() {
            self.overlays.members.remove(&appid)
        } else {
            self.overlays.members.insert(appid, children)
        };
        self.appearances.insert(appid, body.into());
        for child in old.into_iter().flatten() { self.release_after_publication(child); }
    }

    pub(super) fn acquire_members(&mut self, parent: u32, body: &[u8]) -> Vec<u32> {
        let mut children = super::appearance::referenced_appids(body);
        children.retain(|&child| child != parent && self.appids.dynamic(child));
        children.sort_unstable();
        children.dedup();
        for &child in &children { self.appids.acquire(child); }
        children
    }

    /// A fresh allocator can reuse a number the old HUD or a nested member
    /// already named. Carry that HUD over only when all those bindings agree.
    pub(super) fn can_keep_hud(&self, previous: &Self, hud: &WireHud) -> bool {
        if hud.placements.iter().any(|p| self.appids.dynamic(p.appid)) { return false; }
        let mut seen = HashSet::new();
        let mut children = Vec::new();
        for (id, body) in &hud.appearances {
            if self.appids.dynamic(*id)
                || (self.appids.reserved(*id) && self.appearance_body(*id) != Some(body.as_slice()))
            { return false; }
            seen.insert(*id);
            children.extend(super::appearance::referenced_appids(body));
        }
        children.extend(hud.placements.iter().map(|p| p.appid));
        while let Some(id) = children.pop() {
            if id == 0xffff || !seen.insert(id) { continue; }
            match (previous.appearance_body(id), self.appearance_body(id)) {
                (Some(old), Some(new)) if old == new => children.extend(super::appearance::referenced_appids(new)),
                (None, None) if previous.appids.reserved(id) && self.appids.reserved(id) => {},
                _ => return false,
            }
        }
        true
    }

    fn forget_overlay_value(&mut self, value: u32) {
        let old = self.layered_appids.remove(&value).map(|(id,_)| id)
            .or_else(|| self.layered_missed.remove(&value));
        if let Some(old) = old && let Some(keys) = self.overlays.aliases.get_mut(&old) {
            keys.retain(|&v| v != value);
            if keys.is_empty() { self.overlays.aliases.remove(&old); }
        }
    }

    fn forget_overlay_id(&mut self, id: u32) {
        self.overlays.unindexed_missed.remove(&id);
        if let Some(keys) = self.overlays.aliases.remove(&id) {
            for value in keys {
                self.layered_appids.remove(&value);
                self.layered_missed.remove(&value);
            }
        }
    }

    pub(super) fn missed_overlay_ids(&self) -> HashSet<u32> {
        self.layered_missed.values().copied().chain(self.overlays.unindexed_missed.iter().copied()).collect()
    }

    fn pin_overlay(&mut self, id: u32) {
        if self.appids.dynamic(id) && self.overlays.building.insert(id) { self.appids.acquire(id); }
    }

    /// Transfer an existing owner to the publication. Coalesce duplicate
    /// temporary owners while the in-progress/provisional frames need the ID.
    pub(super) fn release_after_publication(&mut self, id: u32) {
        if self.appids.dynamic(id) && !self.overlays.building.insert(id) {
            self.release_appearance(id);
        }
    }

    pub(super) fn finish_overlay_publication(&mut self) {
        let mut building = std::mem::take(&mut self.overlays.building);
        let mut released_children = Vec::new();
        for id in building.drain() {
            if let Some(children) = self.drop_body_owner(id) { released_children.extend(children); }
        }
        while let Some(id) = released_children.pop() {
            if let Some(children) = self.drop_body_owner(id) { released_children.extend(children); }
        }
        self.overlays.building = building;
    }

    pub(super) fn overlay_owner_bytes(&self) -> usize {
        use crate::engine::memory::{map_bytes, vec_bytes};
        map_bytes(&self.overlays.aliases) + self.overlays.aliases.values().map(vec_bytes).sum::<usize>()
            + map_bytes(&self.overlays.members) + self.overlays.members.values().map(vec_bytes).sum::<usize>()
            + (self.overlays.building.capacity() + self.overlays.unindexed_missed.capacity()) * size_of::<u32>()
    }

    /// Intern a body built with id 0: reuse an id that already carries the
    /// same appearance, or allocate a recyclable one. Returns `(id, body,
    /// recycled)`; `recycled` means the id was bound to another body before.
    pub fn intern_appearance(&mut self, mut body: Vec<u8>) -> (u32, Vec<u8>, bool) {
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("wire intern");
        if body.len() >= 4 {
            if let Some(id) = self.appids.lookup(&body[4..]) {
                self.appids.acquire(id);
                body[..4].copy_from_slice(&id.to_le_bytes());
                return (id, body, false);
            }
        }
        let (id, recycled) = self.appids.alloc_dynamic();
        if body.len() >= 4 {
            body[..4].copy_from_slice(&id.to_le_bytes());
            self.appids.remember(id, body[4..].to_vec());
        }
        self.set_appearance_body(id, body.clone());
        (id, body, recycled)
    }

    /// One atom stopped using `appid`. A dynamic id with no users left is
    /// dropped and may be recycled.
    pub fn release_appearance(&mut self, appid: u32) {
        if let Some(children) = self.drop_body_owner(appid) {
            for child in children { self.release_after_publication(child); }
        }
    }

    fn drop_body_owner(&mut self, appid: u32) -> Option<Vec<u32>> {
        if !self.appids.release(appid) { return None; }
        self.draw_geometry.forget(appid);
        self.appearances.remove(&appid);
        self.forget_overlay_id(appid);
        self.overlays.members.remove(&appid)
    }

    /// Wire (zero-based) coordinates of a flat map cell.
    pub fn cell_wire_coords(&self, cell: usize) -> Option<(u16, u16, u16)> {
        if cell >= self.width as usize * self.height as usize * self.depth as usize {
            return None;
        }
        let plane = self.width as usize * self.height as usize;
        Some((
            (cell % self.width as usize) as u16,
            ((cell / self.width as usize) % self.height as usize) as u16,
            (cell / plane) as u16,
        ))
    }

    pub fn visual_appid(&self, object: u32) -> Option<u32> {
        self.visual_appids.get(&object).copied()
    }

    pub fn set_visual_appid(&mut self, object: u32, appid: u32) {
        self.visual_appids.insert(object, appid);
    }

    #[inline]
    fn split_cell(&self, cell: usize) -> Option<(usize, usize)> {
        let plane = self.width as usize * self.height as usize;
        if plane == 0 {
            return None;
        }
        let z = cell / plane;
        if z >= self.depth as usize {
            return None;
        }
        Some((z, cell % plane))
    }

    #[inline]
    fn read_level_cell(levels: &LevelGrid, z: usize, xy: usize) -> Option<u32> {
        let level = levels.get(z)?;
        if level.is_empty() {
            Some(0)
        } else {
            level.get(xy).copied()
        }
    }

    #[inline]
    fn write_level_cell(&mut self, which: u8, cell: usize, value: u32) {
        let Some((z, xy)) = self.split_cell(cell) else { return };
        let plane = self.width as usize * self.height as usize;
        let levels = match which {
            0 => &mut self.turf_ids,
            1 => &mut self.turf_appids,
            _ => &mut self.turf_area_index,
        };
        let Some(previous) = Self::read_level_cell(levels,z,xy) else { return };
        if previous == value { return; }
        let level = &mut levels[z];
        if level.is_empty() {
            *level = vec![0u32; plane].into();
        }
        if let Some(slot) = level.get_mut(xy) {
            *slot = value;
        }
    }

    #[cfg(test)]
    pub fn turf_id_at_cell(&self, cell: usize) -> Option<u32> {
        let (z, xy) = self.split_cell(cell)?;
        Self::read_level_cell(&self.turf_ids, z, xy)
    }

    pub fn turf_appid_at_cell(&self, cell: usize) -> Option<u32> {
        let (z, xy) = self.split_cell(cell)?;
        Self::read_level_cell(&self.turf_appids, z, xy)
    }

    pub fn turf_area_index_at_cell(&self, cell: usize) -> Option<u32> {
        let (z, xy) = self.split_cell(cell)?;
        Self::read_level_cell(&self.turf_area_index, z, xy)
    }

    pub fn set_turf_id(&mut self, cell: usize, id: u32) {
        // ChangeTurf can replace the VM object at an existing coordinate.
        // Its reverse lookup is an alias; the cell retains its appearance
        // until the caller publishes the replacement.
        if let Some((z, xy)) = self.split_cell(cell)
            && let Some(old) = Self::read_level_cell(&self.turf_ids, z, xy)
            && old != 0 && old != id
        {
            self.visual_appids.remove(&old);
        }
        self.write_level_cell(0, cell, id);
    }

    pub fn set_turf_appid(&mut self, cell: usize, appid: u32) {
        self.write_level_cell(1, cell, appid);
    }

    pub fn set_turf_area_index(&mut self, cell: usize, area: u32) {
        self.write_level_cell(2, cell, area);
    }

    pub fn total_cells(&self) -> usize {
        self.width as usize * self.height as usize * self.depth as usize
    }

    /// Targeted turf refresh (`0x00f1`). Each tuple is the flat cell index,
    /// the new appearance id and the compact area index. The count is a u16,
    /// so a larger batch is split into several frames. Fugue reads the two id
    /// columns as RLE streams whose run marker is `0xffffffff`; appearance ids
    /// and area indices never take that value.
    pub fn cell_refresh_bodies(cells: &[(u32, u32, u32)], areas: &[(u32, u32)]) -> Vec<Vec<u8>> {
        let mut bodies: Vec<_> = cells
            .chunks(u16::MAX as usize)
            .map(|chunk| {
                let mut w = Writer::with_capacity(2 + chunk.len() * 12);
                w.u16le(chunk.len() as u16);
                for (cell, _, _) in chunk {
                    w.u32le(*cell);
                }
                for (_, appid, _) in chunk {
                    w.u32le(*appid);
                }
                for (_, _, area) in chunk {
                    w.u32le(*area);
                }
                w.into_vec()
            })
            .collect();
        for (part, chunk) in areas.chunks(u16::MAX as usize).enumerate() {
            if part > 0 || bodies.is_empty() {
                bodies.push(0u16.to_le_bytes().to_vec());
            }
            let body = bodies.last_mut().unwrap();
            body.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            for (index, appid) in chunk {
                body.extend_from_slice(&index.to_le_bytes());
                body.extend_from_slice(&appid.to_le_bytes());
            }
        }
        bodies
    }

    /// Frames that retract deleted records by naming them in the `new` array
    /// (an A1 on a held record retracts its position; the slot is torn down
    /// when a later owner arrives with a different key).
    pub fn delete_frames(table: Table, records: &[(u32, u16)]) -> Vec<(u16, Vec<u8>)> {
        records
            .chunks(MAX_RECORDS)
            .map(|chunk| {
                let mut w = Writer::with_capacity(12 + chunk.len() * 6);
                w.u8(1); // flags
                w.u8(chunk.len() as u8);
                for &(reference, key) in chunk {
                    w.u32le(reference).u16le(key);
                }
                // Nine empty arrays plus the trailing tail byte.
                for _ in 0..10 {
                    w.u8(0);
                }
                table_frame(table, w.into_vec())
            })
            .collect()
    }

    /// Compact `0x0007` for a teleport: the axes whose tile changed since
    /// `prev` (x when neither did, so the eye block still goes out), the eye
    /// block with the client's bound mob's values, 0x08/0x10 for an origin
    /// axis that differs from what the client was last sent, then a
    /// position/bind-only object array pair. The engine has no teleport path
    /// of its own: its `0x0007` builder (byond-re 101e4d00) sets each axis bit
    /// against the last tile it sent and each origin bit against the last
    /// origin it sent, as for a step. No direction or appearance change is
    /// sent; the client keeps the sprite it already has.
    #[allow(clippy::too_many_arguments)]
    pub fn teleport_worldstate_body_with_eye(
        &self,
        (x, y, z): (u16, u16, u16),
        prev: (u16, u16),
        view: Viewport,
        me: SelfRec,
        state: &EyeState,
        delta: &VisionDelta,
        mode: SelfRecordMode,
        mob: u32,
        eye_atom: u32,
    ) -> Vec<u8> {
        let mut w = Writer::with_capacity(66);
        let dy = y != prev.1;
        let mut axes = if dy { 0x04 } else { 0 } | if x != prev.0 { 0x02 } else { 0 };
        // The eye descriptor below is only legal when an axis bit is set
        // (byond-re 101e4d00 lines 429-438). A teleport onto the same tile still
        // carries a new eye, so declare the x axis as DD does when eye data
        // changes without a coordinate change (lines 372-380).
        if axes == 0 {
            axes = 0x02;
        }
        let origin = self.view_origin_clamped(x, y, view);
        let origin_bits = match (delta.view_origin_sent, origin) {
            (Some(sent), Some(now)) => {
                (if now.0 != sent.0 { 0x08 } else { 0 }) | (if now.1 != sent.1 { 0x10 } else { 0 })
            }
            _ => 0,
        };
        let flags = 0x01 | axes | origin_bits | delta.flags();
        w.u8(flags);
        let eye = self.eye_position(x, y, view);
        if flags & 0x02 != 0 {
            w.u16le(x).u16le(eye.0);
        }
        if flags & 0x04 != 0 {
            w.u16le(y).u16le(eye.1);
        }
        // A compact teleport carries the same typed eye and current appearance
        // word as an ordinary update (byond-re 101e4d00).
        self.write_eye_descriptor(&mut w, state, mob, eye_atom, x, y);
        if let Some((ox, oy)) = origin {
            if flags & 0x08 != 0 {
                w.u16le(ox);
            }
            if flags & 0x10 != 0 {
                w.u16le(oy);
            }
        }
        delta.write_sight(&mut w);
        if flags & 0x40 != 0 {
            self.write_eye_area(&mut w, x, y, z);
        }
        let bounds = (self.width.saturating_sub(1), self.height.saturating_sub(1));
        delta.write_sub(&mut w, bounds);
        match mode {
            SelfRecordMode::Full => {
                w.u8(0); // new
                w.u8(1);
                w.u32le(me.reference).u16le(me.key).u16le(x).u16le(y).u16le(z);
                w.u8(1);
                w.u32le(me.reference).u16le(me.key).u32le(0xffff);
                for _ in 0..8 {
                    w.u8(0);
                }
            }
            SelfRecordMode::BareNew => Self::append_bare_self(&mut w, me),
            SelfRecordMode::Empty => Self::append_empty_self(&mut w),
        }
        w.into_vec()
    }

    /// Generate one client's HUD snapshot in this world's id space. Screen atoms
    /// take appearance ids from the shared allocator's unused run and their
    /// refs from the same per-table ref allocator as map movables, so a screen
    /// obj can never share a ref with a map obj. Also returns the overlay ids
    /// interning recycled, which every connection must take again.
    pub(super) fn hud_from_vm_incremental(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        client_id: u32,
        previous: Option<&WireHud>,
        fields: &HashMap<u32, PreparedAppearanceFields>,
        unchanged: &HashSet<u32>,
        rebuilt_out: &mut usize,
    ) -> (WireHud, Vec<u32>) {
        // Overlay and underlay members first: they draw dynamic ids, which must
        // not land in the run the screen atoms take next. Unchanged placements
        // keep their previous appids and retained overlay memberships.
        let mut live = LiveOverlays::new(self);
        let objects = screen_objects(vm, client_id).unwrap_or_default();
        for &object in &objects {
            if unchanged.contains(&object) {
                continue;
            }
            let source = PreparedAppearanceSource { source: vm, object, fields: fields.get(&object) };
            for field in POINTER_FIELDS {
                if let Some(value) = field_any_live(&source, object, field) {
                    cursor_pointer(vm, resources, value, &mut live);
                }
            }
            layered_ids(vm, resources, Val::object(object), &mut live);
        }
        let LiveOverlays { recycled, passing, .. } = live;
        let appid_base = self.next_appid();
        let refs = &mut self.refs;
        let mut sink = InternedOverlays(&self.layered_appids, &passing);
        let hud = hud_from_vm_with(vm, resources, &objects, fields, previous, unchanged, appid_base, &mut |object, kind| {
            refs.ensure(Table::for_wire_kind(kind), object)
        }, &mut sink, rebuilt_out);
        (hud, recycled)
    }

    #[cfg(test)]
    pub(super) fn hud_from_vm(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        client_id: u32,
        previous: Option<&WireHud>,
        fields: &HashMap<u32, PreparedAppearanceFields>,
    ) -> (WireHud, Vec<u32>) {
        let mut rebuilt = 0;
        self.hud_from_vm_incremental(vm, resources, client_id, previous, fields, &HashSet::new(), &mut rebuilt)
    }

    /// Boot appid used when a client has not interned a stepped look yet.
    ///
    /// Live per-direction appids belong to each connection, not to the shared
    /// snapshot: two clients can turn their own mobs to the same dir with
    /// different appearances. Callers pass the client's identity appid to
    /// `worldstate_for` instead of writing it back here.
    pub fn player_appid(&self, dir: u8) -> u32 {
        self.player_apps.get(&dir).copied().unwrap_or(self.player.appid)
    }

    /// Whether the camera can move over the map. Vision bounds still follow
    /// this even when the inview camera extras are suppressed by map format.
    fn scrolls(&self, view: Viewport) -> bool {
        self.width >= view.view_w && self.height >= view.view_h
    }

    /// Unclamped left/top origin of the viewport extras in an initial `0x0007`.
    /// Stock omits an extra when this origin is at the world edge instead of
    /// sending a zero field, but still clamps the value it writes.
    fn view_origin(&self, x: u16, y: u16, view: Viewport) -> (i32, i32) {
        let left_half = (i32::from(view.view_w) + 1) / 2 + i32::from(view.margin[0]) - 2;
        let bottom_half = (i32::from(view.view_h) + 1) / 2 + i32::from(view.margin[1]) - 2;
        (
            i32::from(x) - left_half,
            i32::from(y) - bottom_half,
        )
    }

    /// Initial `0x0007` flags. Isometric maps and maps that fit the viewport
    /// suppress both camera extras; scrolling maps send only the axes whose
    /// viewport origin is past the world edge.
    fn initial_worldstate_flags(&self, x: u16, y: u16, view: Viewport) -> u8 {
        if self.map_format == MAP_ISOMETRIC || !self.scrolls(view) {
            return 0xe7;
        }
        let (ox, oy) = self.view_origin(x, y, view);
        let mut flags = 0xe7;
        if ox > 0 { flags |= 0x08; }
        if oy > 0 { flags |= 0x10; }
        flags
    }

    /// Half-extent of the client view after it has been clamped to a map that
    /// is smaller than the view. These are the values stock DD puts in the
    /// first eight bytes of the initial `0x0007` frame.
    fn half_view(&self, view: Viewport) -> (u16, u16) {
        (
            (view.view_w.saturating_sub(2) / 2).min(self.width / 2),
            (view.view_h.saturating_sub(2) / 2).min(self.height / 2),
        )
    }

    /// 0x0007 world state. Written from typed fields (Fugue's grammar) rather
    /// than patched into a captured buffer.
    ///
    /// The initial frame carries the full eye/vision block; a movement frame
    /// carries only the changed axis plus the player's object record.
    #[cfg(test)]
    pub fn worldstate_body(&self, x: u16, y: u16, z: u16, dir: u8, initial: bool) -> Vec<u8> {
        self.worldstate_body_with_eye(x, y, z, dir, initial, self.viewport(), &self.eye_state())
    }

    /// As `worldstate_body`, for a runtime-negotiated viewport and with the
    /// eye/vision of the client's bound mob rather than the boot snapshot's
    /// preview mob.
    #[cfg(test)]
    pub fn worldstate_body_with_eye(
        &self,
        x: u16,
        y: u16,
        z: u16,
        dir: u8,
        initial: bool,
        view: Viewport,
        eye: &EyeState,
    ) -> Vec<u8> {
        self.worldstate_for(x, y, z, dir, initial, view, eye, self.preview_self(), &Self::test_delta(eye, initial, x, y), self.player_appid(dir))
    }

    /// The vision delta a fresh link sends first (initial) or a frame with no
    /// vision change carries (movement).
    #[cfg(test)]
    pub fn test_delta(eye: &EyeState, initial: bool, x: u16, y: u16) -> VisionDelta {
        if initial {
            VisionDelta { bounds: true, ..VisionSent::fresh().delta(eye) }
        } else {
            // The test builders describe a step from one tile west, so their
            // movement frames still carry an eye block.
            VisionDelta { position_sent: Some((x.saturating_sub(1), y)), ..VisionDelta::default() }
        }
    }

    /// `0x0007` for one live client: its own mob record is `me`, the ref and key
    /// that client's `client.mob` holds in the mob table. `self_appid` is that
    /// client's own-mob appearance, which may differ from another client's for
    /// the same dir. The initial frame names it too: a live identity has its own
    /// interned appid, while the boot appid is only the caller's fallback.
    #[cfg(test)]
    pub fn worldstate_for(
        &self,
        x: u16,
        y: u16,
        z: u16,
        dir: u8,
        initial: bool,
        view: Viewport,
        eye: &EyeState,
        me: SelfRec,
        delta: &VisionDelta,
        self_appid: u32,
    ) -> Vec<u8> {
        self.worldstate_for_live_eye(
            x, y, z, dir, initial, view, eye, me, delta, self_appid, 0, 0,
        )
    }

    /// As `worldstate_for`, with the VM ids of `client.mob` and `client.eye`
    /// and a full self record.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn worldstate_for_live_eye(
        &self,
        x: u16,
        y: u16,
        z: u16,
        dir: u8,
        initial: bool,
        view: Viewport,
        eye: &EyeState,
        me: SelfRec,
        delta: &VisionDelta,
        self_appid: u32,
        mob: u32,
        eye_atom: u32,
    ) -> Vec<u8> {
        self.worldstate_for_live_eye_mode(
            x, y, z, dir, initial, view, eye, me, delta, self_appid,
            SelfRecordMode::Full, mob, eye_atom,
        )
    }

    /// As `worldstate_for_live_eye`, with control over the self record.
    ///
    /// DD's world-state builder takes the appearance from `client.eye` when it
    /// differs from the mob (byond-re 101e4d00). `me` is the ref/key written
    /// into the object arrays: the mob's own while it is on a turf, or the eye
    /// mob's when the eye is a mob. A mob moved into a container's `.contents`
    /// gets one bare `new` and then no record; an obj eye keeps its ordinary
    /// `0x0008` map record.
    #[allow(clippy::too_many_arguments)]
    pub fn worldstate_for_live_eye_mode(
        &self,
        x: u16,
        y: u16,
        z: u16,
        dir: u8,
        initial: bool,
        view: Viewport,
        eye: &EyeState,
        me: SelfRec,
        delta: &VisionDelta,
        self_appid: u32,
        mode: SelfRecordMode,
        mob: u32,
        eye_atom: u32,
    ) -> Vec<u8> {
        self.worldstate_body_at_with_eye(
            x, y, z, dir, initial, self.eye_position(x, y, view), view, eye, me, delta,
            self_appid, mode, mob, eye_atom,
        )
    }

    /// A `0x0007` that carries only a vision change (flags 0x01 plus 0x20/0x80,
    /// no eye block): DD sends one on the next map tick after `sight`,
    /// `see_in_dark`, `see_invisible` or `client.pixel_*` changes while the
    /// eye stays put (byond-re 101e4d00). The object arrays are empty.
    pub fn vision_body(delta: &VisionDelta) -> Vec<u8> {
        let delta = VisionDelta { bounds: false, area_changed: false, ..*delta };
        let mut w = Writer::with_capacity(32);
        w.u8(0x01 | delta.flags());
        delta.write_sight(&mut w);
        delta.write_sub(&mut w, (0, 0));
        for _ in 0..11 {
            w.u8(0);
        }
        w.into_vec()
    }

    /// A `0x0007` for an eye whose glide size changed while it stayed put:
    /// the engine sets the x axis bit then, so the eye block carries the new
    /// value (byond-re 101e4d00, the only eye-block send without movement).
    /// `eye_flags` and `view_mode` are not compared there; a change in them
    /// waits for the next frame that carries the eye block. The object arrays
    /// are empty.
    #[allow(clippy::too_many_arguments)]
    pub fn glide_body(
        &self,
        x: u16,
        y: u16,
        view: Viewport,
        state: &EyeState,
        delta: &VisionDelta,
        me: SelfRec,
        mode: SelfRecordMode,
        mob: u32,
        eye_atom: u32,
    ) -> Vec<u8> {
        let delta = VisionDelta { bounds: false, area_changed: false, ..*delta };
        let mut axes = 0;
        if let Some((px, py)) = delta.position_sent {
            if x != px { axes |= 0x02; }
            if y != py { axes |= 0x04; }
        }
        if axes == 0 { axes = 0x02; }
        let mut w = Writer::with_capacity(48);
        w.u8(0x01 | axes | delta.flags());
        if axes & 0x02 != 0 {
            w.u16le(x).u16le(self.eye_position(x, y, view).0);
        }
        if axes & 0x04 != 0 {
            w.u16le(y).u16le(self.eye_position(x, y, view).1);
        }
        // This frame has the eye block, so the typed eye value (and, when
        // pending, a bare self record) keeps the camera off the mob.
        self.write_eye_descriptor(&mut w, state, mob, eye_atom, x, y);
        delta.write_sight(&mut w);
        delta.write_sub(&mut w, (0, 0));
        match mode {
            SelfRecordMode::Full => Self::append_empty_self(&mut w),
            SelfRecordMode::BareNew => Self::append_bare_self(&mut w, me),
            SelfRecordMode::Empty => Self::append_empty_self(&mut w),
        }
        w.into_vec()
    }

    /// The eye's position as `0x0007` reports it. A map too small to scroll
    /// reports the centre of the view; a larger one reports the tile.
    fn eye_position(&self, x: u16, y: u16, view: Viewport) -> (u16, u16) {
        let (half_x, half_y) = self.half_view(view);
        let eye_x = if self.width < view.view_w { half_x } else { x };
        let eye_y = if self.height < view.view_h { half_y } else { y };
        (eye_x, eye_y)
    }

    /// The eye descriptor every `0x0007` with an eye block carries.
    ///
    /// Kind 0 names `client.eye`; DD writes its wire ref with the eye atom's
    /// DM tag (2 obj, 3 mob) when it has a map record, falling back to a raw
    /// `0x29` VM value only when no ref is available. `0x0071` still binds the
    /// mob, so the descriptor is the only place the eye atom is named.
    fn write_eye_descriptor(
        &self,
        w: &mut Writer,
        state: &EyeState,
        mob: u32,
        eye_atom: u32,
        x: u16,
        y: u16,
    ) {
        let explicit_eye = eye_atom != 0 && eye_atom != mob;
        w.u8(u8::from(!explicit_eye));
        if explicit_eye {
            if let Some(EyeRef { tag, reference }) = state.eye_ref {
                w.u8(tag).u32le(reference);
            } else {
                w.u8(0x29).u32le(eye_atom);
            }
        }
        w.u8(state.view_mode);
        w.u32le(state.eye_flags).u32le(0);
        w.f32le(state.glide_size).f32le(self.tile_w as f32);
        w.u16le(x).u16le(y);
    }

    /// A self record that has no position or appearance, followed by the nine
    /// remaining empty arrays and the tail byte.
    fn append_bare_self(w: &mut Writer, me: SelfRec) {
        w.u8(1);
        w.u32le(me.reference).u16le(me.key);
        for _ in 0..10 {
            w.u8(0);
        }
    }

    /// Eleven zeroes: ten empty arrays and the tail byte.
    fn append_empty_self(w: &mut Writer) {
        for _ in 0..11 {
            w.u8(0);
        }
    }

    /// Compact area ref for the eye's turf (`0` for the implicit default area).
    pub fn eye_area_ref(&self, x: u16, y: u16, z: u16) -> u32 {
        let cell = (usize::from(z) * usize::from(self.height) + usize::from(y))
            * usize::from(self.width)
            + usize::from(x);
        self.turf_area_index_at_cell(cell).filter(|&a| a != 0xffff).unwrap_or(0)
    }

    /// Area DM value for the eye's turf: tag 4 (area), compact area ref, and
    /// its appearance id (matches stock `0x0007` flags `0x40`).
    fn write_eye_area(&self, w: &mut Writer, x: u16, y: u16, z: u16) {
        let area_ref = self.eye_area_ref(x, y, z);
        let area_appid = self.area_appids.get(area_ref).unwrap_or(1);
        w.u8(4).u32le(area_ref).u32le(area_appid);
    }

    /// Snapshot of the eye/vision values `0x0007` carries. The two stock
    /// captures disagree on several of these, so they are world data.
    pub fn eye_state(&self) -> EyeState {
        EyeState {
            eye_flags: self.base_appid_flags(),
            see_in_dark: self.see_in_dark,
            see_invisible: self.see_invisible,
            sight: self.sight,
            view_mode: self.view_mode,
            glide_size: self.glide_size,
            pixel: [0; 4],
            eye_ref: None,
            turf_eye: None,
        }
    }

    fn base_appid_flags(&self) -> u32 {
        self.eye_flags
    }

    /// As `worldstate_body`, with an explicit eye position in window tiles.
    #[cfg(test)]
    pub fn worldstate_body_at(
        &self,
        x: u16,
        y: u16,
        z: u16,
        dir: u8,
        initial: bool,
        eye: (u16, u16),
    ) -> Vec<u8> {
        let state = self.eye_state();
        self.worldstate_body_at_with_eye(x, y, z, dir, initial, eye, self.viewport(), &state, self.preview_self(), &Self::test_delta(&state, initial, x, y), self.player_appid(dir), SelfRecordMode::Full, 0, 0)
    }

    /// As `worldstate_body_at`, for a runtime-negotiated viewport and with the
    /// bound mob's eye/vision state.
    #[allow(clippy::too_many_arguments)]
    fn worldstate_body_at_with_eye(
        &self,
        x: u16,
        y: u16,
        z: u16,
        dir: u8,
        initial: bool,
        eye: (u16, u16),
        view: Viewport,
        state: &EyeState,
        me: SelfRec,
        delta: &VisionDelta,
        self_appid: u32,
        mode: SelfRecordMode,
        mob: u32,
        eye_atom: u32,
    ) -> Vec<u8> {
        // Every frame names the caller's own identity appid. The boot snapshot's
        // id is only a fallback chosen before a live identity is available.
        let mut w = Writer::with_capacity(if initial { 128 } else { 77 });
        // Flag bits: 0x02 X axis, 0x04 Y axis, 0x06 eye block, 0x20 sight,
        // 0x40 DM value, 0x80 vision sub-block. The initial frame also carries
        // 0x08/0x10 (the view's origin tile) for a scrolling non-isometric map.
        // 0x20 and 0x80 follow `delta`: what changed since the last frame.
        let scrolls = self.scrolls(view);
        let moved_origin = match (initial, delta.view_origin_sent, self.view_origin_clamped(x, y, view)) {
            (false, Some(sent), Some(now)) => {
                (if now.0 != sent.0 { 0x08 } else { 0 }) | (if now.1 != sent.1 { 0x10 } else { 0 })
            }
            _ => 0,
        };
        // Axis bits follow the coordinates the client was last given, not the
        // sprite's facing: a pod can travel east while the mob still faces
        // south (byond-re 101e4d00 lines 292-317). A frame with no coordinate
        // change carries no axis (and no eye block); only the glide frame has
        // the x fallback (101e4d00 lines 372-381).
        let axes = if initial {
            0
        } else if delta.force_eye {
            0x06
        } else {
            let mut bits = 0;
            if let Some((px, py)) = delta.position_sent {
                if x != px { bits |= 0x02; }
                if y != py { bits |= 0x04; }
            }
            bits
        };
        let flags: u8 = if initial {
            self.initial_worldstate_flags(x, y, view) & !0xa0
        } else {
            0x01 | axes | moved_origin
        } | delta.flags();
        w.u8(flags);
        if flags & 0x02 != 0 {
            w.u16le(x).u16le(eye.0);
        }
        if flags & 0x04 != 0 {
            w.u16le(y).u16le(eye.1);
        }
        if flags & 0x06 != 0 {
            // Kind 0 names `client.eye` with its wire ref; kind 1 is the mob.
            // The object arrays below still name the mob record: `0x0071`
            // binds the avatar, while this descriptor and `self_appid`
            // retarget the camera (byond-re 101e4d00).
            self.write_eye_descriptor(&mut w, state, mob, eye_atom, x, y);
        }
        if flags & 0x08 != 0 {
            // Stock centres the displayed view on the eye and clamps the origin
            // at the world edge, just like the larger map cache in 0x0061.
            let (ox, _) = self.view_origin(x, y, view);
            let width = view.live_view_w();
            w.u16le((ox.max(0) as u16).min(self.width.saturating_sub(width)));
        }
        if flags & 0x10 != 0 {
            let (_, oy) = self.view_origin(x, y, view);
            let height = view.live_view_h();
            w.u16le((oy.max(0) as u16).min(self.height.saturating_sub(height)));

        }
        delta.write_sight(&mut w);
        if flags & 0x40 != 0 {
            self.write_eye_area(&mut w, x, y, z);
        }
        // Vision bounds: the last tile the camera may reach, or 0xffff when
        // the whole map already fits the view.
        let bounds = if scrolls {
            (self.width.saturating_sub(1), self.height.saturating_sub(1))
        } else {
            (0xffff, 0xffff)
        };
        delta.write_sub(&mut w, bounds);
        // Object arrays: the record named by `me` stays full while that atom
        // has a map appearance (including an eye mob). A mob entering a
        // container gets one bare `new`, then no self record at all. An obj
        // eye stays in its ordinary `0x0008` map record.
        match mode {
            SelfRecordMode::Full => {
                // Stock allocates the key after any visible movable records
                // already placed in the inview table.
                w.u8(0); // new
                for array in 0..4 {
                    w.u8(1);
                    w.u32le(me.reference).u16le(me.key);
                    match array {
                        0 => { w.u16le(x).u16le(y).u16le(z); }
                        1 => { w.u32le(0xffff); }
                        2 => { w.u8(dir); }
                        _ => { w.u32le(self_appid); }
                    }
                }
                if initial {
                    w.u8(1);
                    w.u32le(me.reference).u16le(me.key).u16le(0).u16le(0).u16le(0).u16le(0);
                    for _ in 0..5 {
                        w.u8(0);
                    }
                } else {
                    for _ in 0..6 {
                        w.u8(0);
                    }
                }
            }
            SelfRecordMode::BareNew => Self::append_bare_self(&mut w, me),
            SelfRecordMode::Empty => Self::append_empty_self(&mut w),
        }
        w.into_vec()
    }

    /// The first `0x0008` for the objs around `(x, y, z)`. Only the capture
    /// tests use this; live sends go through `object_frames`.
    #[cfg(test)]
    pub fn inview_body(&self, x: u16, y: u16, z: u16) -> Vec<u8> {
        self.inview_body_with(x, y, z, self.viewport())
    }

    #[cfg(test)]
    pub fn inview_body_with(&self, x: u16, y: u16, z: u16, view: Viewport) -> Vec<u8> {
        let items = self.visible_objects_with(x, y, z, view);
        Self::object_frames(&items)
            .into_iter()
            .next()
            .map(|(_, body)| body)
            .unwrap_or_else(|| EMPTY_ARRAYS.to_vec())
    }

    /// Every frame needed to place `items`. Objs go in `0x0008` (the obj
    /// table) and mobs in the object arrays of a header-less `0x0007` (flags 1,
    /// the mob table), each split into complete frames of at most 255 records.
    pub(super) fn appearance_updates(items: &[&WireObject]) -> Vec<(u16, Vec<u8>)> {
        let mut frames = Vec::new();
        for table in [Table::Obj, Table::Mob] {
            let records: Vec<_> = items.iter().filter(|o| Table::for_kind(o.kind) == table).collect();
            for chunk in records.chunks(250) {
                let mut w = Writer::new();
                w.u8(1).raw(&[0; 4]).u8(chunk.len() as u8);
                for o in chunk { w.u32le(o.reference).u16le(o.key).u32le(o.appid); }
                w.raw(&[0; 5]).u8(u8::from(chunk.len() == 250));
                frames.push(table_frame(table, w.into_vec()));
            }
            if !records.is_empty() && records.len() % 250 == 0 {
                frames.push(table_frame(table, vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
            }
        }
        frames
    }

    pub fn object_frames(items: &[&WireObject]) -> Vec<(u16, Vec<u8>)> {
        let (mobs, objs): (Vec<&WireObject>, Vec<&WireObject>) =
            items.iter().copied().partition(|o| Table::for_kind(o.kind) == Table::Mob);
        let mut out = Vec::new();
        for body in record_frames(&objs) {
            out.push(table_frame(Table::Obj, body));
        }
        for body in record_frames(&mobs) {
            out.push(table_frame(Table::Mob, body));
        }
        out
    }

    /// Boot-only variant of `0x0008` for an explicit item list. Stock DD's first
    /// inview frame declares the eye's two camera arrays before the ordinary
    /// movable records; later movement frames use the shorter form. An empty
    /// boot frame still carries those declarations followed by eleven zero
    /// bytes. Boot HUD atoms are appended to the map movables here so one frame
    /// declares both.
    #[cfg(test)]
    pub fn initial_inview_body_for(&self, x: u16, y: u16, items: &[&WireObject]) -> Vec<u8> {
        self.initial_inview_frames(x, y, items, self.viewport()).remove(0).1
    }

    /// The complete boot object update: the header frame stock sends (with the
    /// first 255 objs), continuation `0x0008` frames for the rest, then the mob
    /// records as header-less `0x0007` frames.
    pub fn initial_inview_frames(&self, x: u16, y: u16, items: &[&WireObject], view: Viewport) -> Vec<(u16, Vec<u8>)> {
        let (mobs, objs): (Vec<&WireObject>, Vec<&WireObject>) =
            items.iter().copied().partition(|o| Table::for_kind(o.kind) == Table::Mob);
        let mut frames = record_frames(&objs);
        let first = if frames.is_empty() { None } else { Some(frames.remove(0)) };
        // The boot header's two optional words are the view's origin tile, the
        // same values (and the same omission rule) as the initial `0x0007`'s
        // 0x08/0x10 extras: present only when the origin is past the world
        // edge. The 25x25 capture (eye at 12,12, origin 3,3) sends `07 03 00 03
        // 00`; dd.exe with the eye at 1,1 in a 15x15 world sends `01`. A world
        // that fits the view and an isometric world never send them.
        let mut out = vec![0x01u8];
        if self.scrolls(view) && self.map_format != MAP_ISOMETRIC {
            let (ox, oy) = self.view_origin(x, y, view);
            if ox > 0 {
                out[0] |= 0x02;
                let width = view.live_view_w();
                out.extend_from_slice(&((ox as u16).min(self.width.saturating_sub(width))).to_le_bytes());
            }
            if oy > 0 {
                out[0] |= 0x04;
                let height = view.live_view_h();
                out.extend_from_slice(&((oy as u16).min(self.height.saturating_sub(height))).to_le_bytes());
            }
        }
        match &first {
            Some(body) => out.extend_from_slice(body.get(1..).unwrap_or(&[])),
            None => {
                out.extend_from_slice(&EMPTY_ARRAYS[1..]);
                out.extend_from_slice(&[0, 0]);
            }
        }
        let mut all = vec![(super::messages::S2C_INVIEW, out)];
        for body in frames {
            all.push(table_frame(Table::Obj, body));
        }
        for body in record_frames(&mobs) {
            all.push(table_frame(Table::Mob, body));
        }
        all
    }

    /// Replace the name cstring in a `0x0026` body. Login identity is only known
    /// when the burst is released, after the snapshot has been built.
    pub fn appearance_with_name(body: &[u8], name: &str) -> Vec<u8> {
        if body.len() < 5 {
            return body.to_vec();
        }
        let end = body[4..].iter().position(|&b| b == 0).map(|n| n + 4).unwrap_or(body.len());
        let mut out = Vec::with_capacity(body.len() + name.len());
        out.extend_from_slice(&body[..4]);
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        if end < body.len() {
            out.extend_from_slice(&body[end + 1..]);
        }
        out
    }

    #[cfg(test)]
    pub fn visible_objects(&self, x: u16, y: u16, z: u16) -> Vec<&WireObject> {
        self.visible_objects_with(x, y, z, self.viewport())
    }

    pub fn visible_objects_with(&self, x: u16, y: u16, z: u16, view: Viewport) -> Vec<&WireObject> {
        let (ox, oy) = self.origin(x, y, view);
        let (cache_w, cache_h) = view.cache();
        self.objects.drawn_in_rect(ox, oy, cache_w, cache_h, z, self.draw_view(x, y, view))
    }

    /// The map cache rectangle `(origin x, origin y, width, height)` a client
    /// centred on `(x, y)` holds: the footprint `0x0061` arms.
    pub fn cache_rect(&self, x: u16, y: u16, view: Viewport) -> (u16, u16, u16, u16) {
        let (ox, oy) = self.origin(x, y, view);
        let (cache_w, cache_h) = view.cache();
        (ox, oy, cache_w, cache_h)
    }

}

/// Header-less object arrays with every count zero.
const EMPTY_ARRAYS: [u8; 10] = [0; 10];

/// Each of the ten arrays is independently u8-counted.
pub const MAX_RECORDS: usize = 255;

/// A record update for one table: `0x0008` for objs; for mobs the same body
/// as a `0x0007`. Flags 1 carries no eye prologue (no 0x02/0x04/0x06 bits), so
/// the object arrays follow directly; a dd.exe capture of a wandering NPC shows
/// exactly this shape. Fugue's model applies `0x0008` arrays to the obj table
/// and `0x0007` arrays to the mob table, so a mob sent in `0x0008` would become
/// an obj record.
fn table_frame(table: Table, body: Vec<u8>) -> (u16, Vec<u8>) {
    match table {
        Table::Obj => (super::messages::S2C_INVIEW, body),
        Table::Mob => (super::messages::S2C_WORLDSTATE, body),
    }
}

/// Complete `0x0008` frames for `items`, at most 255 records each. Splitting
/// per array instead (one frame's `pos` and the next frame's `dir`) corrupts
/// the stream, so every frame carries all arrays for its own chunk.
///
/// `new` stays empty: `pos` creates the record, and sending both retracts
/// the position that follows.
fn record_frames(items: &[&WireObject]) -> Vec<Vec<u8>> {
    items
        .chunks(MAX_RECORDS)
        .map(|chunk| {
            let mut w = Writer::with_capacity(8 + chunk.len() * 53);
            w.u8(1); // flags
            w.u8(0); // new: `pos` creates the record
            w.u8(chunk.len() as u8);
            for o in chunk {
                w.u32le(o.reference).u16le(o.key).u16le(o.x).u16le(o.y).u16le(o.z);
            }
            w.u8(chunk.len() as u8);
            for o in chunk {
                w.u32le(o.reference).u16le(o.key).u32le(0xffff);
            }
            w.u8(chunk.len() as u8);
            for o in chunk {
                w.u32le(o.reference).u16le(o.key).u8(o.dir);
            }
            w.u8(chunk.len() as u8);
            for o in chunk {
                w.u32le(o.reference).u16le(o.key).u32le(o.appid);
            }
            w.u8(chunk.len() as u8);
            for o in chunk {
                w.u32le(o.reference).u16le(o.key);
                for offset in o.pixel {
                    w.u16le(offset as u16);
                }
            }
            w.u8(0).u8(0).u8(0).u8(0).u8(0);
            w.into_vec()
        })
        .collect()
}

/// The record a live client holds for its own mob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelfRec {
    pub reference: u32,
    pub key: u16,
}

/// The minimal-world capture scene, for tests in other modules.
#[cfg(test)]
pub(crate) fn capture_world_for_tests() -> WireWorld {
    tests::capture_world()
}

#[cfg(test)]
mod tests {
    #[test]
    fn cached_wire_defaults_use_the_live_override_and_each_null_policy() {
        crate::runtime::with_test_vm(|vm| {
            let alpha = vm.alloc_name("alpha");
            let child = vm.heap().alloc(4, &[]);
            let sibling = vm.heap().alloc(4, &[]);
            assert_eq!(super::field_any(vm, child, "alpha"), Some(Val::num(255.0)));
            let count = vm.wire_defaults.borrow().len();
            assert_eq!(super::field_any(vm, sibling, "alpha"), Some(Val::num(255.0)));
            assert_eq!(vm.wire_defaults.borrow().len(), count);
            vm.heap().set(child, alpha, Val::null());
            assert_eq!(super::field_any_live(vm, child, "alpha"), Some(Val::null()));
            assert_eq!(super::field_any(vm, child, "alpha"), Some(Val::num(255.0)));
            vm.heap().set(child, alpha, Val::num(2.0));
            assert_eq!(super::field_any(vm, child, "alpha"), Some(Val::num(2.0)));
            assert_eq!(super::dmb_any(vm, child, "alpha"), None);
        });
    }

    #[test]
    fn a_run_time_mouse_drop_zone_is_bit_8_of_the_appearance_word() {
        crate::runtime::with_test_vm(|vm| {
            let zone = vm.alloc_name("mouse_drop_zone");
            let (set, unset) = (vm.heap().alloc(0, &[]), vm.heap().alloc(0, &[]));
            vm.heap().set(set, zone, Val::num(1.0));
            assert_eq!(super::live_word(vm, set, 0x4), 0x104);
            vm.heap().set(set, zone, Val::num(0.0));
            assert_eq!(super::live_word(vm, set, 0x104), 0x4);
            // Not set on the instance: the compiled class word stands.
            assert_eq!(super::live_word(vm, unset, 0x104), 0x104);
        });
    }

    #[test]
    fn eye_uses_its_concrete_prototype_and_runtime_packed_fields() {
        crate::runtime::with_test_vm(|vm| {
            // The same large-ID game DMB has different low bits for its lobby
            // eye and its seated body. A parent's density/opacity cannot leak in.
            vm.class_flags_rc = std::rc::Rc::new(vec![0xffff, 0x6030_4800, 0x6430_4946]);
            let lobby = vm.heap().alloc(1, &[]);
            let body = vm.heap().alloc(2, &[]);
            let gender = vm.alloc_name("gender");
            let flags = vm.alloc_name("appearance_flags");
            let invis = vm.alloc_name("invisibility");
            let light = vm.alloc_name("luminosity");
            let female = vm.alloc_name("female");
            assert_eq!(eye_flags(vm, lobby), 0x6030_4800);
            vm.heap().set(body, gender, Val { tag: 0x06, data: female });
            assert_eq!(eye_flags(vm, body), 0x6430_4986);
            vm.heap().set(body, flags, Val::num(1.0));
            vm.heap().set(body, invis, Val::num(60.0));
            vm.heap().set(body, light, Val::num(1.0));
            assert_eq!(eye_flags(vm, body), 0x0030_498a);
        });
    }

    #[test]
    fn wire_defaults_preserve_alias_order_null_policy_and_raw_tags() {
        let raw = super::Val { tag: 0x3e, data: 9 };
        let null = super::Val::null();
        let row = [(1, raw), (22, null)];
        assert_eq!(super::alias_default(&row, &[7, 22, 1], true), Some(null));
        assert_eq!(super::alias_default(&row, &[7, 22, 1], false), Some(raw));
        assert_eq!(super::alias_default(&row, &[5, 7], false), None);
    }
    use super::*;

    #[test]
    fn cursor_resources_are_published_as_appearance_children() {
        crate::runtime::with_test_vm(|vm| {
            let mut world = capture_world();
            let mut sink = LiveOverlays::new(&mut world);
            let resource = vm.icon_store.cache_resource("pointer.dmi".into(), vec![]);
            vm.icon_store.set_client_ordinal(resource.data, 37);
            let Pointer::Appearance(id) = cursor_pointer(vm, &[], resource, &mut sink) else {
                panic!("expected a cursor appearance");
            };
            assert_eq!(cursor_pointer(vm, &[], resource, &mut sink), Pointer::Appearance(id));
            let child = AppearanceRecord::decode(sink.world.appearance_body(id).unwrap(), false).unwrap();
            assert_eq!((child.icon, child.word, child.dir), (37, 4, 2));
            assert_eq!((child.layer, child.vars.plane), (-1.0, -32767));
            assert_eq!(child.pointers, [Pointer::Number(0); 3]);
            let mut parent = AppearanceRecord::template(world::APP_OBSTACLE).unwrap();
            parent.pointers = [cursor_pointer(vm, &[], Val::num(2.), &mut sink),
                Pointer::Appearance(id), cursor_pointer(vm, &[], Val::null(), &mut sink)];
            let body = parent.encode([32, 32]);
            assert_eq!(AppearanceRecord::decode(&body, false).unwrap().pointers, parent.pointers);
            assert_eq!(super::super::appearance::referenced_appids(&body), [id]);
        });
    }

    /// A movement from one tile west, for the test-only builders that do not
    /// track `position_sent` themselves.
    fn moved_delta() -> VisionDelta {
        VisionDelta { position_sent: Some((3, 5)), ..VisionDelta::default() }
    }

    /// An overlay body built before its icon had an ordinal must be rebuilt once
    /// the resource is declared; the cached body cannot answer `known` forever
    /// just because it was interned under the appearance value.
    #[test]
    fn live_overlay_rebuilt_after_icon_ordinal_arrives() {
        let body = |icon: u32| {
            let mut body = vec![0; 8];
            body[4..].copy_from_slice(&icon.to_le_bytes());
            body
        };
        let mut world = capture_world();
        let mut sink = LiveOverlays::new(&mut world);
        let stale = sink.intern(42, body(0xffff), 3.0, false);
        assert_eq!(sink.known(42), Some((stale, 3.0)));
        drop(sink);
        assert_eq!(world.layered_missed.get(&42), Some(&stale));
        assert!(!world.layered_appids.contains_key(&42));

        let mut sink = LiveOverlays::new(&mut world);
        assert_eq!(sink.known(42), None);
        let fresh = sink.intern(42, body(5550), 3.0, true);
        assert_eq!(sink.known(42), Some((fresh, 3.0)));
        assert!(world.layered_missed.is_empty());
        assert_eq!(world.layered_appids.get(&42), Some(&(fresh, 3.0)));
        assert_eq!(&world.appearances[&fresh][4..], &body(5550)[4..]);
    }

    #[test]
    fn hud_records_match_stock_wire_layout() {
        let p = WireHudPlacement {
            object_id: 1, ref_id: 7, key: 9, ver: 3, appid: 0x2000, kind: 2, icon: 11,
        };
        assert_eq!(
            p.body(2),
            [2, 0x0e, 0, 2, 7, 0, 0, 0, 3, 0, 0, 0x20, 0, 0]
        );
        assert_eq!(
            WireHud::removal_body(&[0, 4]),
            [1, 9, 0, 0, 0, 0, 0, 1, 0, 1, 18, 0, 4, 0, 0, 0, 1, 0]
        );
        let hud = WireHud {
            placements: vec![p, WireHudPlacement { object_id: 2, ref_id: 8, key: 10, ..p }],
            ..WireHud::default()
        };
        assert_eq!(
            hud.placement_body(2),
            [
                2, 14, 0, 2, 7, 0, 0, 0, 3, 0, 0, 0x20, 0, 0,
                2, 28, 0, 2, 8, 0, 0, 0, 3, 0, 0, 0x20, 0, 0,
            ]
        );
    }

    #[test]
    fn hud_diff_matches_stock_mixed_frames() {
        let p = |id: u32, ver: u16, appid: u32| WireHudPlacement {
            object_id: id,
            ref_id: id,
            key: id as u16 + 2,
            ver,
            appid,
            kind: 2,
            icon: 0,
        };
        let a = p(1, 2, 6);
        let b = p(2, 3, 7);
        let old = WireHud { placements: vec![a, b], ..WireHud::default() };
        let new = WireHud {
            placements: vec![p(1, 2, 10), p(3, 4, 8)],
            ..WireHud::default()
        };
        let diff = WireHudDiff::between(Some(&old), &new);
        assert_eq!(diff.appids, [10, 8]);
        assert_eq!((diff.updates, diff.removals, diff.adds), (1, 1, 1));
        let mut w = Writer::new();
        new.placements[0].append_body(&mut w, 3);
        append_removal(&mut w, 1);
        new.placements[1].append_body(&mut w, 2);
        assert_eq!(diff.body, w.into_vec());

        let old2 = WireHud {
            placements: vec![a, b, p(3, 4, 8)],
            ..WireHud::default()
        };
        let new2 = WireHud {
            placements: vec![p(4, 5, 9), b, p(3, 4, 10)],
            ..WireHud::default()
        };
        // The first unmatched entry is appended, and DD's cursor then sits
        // after it. The later b and 3 cannot match their old nodes behind the
        // cursor, so the whole list is removed and re-added.
        let diff2 = WireHudDiff::between(Some(&old2), &new2);
        assert_eq!(diff2.appids, [9, 7, 10]);
        assert_eq!((diff2.updates, diff2.removals, diff2.adds), (0, 3, 3));
        let mut w2 = Writer::new();
        append_removal(&mut w2, 0);
        append_removal(&mut w2, 0);
        append_removal(&mut w2, 0);
        new2.placements[0].append_body(&mut w2, 2);
        new2.placements[1].append_body(&mut w2, 2);
        new2.placements[2].append_body(&mut w2, 2);
        assert_eq!(diff2.body, w2.into_vec());

        // Three deletes from [0,1,2,3,4,5] leave [0,3,5]. Stock emits
        // positions 1,1,2 because each delete shifts the next one down.
        let old3 = WireHud {
            placements: (0..6).map(|i| p(i, i as u16 + 2, i as u32 + 6)).collect(),
            ..WireHud::default()
        };
        let new3 = WireHud {
            placements: vec![old3.placements[0], old3.placements[3], old3.placements[5]],
            ..WireHud::default()
        };
        let diff3 = WireHudDiff::between(Some(&old3), &new3);
        assert_eq!(diff3.removals, 3);
        let mut w3 = Writer::new();
        append_removal(&mut w3, 1);
        append_removal(&mut w3, 1);
        append_removal(&mut w3, 2);
        assert_eq!(diff3.body, w3.into_vec());
    }

    #[test]
    fn hud_diff_readds_trailing_items_after_ui_block_replacement() {
        let p = |id: u32, appid: u32| WireHudPlacement {
            object_id: id,
            ref_id: id,
            key: id as u16 + 2,
            ver: id as u16 + 2,
            appid,
            kind: 2,
            icon: 0,
        };
        let base = p(1, 6);
        let item1 = p(4, 10);
        let item2 = p(5, 11);
        let old = WireHud {
            placements: vec![base, p(2, 7), p(3, 8), item1, item2],
            ..WireHud::default()
        };
        let new = WireHud {
            placements: vec![base, p(6, 12), p(7, 13), item1, item2],
            ..WireHud::default()
        };
        let diff = WireHudDiff::between(Some(&old), &new);
        assert_eq!((diff.updates, diff.removals, diff.adds), (0, 4, 4));
        assert_eq!(diff.added_ids, [6, 7, 4, 5]);
        assert_eq!(diff.appids, [12, 13, 10, 11]);
        let mut w = Writer::new();
        for _ in 0..4 {
            append_removal(&mut w, 1);
        }
        for placement in &new.placements[1..] {
            placement.append_body(&mut w, 2);
        }
        assert_eq!(diff.body, w.into_vec());
    }

    #[test]
    fn rle_matches_captured_turf_run() {
        let mut ids = vec![2u32];
        ids.extend(std::iter::repeat(2u32).take(143));
        let mut w = Writer::new();
        encode_rle(&mut w, &ids);
        assert_eq!(w.buf[..5], [2, 0, 0, 0, 0xff]);
        assert_eq!(w.buf[5], 0xff);
        assert_eq!(w.buf[6], 0xff);
        assert_eq!(w.buf[7], 0xff);
        assert_eq!(w.buf[8], 0x8e);
        assert_eq!(w.buf.len(), 9);
    }

    #[test]
    fn map_format_controls_camera_extras() {
        let mut world = capture_defaults();
        world.width = 25;
        world.height = 25;
        world.view_w = 17;
        world.view_h = 17;
        assert_eq!(world.worldstate_body(12, 12, 0, DIR_SOUTH, true)[0], 0xff);
        assert_eq!(&world.initial_inview_body_for(12, 12, &[])[..5], &[0x07, 0x03, 0x00, 0x03, 0x00]);
        assert_eq!(&world.initial_inview_body_for(1, 1, &[])[..1], &[0x01]);

        world.map_format = MAP_ISOMETRIC;
        assert_eq!(world.worldstate_body(12, 12, 0, DIR_SOUTH, true)[0], 0xe7);
        assert_eq!(&world.initial_inview_body_for(12, 12, &[])[..1], &[0x01]);
    }

    #[test]
    fn origin_is_clamped_to_world() {
        let world = WireWorld {
            width: 12,
            height: 12,
            depth: 1,
            win_w: 15,
            win_h: 15,
            view_w: 13,
            view_h: 13,
            turf_appids: vec![vec![0xffff; 144]].into(),
            area_appids: vec![(0, 1)].into(),
            player: WireObject { pixel: [0; 4], object_id: 0, reference: 0, key: 1, appid: 7, x: 4, y: 5, z: 0, dir: 2, kind: 8 },
            base_appid: 7,
            player_apps: HashMap::from([(DIR_SOUTH, 7)]).into(),
            client_appid: 4,
            ..capture_defaults()
        };
        let view = world.viewport();
        assert_eq!(world.origin(4, 5, view), (0, 0));
        assert_eq!(world.footprint(0, 0, view).len(), 144);
    }

    #[test]
    fn tg_map_cache_origin_and_span_match_stock() {
        let world = WireWorld {
            width: 25,
            height: 32,
            depth: 3,
            win_w: 25,
            win_h: 25,
            view_w: 17,
            view_h: 17,
            turf_appids: vec![vec![0xffff; 25 * 32]].into(),
            area_appids: vec![(0, 1)].into(),
            player: WireObject { pixel: [0; 4], object_id: 0, reference: 0, key: 1, appid: 8, x: 7, y: 22, z: 0, dir: 2, kind: 8 },
            base_appid: 8,
            player_apps: HashMap::from([(DIR_SOUTH, 8)]).into(),
            client_appid: 4,
            ..capture_defaults()
        };
        let view = world.viewport();
        assert_eq!(world.map_span(), 27);
        assert_eq!(world.origin(7, 22, view), (0, 5));
        assert_eq!(world.footprint(0, 5, view).len(), 25 * 27);

        // The eye is close enough to the left edge that the x origin clamps to
        // zero; stock omits that extra instead of sending a zero field.
        let state = world.worldstate_body(7, 22, 0, DIR_SOUTH, true);
        assert_eq!(state[0], 0xf7);
        assert_eq!(state[31..33], [13, 0]);

    }

    #[test]
    fn bounds_match_stock_capture() {
        let world = WireWorld {
            width: 12,
            height: 12,
            depth: 1,
            win_w: 23,
            win_h: 23,
            view_w: 15,
            view_h: 15,
            turf_appids: vec![vec![0xffff; 144]].into(),
            area_appids: vec![(0, 1)].into(),
            player: WireObject { pixel: [0; 4], object_id: 0, reference: 0, key: 1, appid: 7, x: 4, y: 5, z: 0, dir: 2, kind: 8 },
            base_appid: 7,
            player_apps: HashMap::from([(DIR_SOUTH, 7)]).into(),
            client_appid: 4,
            ..capture_defaults()
        };
        assert_eq!(world.bounds_body(false), world::INIT_BOUNDS_1);
        assert_eq!(world.bounds_body(true), world::INIT_BOUNDS_2);
    }

    #[test]
    fn shrinking_cells_release_users_without_releasing_a_retained_shared_look() {
        let mut world = capture_defaults();
        world.resize_grid(2, 2, 2);
        let mut shared = 0;
        for cell in 0..8 {
            let (id, _, _) = world.intern_appearance(vec![0, 0, 0, 0, 0xb1]);
            shared = id;
            world.set_turf_appid(cell, id);
            world.set_turf_id(cell, 100 + cell as u32);
            world.set_visual_appid(100 + cell as u32, id);
        }
        world.set_turf_id(0, 200);
        world.set_visual_appid(200, shared);
        assert_eq!(world.visual_appid(100), None);
        let published = world.send_snapshot();
        world.resize_grid(1, 1, 1);
        assert_eq!(world.visual_appids.len(), 1);
        assert_eq!(world.visual_appid(200), Some(shared));
        assert!(world.appearance_body(shared).is_some());
        world.release_appearance(shared);
        assert!(world.appearance_body(shared).is_none(), "seven cropped users and the remaining one were released");
        assert!(published.appearance_body(shared).is_some());
    }

    #[test]
    fn resize_grid_rebases_old_cells_and_defaults_new_cells() {
        let mut world = WireWorld {
            width: 2,
            height: 2,
            depth: 1,
            view_w: 1,
            view_h: 1,
            turf_ids: vec![vec![10, 11, 12, 13]].into(),
            turf_appids: vec![vec![20, 21, 22, 23]].into(),
            turf_area_index: vec![vec![1, 1, 2, 2]].into(),
            area_appids: vec![(1, 100), (2, 101)].into(),
            ..capture_defaults()
        };
        assert!(world.resize_grid(3, 3, 2));
        assert_eq!(world.turf_ids[0].as_slice(), vec![10, 11, 0, 12, 13, 0, 0, 0, 0]);
        assert_eq!(world.turf_appids[0].as_slice(), vec![20, 21, 0, 22, 23, 0, 0, 0, 0]);
        assert_eq!(world.turf_area_index[0].as_slice(), vec![1, 1, 0, 2, 2, 0, 0, 0, 0]);
        assert!(world.turf_ids[1].is_empty());
        assert!(world.turf_appids[1].is_empty());
        assert!(world.turf_area_index[1].is_empty());
        for y in 0..3 {
            for x in 0..3 {
                assert_eq!(world.turf_appid(x, y, 1), 0);
                assert_eq!(world.area_index(x, y, 1), 0);
            }
        }
        assert_eq!(world.area_appids.first(), Some(&(0, 1)));
        assert_eq!(world.view_mode, 3);
    }

    /// The world-data defaults for `0x0007`'s eye/vision block: the
    /// minimal-world capture's values.
    fn capture_defaults() -> WireWorld {
        WireWorld {
            width: 0,
            height: 0,
            depth: 0,
            win_w: 0,
            win_h: 0,
            view_w: 0,
            view_h: 0,
            world_name: "Rustyond Test".to_string(),
            tick_ms: 50,
            turf_ids: Vec::new().into(),
            turf_appids: Vec::new().into(),
            turf_area_index: Vec::new().into(),
            area_appids: Vec::new().into(),
            area_index: HashMap::new(),
            player: WireObject { pixel: [0; 4],
                object_id: 0, reference: 0, key: 1, appid: 0,
                x: 0, y: 0, z: 0, dir: DIR_SOUTH, kind: 0x08,
            },
            base_appid: 0,
            player_apps: Default::default(),
            client_appid: 0,
            objects: ObjectIndex::default(),
            appearances: BTreeMap::new().into(),
            appids: AppidAllocator::new(6, 11),
            refs: WireRefs::default(),
            visual_appids: HashMap::new(),
            view_mode: 48,
            tile_w: 32,
            tile_h: 32,
            map_format: MAP_TOPDOWN,
            glide_size: 0.0,
            sight: 0,
            see_in_dark: 2,
            see_invisible: 0,
            eye_flags: 0x86,
            layered_appids: HashMap::new(),
            layered_missed: HashMap::new(),
            overlays: Default::default(),
            draw_geometry: Default::default(),
        }
    }

    pub(super) fn capture_world() -> WireWorld {
        WireWorld {
            width: 12,
            height: 12,
            depth: 1,
            win_w: 23,
            win_h: 23,
            view_w: 15,
            view_h: 15,
            turf_ids: vec![vec![1; 144]].into(),
            turf_appids: vec![vec![2; 144]].into(),
            // The stock 0x0020 capture carries an all-default-area run.
            turf_area_index: vec![vec![0; 144]].into(),
            area_appids: vec![(0, 1)].into(),
            objects: ObjectIndex::from_objects(vec![WireObject { pixel: [0; 4],
                object_id: 1,
                reference: 0,
                key: 1,
                appid: 3,
                x: 8,
                y: 5,
                z: 0,
                dir: DIR_SOUTH,
                kind: 0x09,
            }]),
            player: WireObject { pixel: [0; 4], object_id: 0, reference: 0, key: 2, appid: 8, x: 4, y: 5, z: 0, dir: DIR_SOUTH, kind: 0x08 },
            base_appid: 7,
            player_apps: HashMap::from([
                (DIR_NORTH, 10),
                (DIR_SOUTH, 8),
                (DIR_EAST, 6),
                (DIR_WEST, 9),
            ]).into(),
            client_appid: 4,
            ..capture_defaults()
        }
    }

    #[test]
    fn generated_world_bodies_match_stock_capture() {
        let world = capture_world();
        assert_eq!(world.map_grid_body(4, 5, 0), world::MAP_GRID);
        assert_eq!(world.turf_grid_body(4, 5, 0), world::TURF_GRID);
        assert_eq!(world.inview_body(4, 5, 0), world::INVIEW_OBSTACLE);
    }

    #[test]
    fn hud_appids_are_reserved_before_dynamic_map_appids() {
        // Minimal world: boot high-water 8, HUD screen atom takes 8, so the
        // first journaled turf appearance must be 9, not the HUD's own id.
        let mut world = WireWorld {
            appids: AppidAllocator::new(6, 8),
            ..capture_defaults()
        };
        assert_eq!(world.reserve_appids([8]), 8);
        assert_eq!(world.next_appid(), 9);
        assert_eq!(world.alloc_appid(), 9);
        assert_eq!(world.next_appid(), 10);
    }

    #[test]
    fn hud_registers_appearances_across_the_no_appearance_sentinel() {
        crate::runtime::with_test_vm(|vm| {
            let first = vm.heap().alloc(4, &[]);
            let second = vm.heap().alloc(4, &[]);
            let items = vm.lists().create(vec![Val::object(first), Val::object(second)], false);
            let screen = vm.alloc_name("screen");
            let client = vm.heap().alloc(0, &[(screen, Val { tag: 0x28, data: items })]);
            let mut world = capture_world();
            world.reserve_appids([0xfffd]);
            let (hud, _) = world.hud_from_vm(vm, &[], client, None, &HashMap::new());
            assert_eq!(hud.placements.len(), 2);
            for (entry, id) in hud.placements.iter().zip([0xfffe_u32, 0x10000]) {
                assert_eq!(entry.appid, id);
                let (_, definition) = hud.appearances.iter().find(|(a, _)| *a == id).unwrap();
                assert_eq!(&definition[..4], &id.to_le_bytes());
                assert_eq!(&entry.body(2)[10..14], &id.to_le_bytes());
            }
        });
    }

    /// Walk a header-less object-array body the way Fugue's `g3_inview.cpp`
    /// does and return the record count of each array that is present.
    fn array_counts(body: &[u8], header: usize) -> Vec<usize> {
        let mut at = header;
        let mut counts = Vec::new();
        // new, pos, bind, dir, appearance, pixel, bounds, step: fixed widths.
        for width in [0usize, 6, 4, 1, 4, 8, 8, 8] {
            if at >= body.len() {
                break;
            }
            let n = body[at] as usize;
            at += 1 + n * (6 + width);
            counts.push(n);
        }
        assert!(at <= body.len(), "array walk ran past the body");
        counts
    }

    fn many(n: u32, kind: u8) -> Vec<WireObject> {
        (0..n)
            .map(|i| WireObject { pixel: [0; 4],
                object_id: 1000 + i + u32::from(kind) * 10_000,
                appid: 3,
                x: (i % 20) as u16,
                y: (i / 20) as u16,
                z: 0,
                dir: DIR_SOUTH,
                kind,
                reference: i,
                key: (i + 1) as u16,
            })
            .collect()
    }

    #[test]
    fn object_frames_split_above_255_and_route_mobs_to_0007() {
        let objs = many(300, 0x09);
        let mobs = many(3, 0x08);
        let items: Vec<&WireObject> = objs.iter().chain(mobs.iter()).collect();
        let frames = WireWorld::object_frames(&items);
        let types: Vec<u16> = frames.iter().map(|(t, _)| *t).collect();
        assert_eq!(types, vec![0x0008, 0x0008, 0x0007]);
        // Every frame is complete: all five leading arrays carry the chunk.
        assert_eq!(array_counts(&frames[0].1, 1)[..6], [0, 255, 255, 255, 255, 255]);
        assert_eq!(array_counts(&frames[1].1, 1)[..6], [0, 45, 45, 45, 45, 45]);
        // A mob update is a 0x0007 with flags 1: no eye prologue, so the object
        // arrays start at byte 1 and address the mob table.
        assert_eq!(frames[2].1[0], 1);
        assert_eq!(array_counts(&frames[2].1, 1)[..6], [0, 3, 3, 3, 3, 3]);
    }

    #[test]
    fn initial_inview_sends_every_frame() {
        let mut world = capture_world();
        world.objects = ObjectIndex::from_objects(many(300, 0x09).into_iter().chain(many(2, 0x08))).into();
        let view = world.viewport();
        let items = world.visible_objects_with(4, 5, 0, view);
        assert_eq!(items.len(), 302);
        let frames = world.initial_inview_frames(4, 5, &items, view);
        let types: Vec<u16> = frames.iter().map(|(t, _)| *t).collect();
        assert_eq!(types, vec![0x0008, 0x0008, 0x0007]);
        // The capture world fits its view, so the boot header is the short form.
        assert_eq!(frames[0].1[0], 0x01);
        let total: usize = frames.iter().map(|(_, b)| array_counts(b, 1)[1]).sum();
        assert_eq!(total, 302);
        // The single-object capture is unchanged.
        let single = capture_world();
        let frames = single.initial_inview_frames(4, 5, &single.visible_objects(4, 5, 0), single.viewport());
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn offview_and_delete_keep_each_records_key() {
        let frames = WireWorld::offview_frames(Table::Obj, &[(7, 42)]);
        assert_eq!(frames.len(), 1);
        let body = &frames[0].1;
        assert_eq!(frames[0].0, 0x0008);
        // flags, new=0, pos=1, then [id u32][key u16][0xffff 0xffff z].
        assert_eq!(&body[..3], &[1, 0, 1]);
        assert_eq!(&body[3..7], &7u32.to_le_bytes());
        assert_eq!(&body[7..9], &42u16.to_le_bytes());
        assert_eq!(&body[9..13], &[0xff, 0xff, 0xff, 0xff]);
        let mobs = WireWorld::offview_frames(Table::Mob, &[(1, 2)]);
        assert_eq!((mobs[0].0, mobs[0].1[0]), (0x0007, 1));
        let records: Vec<(u32, u16)> = (0..300).map(|i| (i, 1)).collect();
        assert_eq!(WireWorld::delete_frames(Table::Obj, &records).len(), 2);
    }

    #[test]
    fn cell_refresh_carries_area_bindings_with_or_without_cells() {
        let frames = WireWorld::cell_refresh_bodies(&[(159, 0, 1)], &[(1, 8)]);
        assert_eq!(frames, vec![vec![
            1, 0, 159, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
            1, 0, 1, 0, 0, 0, 8, 0, 0, 0,
        ]]);
        assert_eq!(WireWorld::cell_refresh_bodies(&[], &[(1, 6)]), vec![vec![
            0, 0, 1, 0, 1, 0, 0, 0, 6, 0, 0, 0,
        ]]);
    }

    #[test]
    fn cell_refresh_splits_at_the_u16_count() {
        let cells: Vec<(u32, u32, u32)> = (0..70_000).map(|i| (i, 5, 0)).collect();
        let bodies = WireWorld::cell_refresh_bodies(&cells, &[]);
        assert_eq!(bodies.len(), 2);
        assert_eq!(u16::from_le_bytes([bodies[0][0], bodies[0][1]]), u16::MAX);
        assert_eq!(u16::from_le_bytes([bodies[1][0], bodies[1][1]]) as usize, 70_000 - u16::MAX as usize);
        assert_eq!(bodies[1].len(), 2 + (70_000 - u16::MAX as usize) * 12);
    }

    #[test]
    fn worldstate_names_the_clients_own_self_record() {
        let world = capture_world();
        let view = world.viewport();
        let eye = world.eye_state();
        let me = SelfRec { reference: 5, key: 9 };
        let body = world.worldstate_for(4, 5, 0, DIR_SOUTH, false, view, &eye, me, &moved_delta(), world.player_appid(DIR_SOUTH));
        // The movement frame ends with new=0, then pos/bind/dir/appearance,
        // each one record naming the self ref and key.
        let record = [5u8, 0, 0, 0, 9, 0];
        assert_eq!(body.windows(6).filter(|w| *w == record).count(), 4);
        // The preview player keeps ref 0.
        let preview = world.worldstate_body(4, 5, 0, DIR_SOUTH, false);
        assert!(preview.windows(6).any(|w| w == [0, 0, 0, 0, 2, 0]));
    }

    #[test]
    fn view_appids_cover_the_map_and_its_objects() {
        let world = capture_world();
        let ids = world.view_appids(4, 5, 0);
        assert!(ids.contains(&2), "turf appid missing: {ids:?}");
        assert!(ids.contains(&3), "object appid missing: {ids:?}");
        assert!(!ids.contains(&0xffff), "sentinel must not be published");
    }

    #[test]
    fn worldstate_reports_inherited_eye_and_vision_values() {
        let mut world = capture_defaults();
        world.eye_flags = 0x6020_0000;
        world.see_in_dark = 64;
        world.see_invisible = 60;
        world.sight = 60;
        world.glide_size = 32.0;

        let initial = world.worldstate_body_at(4, 5, 0, DIR_SOUTH, true, (4, 5));
        assert!(initial.windows(4).any(|w| w == 0x6020_0000u32.to_le_bytes()));
        assert!(initial.windows(5).any(|w| w == [0x73, 64, 60, 0, 0]));

        let moving = world.worldstate_body_at(4, 5, 0, DIR_SOUTH, false, (4, 5));
        assert!(moving.windows(4).any(|w| w == 0x6020_0000u32.to_le_bytes()));
        assert!(!moving.windows(4).any(|w| w == 0x6020_0200u32.to_le_bytes()));
    }

    fn eye(sight: u32, see_in_dark: u8, see_invisible: u8) -> EyeState {
        EyeState { sight, see_in_dark, see_invisible, ..EyeState::default() }
    }

    #[test]
    fn a_fresh_link_sends_every_vision_field_and_then_only_changes() {
        // DD's reset forces sight, see_in_dark and see_invisible into the first
        // frame and marks the pixel offset dirty (101c7f60, 101e4d00).
        let mut sent = VisionSent::fresh();
        let lobby = eye(0x3c, 255, 60);
        let first = sent.delta(&lobby);
        assert_eq!((first.sight, first.see_in_dark, first.see_invisible), (Some(0x3c), Some(255), Some(60)));
        assert_eq!(first.pixel, Some([0; 4]));
        sent.commit(&first);
        assert!(sent.delta(&lobby).is_empty());
        // Values equal to the reset state still go out the first time.
        let mut plain = VisionSent::fresh();
        let d = plain.delta(&eye(0, 2, 0));
        assert_eq!((d.sight, d.see_in_dark, d.see_invisible), (Some(0), Some(2), Some(0)));
        plain.commit(&d);
        // Joining: the human drops the lobby's SEE_TURFS|SEE_OBJS|SEE_MOBS and
        // see_invisible; only the changed fields are carried.
        let human = eye(0, 255, 25);
        let d = sent.delta(&human);
        assert_eq!((d.sight, d.see_in_dark, d.see_invisible, d.pixel), (Some(0), None, Some(25), None));
        // flags 0x01|0x20|0x80, sight byte, sub 0x02, see_invisible, empty arrays.
        let mut want = vec![0xa1, 0x00, 0x02, 25];
        want.extend([0; 11]);
        assert_eq!(WireWorld::vision_body(&d), want);
    }

    #[test]
    fn a_live_glide_size_wins_over_its_compiled_default() {
        // TG compiles /atom/movable/glide_size = 8, then /client/Move() writes
        // the per-step value (often 32, or less when the mob is slowed). The old
        // max-of-candidates rule reported 8 for every slower step.
        assert_eq!(effective_eye_number(Some(4.0), &[8.0], 0.0), 4.0);
        assert_eq!(effective_eye_number(Some(32.0), &[8.0], 0.0), 32.0);
        assert_eq!(effective_eye_number(Some(0.0), &[8.0, 4.0], 0.0), 8.0);
        assert_eq!(effective_eye_number(None, &[8.0, 4.0], 0.0), 8.0);
        assert_eq!(effective_eye_number(None, &[], 2.5), 2.5);
    }

    #[test]
    fn own_mob_word_sets_the_setdir_movement_bit() {
        // Atom_SetDir (101f9510) ORs 0x200 into the appearance flags only on a
        // changed nonzero dir. It is part of the interned body, not a send flag.
        assert_eq!(own_mob_word(0x86, false), 0x86);
        assert_eq!(own_mob_word(0x86, true), 0x286);
        assert_eq!(own_mob_word(0x60200000, true), 0x60200200);
    }

    #[test]
    fn moved_player_appearances_intern_by_body_not_by_shared_direction() {
        let mut world = capture_world();
        // A per-client step calls the shared allocator but keeps the returned
        // appid on that connection. Different looks get different ids; the same
        // look reuses one, exactly as DD's appearance tree does.
        let (east, east_body, _) = world.intern_appearance(vec![0, 0, 0, 0, 1, 2, 3]);
        let (northeast, ne_body, _) = world.intern_appearance(vec![0, 0, 0, 0, 4, 5, 6]);
        assert_ne!(east, northeast);
        // The shared boot map is untouched: two clients may face the same dir
        // with different appearances.
        assert_eq!(world.player_appid(DIR_SOUTHWEST), world.player.appid);
        assert_eq!(world.appearance_body(east), Some(east_body.as_slice()));
        assert_eq!(world.appearance_body(northeast), Some(ne_body.as_slice()));
        let (again, _, _) = world.intern_appearance(vec![0, 0, 0, 0, 1, 2, 3]);
        assert_eq!(again, east);
    }

    #[test]
    fn worldstate_uses_each_clients_own_identity_appid() {
        let world = capture_world();
        let view = world.viewport();
        let eye = world.eye_state();
        let me = SelfRec { reference: 5, key: 9 };
        let a = world.worldstate_for(4, 5, 0, DIR_EAST, false, view, &eye, me,
            &moved_delta(), 100);
        let b = world.worldstate_for(4, 5, 0, DIR_EAST, false, view, &eye, me,
            &moved_delta(), 200);
        assert_ne!(a, b);
        assert!(a.windows(4).any(|w| w == 100u32.to_le_bytes()));
        assert!(b.windows(4).any(|w| w == 200u32.to_le_bytes()));
        assert!(!b.windows(4).any(|w| w == 100u32.to_le_bytes()));
        // A fresh link's 0x0007 must bind the same live id as its 0x0009 and
        // 0x0026; falling back to the boot id here showed the cached overlays.
        let initial = world.worldstate_for(4, 5, 0, DIR_EAST, true, view, &eye, me,
            &WireWorld::test_delta(&eye, true, 4, 5), 300);
        assert!(initial.windows(4).any(|w| w == 300u32.to_le_bytes()));
        assert!(!initial.windows(4).any(|w| w == world.base_appid.to_le_bytes()));
    }

    #[test]
    fn worldstate_axis_bits_follow_coordinates_not_direction() {
        let world = capture_world();
        let view = world.viewport();
        let state = world.eye_state();
        let me = SelfRec { reference: 5, key: 9 };
        let body = |from: (u16, u16), to: (u16, u16), dir: u8| {
            let delta = VisionDelta { position_sent: Some(from), ..VisionDelta::default() };
            world.worldstate_for_live_eye(
                to.0, to.1, 0, dir, false, view, &state, me, &delta, 77, 900, 900,
            )
        };
        assert_eq!(body((3, 5), (4, 5), DIR_SOUTH)[0] & 0x06, 0x02);
        assert_eq!(body((4, 4), (4, 5), DIR_EAST)[0] & 0x06, 0x04);
        assert_eq!(body((3, 4), (4, 5), DIR_NORTH)[0] & 0x06, 0x06);
    }

    #[test]
    fn worldstate_switches_the_eye_descriptor_and_appearance_when_eye_leaves_the_mob() {
        let world = capture_world();
        let view = world.viewport();
        let mut eye = world.eye_state();
        eye.eye_ref = Some(EyeRef { tag: 2, reference: 1234 });
        let me = SelfRec { reference: 5, key: 9 };
        let mob = 900;
        let eye_atom = 1;
        let body = world.worldstate_for_live_eye(
            4, 5, 0, DIR_EAST, false, view, &eye, me, &moved_delta(), 77,
            mob, eye_atom,
        );
        // Flags 0x03: movement plus the x pair. The eye descriptor starts at 5;
        // movement frames carry only one axis, never both.
        assert_eq!(body[0], 0x03);
        assert_eq!(body[5], 0, "a different eye is not the own-mob descriptor");
        assert_eq!(body[6], 0x02, "the descriptor carries the eye's wire ref");
        assert_eq!(&body[7..11], &1234u32.to_le_bytes());
        assert_eq!(body[11], eye.view_mode);
        assert!(body.windows(4).any(|w| w == 77u32.to_le_bytes()));
        // The object arrays keep the mob's wire record, not its VM id: the eye
        // descriptor is the only place the target atom is named directly.
        assert!(body.windows(4).any(|w| w == me.reference.to_le_bytes()));
        assert!(!body.windows(4).any(|w| w == mob.to_le_bytes()));

        let own = world.worldstate_for_live_eye(
            4, 5, 0, DIR_EAST, false, view, &eye, me, &moved_delta(), 77,
            mob, mob,
        );
        assert_eq!(own[5], 1);
        assert_eq!(own[6], eye.view_mode);
        assert_eq!(body.len(), own.len() + 5, "kind 0 adds a typed value");
    }

    #[test]
    fn worldstate_writes_the_mob_eye_tag_for_a_mob_eye() {
        let world = capture_world();
        let view = world.viewport();
        let mut eye = world.eye_state();
        eye.eye_ref = Some(EyeRef { tag: 3, reference: 4321 });
        let body = world.worldstate_for_live_eye(
            4, 5, 0, DIR_EAST, false, view, &eye, SelfRec { reference: 5, key: 9 },
            &moved_delta(), 77, 900, 2,
        );
        assert_eq!(body[5], 0);
        assert_eq!(body[6], 3, "a mob eye carries DM tag 3");
        assert_eq!(&body[7..11], &4321u32.to_le_bytes());
    }

    #[test]
    fn worldstate_self_record_modes_are_written_explicitly() {
        let world = capture_world();
        let view = world.viewport();
        let mut state = world.eye_state();
        state.eye_ref = Some(EyeRef { tag: 2, reference: 1234 });
        let me = SelfRec { reference: 5, key: 9 };
        let delta = moved_delta();
        let frame = |mode| {
            world.worldstate_for_live_eye_mode(
                4, 5, 0, DIR_EAST, false, view, &state, me, &delta, 77,
                mode, 900, 1,
            )
        };
        // [flags][x pair][kind 0 + tag 2 + ref + eye block] puts the object
        // arrays at 32. The full record starts with a zero new count; the bare
        // record is a counted ref/key and no other arrays; empty has all zero.
        let full = frame(SelfRecordMode::Full);
        assert_eq!(full[32], 0);
        assert_eq!(full[33], 1);
        assert_eq!(&full[34..38], &me.reference.to_le_bytes());

        let bare = frame(SelfRecordMode::BareNew);
        assert_eq!(bare[32], 1);
        assert_eq!(&bare[33..37], &me.reference.to_le_bytes());
        assert_eq!(&bare[37..39], &me.key.to_le_bytes());
        assert!(bare[39..].iter().all(|&b| b == 0));

        let empty = frame(SelfRecordMode::Empty);
        assert!(empty[32..].iter().all(|&b| b == 0));
        assert_eq!(bare.len(), empty.len() + 6, "a bare record adds its 6-byte ref/key");
    }

    #[test]
    fn direction_only_worldstate_is_a_compact_self_record() {
        let world = capture_world();
        let me = world.preview_self();
        let body = world.worldstate_for_live_eye_mode(
            4, 5, 0, DIR_EAST, false, world.viewport(), &world.eye_state(), me,
            &VisionDelta::default(), 77, SelfRecordMode::Full, 0, 0,
        );
        // A turn in place carries no axes, eye block, origin or vision change:
        // flags 0x01, then the object arrays with the new dir byte.
        assert_eq!(body[0], 0x01);
        assert_eq!(body[1], 0, "new array");
        assert_eq!(body[2], 1, "positioned self record");
        assert_eq!(&body[3..7], &me.reference.to_le_bytes());
        assert_eq!(&body[7..9], &me.key.to_le_bytes());
        assert_eq!(&body[9..11], &4u16.to_le_bytes());
        assert_eq!(&body[11..13], &5u16.to_le_bytes());
        assert_eq!(&body[13..15], &0u16.to_le_bytes());
        assert_eq!(body[26], 1, "dir array");
        assert_eq!(body[33], DIR_EAST);
    }

    #[test]
    fn viewport_resize_worldstate_sets_eye_axes_and_f40_names_eye_area() {
        let mut world = capture_world();
        let plane = usize::from(world.width) * usize::from(world.height);
        world.turf_area_index = vec![vec![5; plane]].into();
        world.area_appids = vec![(0, 1), (5, 777)].into();
        let view = world.viewport();
        let me = world.preview_self();
        let state = world.eye_state();

        // Initial frame flags & 0x40 carries (tag=4, area_ref=5, area_appid=777).
        let init_delta = VisionDelta { bounds: true, ..WireWorld::test_delta(&state, true, 4, 5) };
        let init = world.worldstate_for_live_eye_mode(
            4, 5, 0, DIR_SOUTH, true, view, &state, me, &init_delta, 77,
            SelfRecordMode::Full, 0, 0,
        );
        assert_ne!(init[0] & 0x40, 0);
        let needle = [4u8, 5, 0, 0, 0, 0x09, 0x03, 0, 0];
        assert!(init.windows(needle.len()).any(|w| w == needle), "f40 must carry eye turf area ref and appid");

        // Bounds resize with unchanged (x, y) forces 0x02|0x04 eye axes + descriptor
        // and uses empty 11-byte self arrays when the mob did not move.
        let resize_delta = VisionDelta {
            position_sent: Some((4, 5)),
            force_eye: true,
            ..VisionDelta::default()
        };
        let resized = world.worldstate_for_live_eye_mode(
            4, 5, 0, DIR_SOUTH, false, view, &state, me, &resize_delta, 77,
            SelfRecordMode::Empty, 0, 0,
        );
        assert_eq!(resized[0] & 0x07, 0x07);
        assert_eq!(u16::from_le_bytes([resized[1], resized[2]]), 4);
        assert_eq!(u16::from_le_bytes([resized[5], resized[6]]), 5);
        assert_eq!(resized[0] & 0x40, 0);
        assert!(resized[resized.len() - 11..].iter().all(|&b| b == 0));

        // Area change on a live step or teleport writes 0x40 + (4, area_ref, area_appid).
        let area_delta = VisionDelta {
            position_sent: Some((3, 5)),
            area_changed: true,
            ..VisionDelta::default()
        };
        let moved_area = world.worldstate_for_live_eye_mode(
            4, 5, 0, DIR_EAST, false, view, &state, me, &area_delta, 77,
            SelfRecordMode::Full, 0, 0,
        );
        assert_ne!(moved_area[0] & 0x40, 0);
        assert!(moved_area.windows(needle.len()).any(|w| w == needle));
        let teleported_area = world.teleport_worldstate_body_with_eye(
            (4, 5, 0), (1, 1), view, me, &state, &area_delta, SelfRecordMode::Full, 0, 0,
        );
        assert_ne!(teleported_area[0] & 0x40, 0);
        assert!(teleported_area.windows(needle.len()).any(|w| w == needle));

        // WireHud splits placement_bodies and WireHudDiff::bodies at 72 ops per frame.
        let hud = WireHud {
            appearances: Vec::new(),
            placements: (0..150u32).map(|i| WireHudPlacement {
                object_id: i + 1, ref_id: i + 1, key: 1, ver: 1, appid: 10, kind: 2, icon: 0,
            }).collect(),
        };
        let chunks = hud.placement_bodies(2);
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), [72 * 14, 72 * 14, 6 * 14]);
        let diff = WireHudDiff::between(None, &hud);
        assert_eq!(diff.bodies.iter().map(Vec::len).collect::<Vec<_>>(), [72 * 14, 72 * 14, 6 * 14]);
    }

    #[test]
    fn compact_worldstate_frames_keep_the_explicit_eye_descriptor() {
        let world = capture_world();
        let view = world.viewport();
        let mut state = world.eye_state();
        state.eye_ref = Some(EyeRef { tag: 2, reference: 1234 });
        let me = SelfRec { reference: 5, key: 9 };
        let (mob, eye_atom) = (900, 1);
        let delta = moved_delta();

        let teleport = world.teleport_worldstate_body_with_eye(
            (4, 5, 0), (3, 5), view, me, &state, &delta,
            SelfRecordMode::BareNew, mob, eye_atom,
        );
        assert_eq!(teleport[0], 0x03);
        assert_eq!(teleport[5], 0);
        assert_eq!(teleport[6], 0x02);
        assert_eq!(&teleport[7..11], &1234u32.to_le_bytes());
        assert_eq!(teleport[32], 1, "a teleport also replaces the self record once");

        let glide = world.glide_body(
            4, 5, view, &state, &delta, me, SelfRecordMode::Empty, mob, eye_atom,
        );
        assert_eq!(glide[0], 0x03);
        assert_eq!(glide[5], 0);
        assert_eq!(glide[6], 0x02);
        assert_eq!(&glide[7..11], &1234u32.to_le_bytes());
        assert!(glide[32..].iter().all(|&b| b == 0));
    }

    #[test]
    fn same_tile_teleport_still_declares_its_eye_block() {
        let world = capture_world();
        let view = world.viewport();
        let mut state = world.eye_state();
        state.eye_ref = Some(EyeRef { tag: 2, reference: 1234 });
        let me = SelfRec { reference: 5, key: 9 };
        let delta = VisionDelta::default();

        let body = world.teleport_worldstate_body_with_eye(
            (4, 5, 0), (4, 5), view, me, &state, &delta,
            SelfRecordMode::Full, 900, 1,
        );
        // Without the x fallback the client reads the eye descriptor as object
        // arrays and eventually treats the tile-size float as a mob ref.
        assert_eq!(body[0] & 0x06, 0x02);
        assert_eq!(&body[1..3], &4u16.to_le_bytes());
        assert_eq!(&body[3..5], &world.eye_position(4, 5, view).0.to_le_bytes());
        assert_eq!(body[5], 0);
        assert_eq!(body[6], 2);
        assert_eq!(&body[7..11], &1234u32.to_le_bytes());
        assert_eq!(body[32], 0, "the arrays begin after the declared eye block");
    }

    #[test]
    fn same_tile_adminghost_teleport_cannot_feed_a_tile_float_as_a_mob_ref() {
        // The F5 capture's last frame had no axis bits but still carried this
        // eye block. DreamSeeker then read offset 14 as a step count and the
        // 32.0f tile word as ref 0x42000000, overflowing AllocateCmob.
        let world = capture_world();
        let view = world.viewport();
        let state = EyeState {
            eye_flags: 0x6030_4b01,
            view_mode: 3,
            glide_size: 8.0,
            ..world.eye_state()
        };
        let me = SelfRec { reference: 0x14, key: 0x372d };
        let body = world.teleport_worldstate_body_with_eye(
            (140, 135, 1), (140, 135), view, me, &state,
            &VisionDelta::default(), SelfRecordMode::Full, 0x14, 0x14,
        );
        assert_eq!(body[0], 0x03);
        assert_eq!(&body[7..11], &0x6030_4b01u32.to_le_bytes());
        assert_eq!(&body[19..23], &32.0f32.to_le_bytes());
        assert_eq!(body[27], 0, "new array begins after the eye descriptor");
        assert_eq!(body[28], 1);
        assert_eq!(&body[29..33], &0x14u32.to_le_bytes());
        assert_eq!(&body[33..35], &0x372du16.to_le_bytes());
    }

    #[test]
    fn animate_movement_bits_follow_byond_packing() {
        // Appearance::SetAnimVar converts with FloatTou4c, then writes
        // (value - 1) & 3 into bits 14-15 and bit 10 for a zero value.
        assert_eq!(animate_movement_bits(1.0), 0);
        assert_eq!(animate_movement_bits(2.0), 0x4000);
        assert_eq!(animate_movement_bits(3.0), 0x8000);
        assert_eq!(animate_movement_bits(0.0), 0xc400);
        assert_eq!(animate_movement_bits(-1.0), 0xc400);
        assert_eq!(animate_movement_bits(4.0), 0xc000);
        assert_eq!(animate_movement_bits(f32::NAN), 0xc400);
    }

    #[test]
    fn a_glide_change_alone_sends_the_eye_block_on_the_x_axis() {
        let world = capture_world();
        let mut state = world.eye_state();
        state.glide_size = 2.5;
        let body = world.glide_body(
            4, 5, world.viewport(), &state, &VisionDelta::default(),
            world.preview_self(), SelfRecordMode::Empty, 0, 0,
        );
        // flags 0x03, x and eye x, then the eye block with the new glide size
        // at offset 15 (kind, view_mode, flags, 0, glide).
        assert_eq!(body[0], 0x03);
        assert_eq!(&body[1..3], &4u16.to_le_bytes());
        assert_eq!(&body[15..19], &2.5f32.to_le_bytes());
        assert_eq!(body.len(), 1 + 4 + 22 + 11);
    }

    #[test]
    fn sight_above_a_byte_goes_in_vision_sub_bit_4() {
        // SEE_BLACKNESS (1 << 10) and see_infrared (bit 16) do not fit flag
        // 0x20's byte: DD sends the whole word in sub 0x04 instead.
        let d = VisionSent::fresh().delta(&eye(0x1_0400 | 0x3c, 2, 0));
        let body = WireWorld::vision_body(&VisionDelta { pixel: None, ..d });
        let mut want = vec![0x81, 0x07, 2, 0];
        want.extend(0x1_043cu32.to_le_bytes());
        want.extend([0; 11]);
        assert_eq!(body, want);

        let world = capture_world();
        let state = eye(0x400, 2, 0);
        let initial = VisionDelta { bounds: true, ..VisionSent::fresh().delta(&state) };
        let body = world.worldstate_for(4, 5, 0, DIR_SOUTH, true, world.viewport(), &state, world.preview_self(), &initial, world.base_appid);
        assert_eq!(body[0] & 0xa0, 0x80, "no sight byte when sight is wide");
        assert!(body.windows(5).any(|w| w == [0x77, 2, 0, 0x00, 0x04]));
    }

    #[test]
    fn movement_frames_carry_changed_vision() {
        let world = capture_world();
        let state = eye(0x3c, 2, 0);
        let d = VisionDelta { sight: Some(0x3c), ..moved_delta() };
        let body = world.worldstate_for(4, 5, 0, DIR_EAST, false, world.viewport(), &state, world.preview_self(), &d, world.player_appid(DIR_EAST));
        assert_eq!(body[0], 0x23);
        let plain = world.worldstate_for(4, 5, 0, DIR_EAST, false, world.viewport(), &state, world.preview_self(), &moved_delta(), world.player_appid(DIR_EAST));
        // The sight byte sits right after the eye block and nothing else moves.
        // [flags][x pair 4][eye block 22] then the sight byte.
        let mut expect = plain.clone();
        expect[0] = 0x23;
        expect.insert(27, 0x3c);
        assert_eq!(body, expect);
    }

    #[test]
    fn a_recentred_cache_sends_only_the_cells_the_client_lacks() {
        let mut world = capture_world();
        world.width = 60;
        world.height = 60;
        world.turf_ids = vec![vec![1; 3600]].into();
        world.turf_appids = vec![(0..3600).collect()].into();
        world.turf_area_index = vec![vec![0; 3600]].into();
        let view = world.viewport();
        let (cache_w, cache_h) = view.cache();
        let (ox, oy, _, _) = world.cache_rect(20, 20, view);
        // Five tiles east: five new columns.
        let cells = world.cache_gain(25, 20, view, (ox, oy));
        assert_eq!(cells.len(), 5 * cache_h as usize);
        let (nx, ny, _, _) = world.cache_rect(25, 20, view);
        assert!(cells.iter().all(|&(x, y)| x >= ox + cache_w && x < nx + cache_w && y >= ny));
        let (map, areas) = world.cache_delta_bodies(25, 20, 0, view, (ox, oy), &mut HashSet::new());
        assert_eq!(&map[..6], &[nx as u8, 0, ny as u8, 0, 0, 0]);
        // y-outer, x-inner: the first new cell is the top-left of the new strip.
        assert_eq!(&map[6..10], &u32::from(cells[0].1 * 60 + cells[0].0).to_le_bytes());
        assert_eq!(cells[0], (ox + cache_w, ny));
        // The area grid is one run over the same cells, then the bindings.
        assert!(areas.ends_with(&[1, 0, 0, 0, 0, 0, 1, 0, 0, 0]));
        // A jump with nothing in common sends the whole new footprint.
        assert_eq!(world.cache_gain(55, 55, view, (ox, oy)).len(), cache_w as usize * cache_h as usize);
    }

    #[test]
    fn turf_appids_come_from_the_requested_z_level() {
        // grid_index is x + y * width + z * width * height. Keep the layers
        // distinct so a layer-0 regression cannot pass by accident.
        let world = WireWorld {
            width: 2,
            height: 1,
            depth: 2,
            view_w: 3,
            view_h: 3,
            win_w: 5,
            win_h: 5,
            turf_ids: vec![vec![1, 2], vec![3, 4]].into(),
            turf_appids: vec![vec![10, 20], vec![30, 40]].into(),
            turf_area_index: vec![vec![0; 2], vec![0; 2]].into(),
            ..capture_defaults()
        };
        assert_eq!(world.turf_appid(0, 0, 0), 10);
        assert_eq!(world.turf_appid(1, 0, 0), 20);
        assert_eq!(world.turf_appid(0, 0, 1), 30);
        assert_eq!(world.turf_appid(1, 0, 1), 40);
        assert_eq!(world.turf_appid(0, 0, 2), 0xffff);
        let ids = world.view_appids(0, 0, 1);
        assert!(ids.contains(&30), "upper-level turf missing: {ids:?}");
        assert!(ids.contains(&40), "upper-level turf missing: {ids:?}");
        assert!(!ids.contains(&10), "layer-0 turf leaked into z=1: {ids:?}");
    }

    #[test]
    fn overlay_word_carries_appearance_flags() {
        // RESET_COLOR | KEEP_TOGETHER, in the high flags part of the word.
        assert_eq!(overlay_word(2 | 32), 0x0440_0000);
        // TILE_BOUND | PIXEL_SCALE | LONG_GLIDE: the stock TG mob word's high bits.
        assert_eq!(overlay_word(0x301) & !0x1f_ffff, 0x6020_0000);
        // TILE_MOVER is not in the word.
        assert_eq!(overlay_word(0x800), 0);
        let body = appearance(&AppearanceParams {
            template: template(0x09, DIR_SOUTH),
            name: "o",
            icon: 0xffff,
            dir: DIR_SOUTH,
            aflags: Some(overlay_word(2 | 32)),
            ..Default::default()
        })
        .unwrap();
        // id, name, suffix, icon, icon_state, text, maptext, 8 maptext bytes, dir.
        let mut r = super::super::bytes::Reader::new(&body);
        r.u32le().unwrap();
        for _ in 0..2 { r.cstr().unwrap(); }
        r.u32le().unwrap();
        for _ in 0..3 { r.cstr().unwrap(); }
        r.take(8).unwrap();
        assert_eq!(r.u8(), Some(DIR_SOUTH));
        assert_eq!(r.u32le(), Some(0x0440_0000));
    }

    #[test]
    fn appearance_word_carries_overlay_dir_metadata() {
        // The minimal decal reproduction: an explicit `image(..., dir = 4)`
        // becomes an overlay with visible, dir-valid and preserve-explicit-dir.
        let explicit = AppearanceBits { visible: true, dir_valid: true, preserve_dir: true };
        assert_eq!(appearance_word(0, explicit), 0x0002_0204);
        assert_eq!(appearance_word(2 | 32, explicit), 0x0442_0204);
        // A runtime dir write has 0x200 but not 0x20000; stripping clears 0x200.
        let runtime = AppearanceBits { visible: true, dir_valid: true, preserve_dir: false };
        assert_eq!(appearance_word(0, runtime), 0x0000_0204);
        assert_eq!(appearance_word(0, AppearanceBits { dir_valid: false, ..runtime }), 0x4);
        // A default mutable-appearance overlay has no low bits.
        assert_eq!(appearance_word(0, AppearanceBits::default()), 0);
    }

    #[test]
    fn unnamed_atom_keeps_empty_name_and_initial() {
        // TG's /atom/movable/screen sets name = "". A captured dd.exe 516.1667
        // record for an unnamed map obj with icon_state 'blank' carries both an
        // empty name and an empty text: no class-path or icon-state fallback.
        assert!(name_initial("").is_empty());
        // Named atoms keep their own initial.
        assert_eq!(name_initial("Box"), "B");
        assert_eq!(name_initial("click_catcher"), "c");
    }

    /// A filter object for `filter_slots`: numbers and RGBA colour words by name.
    #[derive(Default)]
    struct MockFilter {
        nums: HashMap<&'static str, f32>,
        colours: HashMap<&'static str, u32>,
        icon_width: f32,
    }

    impl FilterParams for MockFilter {
        fn num(&self, name: &str) -> Option<f32> { self.nums.get(name).copied() }
        fn colour(&self, name: &str, alpha: Option<f32>) -> Option<u32> {
            let c = *self.colours.get(name)?;
            Some(match alpha {
                Some(a) => (c & 0x00ff_ffff) | ((a as u32) << 24),
                None => c,
            })
        }
        fn matrix(&self) -> [f32; 20] { IDENTITY_COLOR_MATRIX }
        fn icon(&self, default: u32) -> u32 { default }
        fn render_source(&self) -> String { String::new() }
        fn transform(&self) -> Option<[f32; 6]> { None }
        fn half_icon_width(&self) -> f32 { self.icon_width * 0.5 }
    }

    fn slots(kind: u8, nums: &[(&'static str, f32)]) -> FilterRecord {
        let p = MockFilter { nums: nums.iter().copied().collect(), icon_width: 32.0, ..Default::default() };
        filter_slots(kind, 1, 0, &p).unwrap()
    }

    #[test]
    fn filter_alpha_overrides_the_colour_alpha_slot() {
        let p = MockFilter {
            nums: [("alpha", 110.0)].into_iter().collect(),
            colours: [("color", 0xff00_00ff)].into_iter().collect(),
            icon_width: 32.0,
        };
        let r = filter_slots(2, 1, 0, &p).unwrap();
        assert_eq!(r.color_2, Some(u32::from_le_bytes([0xff, 0, 0, 110])));
    }

    #[test]
    fn animated_filter_endpoints_keep_slots_removed_before_publication() {
        crate::runtime::with_test_vm(|vm| {
            let owner = vm.heap().alloc(4, &[]);
            // At send time the owner has no filters and neither filter id
            // names a live heap object. The two captured slots remain ordered.
            let blur = Val { tag: 6, data: vm.alloc_name("blur") };
            let size = vm.alloc_name("size");
            let tag = vm.alloc_name("__filter_tag");
            let slot = |tag_value, value| vec![
                (vm.type_field, blur), (size, Val::num(value)), (tag, Val::num(tag_value)),
            ].into();
            let from = [(500, slot(1.0, 1.0)), (501, slot(2.0, 2.0))];
            let to = [(500, slot(1.0, 4.0)), (501, slot(2.0, 2.0))];
            let owner_fields = vm.fields_of(owner);
            let plan = AppearanceFieldPlan::new(vm);
            let prepared = vm.engine.jobs.with_frozen_world(vm.world.shared(), |world, _| {
                plan.prepare(world, owner, Some(&owner_fields))
            });
            for (snapshot, first_size) in [(&from, 1.0), (&to, 4.0)] {
                let source = RecordedAppearance { vm, object: owner, fields: &owner_fields, filters: snapshot };
                let source = PreparedAppearanceSource { source: &source, object: owner, fields: prepared.as_ref() };
                let records = filters_any(&source, &[], owner).unwrap();
                let mut expected = vec![slots(1, &[("size", first_size)]), slots(1, &[("size", 2.0)])];
                expected[1].flags = 2;
                assert_eq!(records, expected);
            }
            assert_eq!(filters_any(vm, &[], owner), None);
        });
    }

    #[test]
    fn filter_records_send_every_slot_of_the_type() {
        // drop_shadow with nothing given: the engine defaults, colour #00000080.
        let r = slots(3, &[]);
        assert_eq!((r.num_1, r.num_4, r.num_8, r.num_10), (Some(0.0), Some(1.0), Some(-1.0), Some(0.0)));
        assert_eq!(r.color_2, Some(u32::from_le_bytes([0, 0, 0, 0x80])));
        assert_eq!((r.flags_20, r.num_40, r.matrix_400), (None, None, None));
        // A later `F.x = 3` is what the object holds, so it is what is sent.
        assert_eq!(slots(3, &[("x", 3.0)]).num_4, Some(3.0));
        // radial_blur and angular_blur differ only in the size default.
        assert_eq!(slots(10, &[]).num_1, Some(1.0));
        assert_eq!(slots(11, &[]).num_1, Some(0.01));
        // ripple's `radius` travels in the offset slot.
        assert_eq!(slots(6, &[("radius", 4.0)]).num_10, Some(4.0));
        // rays: size defaults to half the world icon width.
        let p = MockFilter { icon_width: 64.0, ..Default::default() };
        let rays = filter_slots(12, 1, 0, &p).unwrap();
        assert_eq!((rays.num_1, rays.flags_20, rays.num_40, rays.num_800), (Some(32.0), Some(3), Some(20.0), Some(0.5)));
        assert_eq!(rays.matrix_400, Some(Some(IDENTITY_COLOR_MATRIX)));
    }

    #[test]
    fn bloom_alpha_is_the_threshold_colours_top_byte() {
        let mut p = MockFilter::default();
        p.colours.insert("threshold", u32::from_le_bytes([0xff, 0x80, 0, 0xff]));
        p.nums.insert("alpha", 100.0);
        let r = filter_slots(14, 1, 0, &p).unwrap();
        assert_eq!(r.color_2, Some(u32::from_le_bytes([0xff, 0x80, 0, 100])));
        assert_eq!((r.num_1, r.num_10, r.num_4), (Some(0.0), Some(0.0), None));
    }

    #[test]
    fn filter_record_carries_tag_and_name_id() {
        let rec = filter_slots(1, 3, 0x1234, &MockFilter::default()).unwrap();
        let mut w = super::super::bytes::Writer::new();
        rec.write(&mut w);
        let b = w.into_vec();
        // type, tag byte, name string id, mask (size only), size.
        assert_eq!(&b[..7], &[1, 3, 0x34, 0x12, 0, 0, 0x01]);
        assert_eq!(&b[7..], &1.0f32.to_le_bytes());
        assert!(filter_slots(15, 1, 0, &MockFilter::default()).is_none());
    }

    #[test]
    fn live_overlays_intern_each_value_once() {
        let mut world = capture_defaults();
        let body = |state: &str| appearance(&AppearanceParams {
            template: template(0x09, DIR_SOUTH),
            name: "o",
            icon: 0xffff,
            icon_state: state,
            dir: DIR_SOUTH,
            ..Default::default()
        })
        .unwrap();
        let mut sink = LiveOverlays::new(&mut world);
        assert_eq!(sink.known(7), None);
        let a = sink.intern(7, body("a"), 1.0, true);
        assert_eq!(sink.known(7), Some((a, 1.0)));
        // A second value with the same body shares the id.
        assert_eq!(sink.intern(8, body("a"), 2.0, true), a);
        let b = sink.intern(9, body("b"), 1.0, true);
        // A body that missed an icon ordinal goes out but is not remembered.
        let c = sink.intern(10, body("c"), 1.0, false);
        assert_eq!(sink.known(10), Some((c, 1.0)), "known to this build");
        assert!(!sink.world.layered_appids.contains_key(&10), "but not kept");
        assert_ne!(a, b);
        assert!(sink.recycled.is_empty());
        // An atom that actually holds the shared member keeps both weak hints.
        let (held, _, _) = world.intern_appearance(body("a"));
        assert_eq!(held, a);
        world.finish_overlay_publication();
        assert_eq!(world.layered_appids.len(), 2);
        world.release_appearance(a);
        assert!(world.appearance_body(a).is_none());
        assert!(world.layered_appids.is_empty());
    }

    #[test]
    fn depth_resize_keeps_existing_level_allocations_untouched() {
        let plane = 255 * 255;
        let mut world = WireWorld {
            width: 255,
            height: 255,
            depth: 1,
            view_w: 15,
            view_h: 15,
            turf_ids: vec![vec![7; plane]].into(),
            turf_appids: vec![vec![11; plane]].into(),
            turf_area_index: vec![vec![2; plane]].into(),
            area_appids: vec![(2, 50)].into(),
            ..capture_defaults()
        };
        let ids_ptr = world.turf_ids[0].as_ptr();
        let app_ptr = world.turf_appids[0].as_ptr();
        let area_ptr = world.turf_area_index[0].as_ptr();

        for d in 2..=4u16 {
            assert!(world.resize_grid(255, 255, d));
            assert_eq!(world.turf_ids[0].as_ptr(), ids_ptr);
            assert_eq!(world.turf_appids[0].as_ptr(), app_ptr);
            assert_eq!(world.turf_area_index[0].as_ptr(), area_ptr);
        }
        assert_eq!(world.area_appids.first(), Some(&(0, 1)));
        // Newly added levels start uniform (no per-cell heap allocation).
        for z in 1..4usize {
            assert!(world.turf_ids[z].is_empty());
            assert!(world.turf_appids[z].is_empty());
            assert!(world.turf_area_index[z].is_empty());
            assert_eq!(world.turf_appid(0, 0, z as u16), 0);
            assert_eq!(world.area_index(254, 254, z as u16), 0);
        }
        // Writing a zero value keeps a uniform level unallocated.
        let z3_cell = 3 * plane + 10;
        world.set_turf_appid(z3_cell, 0);
        assert!(world.turf_appids[3].is_empty());
        // Writing a non-zero cell materializes only that level.
        let z2_cell = 2 * plane + 512;
        world.set_turf_id(z2_cell, 0x8020_0005);
        world.set_turf_appid(z2_cell, 77);
        world.set_turf_area_index(z2_cell, 2);
        assert_eq!(world.turf_ids[2].len(), plane);
        assert_eq!(world.turf_id_at_cell(z2_cell), Some(0x8020_0005));
        assert_eq!(world.turf_id_at_cell(2 * plane), Some(0));
        assert_eq!(world.turf_appids[2].len(), plane);
        assert_eq!(world.turf_appid_at_cell(z2_cell), Some(77));
        assert_eq!(world.turf_appid_at_cell(2 * plane), Some(0));
        assert_eq!(world.turf_area_index[2].len(), plane);
        assert_eq!(world.turf_area_index_at_cell(z2_cell), Some(2));
        assert_eq!(world.turf_area_index_at_cell(2 * plane), Some(0));
        assert!(world.turf_appids[1].is_empty());
        assert!(world.turf_appids[3].is_empty());
        assert_eq!(world.turf_appids[0].as_ptr(), app_ptr);

        // Shrinking depth drops upper levels without touching level 0.
        assert!(world.resize_grid(255, 255, 2));
        assert_eq!(world.turf_ids.len(), 2);
        assert_eq!(world.turf_ids[0].as_ptr(), ids_ptr);
        assert_eq!(world.turf_appids[0].as_ptr(), app_ptr);
        assert_eq!(world.turf_area_index[0].as_ptr(), area_ptr);
        assert_eq!(world.turf_appid(0, 0, 2), 0xffff);
        assert_eq!(world.turf_appid_at_cell(z2_cell), None);
    }

    #[test]
    fn live_world_hub_reads_string_and_clears_on_null() {
        crate::runtime::with_test_vm(|vm| {
            let hub_id = vm.alloc_name("hub");
            assert_eq!(live_world_hub(vm), "");
            let s = vm.alloc_string("Exadv1.spacestation13".into());
            vm.world.dynamic_fields.borrow_mut().insert(hub_id, Val { tag: 0x06, data: s });
            assert_eq!(live_world_hub(vm), "Exadv1.spacestation13");
            let s2 = vm.alloc_string("Runtime.Hub".into());
            vm.world.dynamic_fields.borrow_mut().insert(hub_id, Val { tag: 0x06, data: s2 });
            assert_eq!(live_world_hub(vm), "Runtime.Hub");
            vm.world.dynamic_fields.borrow_mut().insert(hub_id, Val::null());
            assert_eq!(live_world_hub(vm), "");
        });
    }

    #[test]
    fn offscreen_boot_areas_keep_bindings_without_leaking_into_unrelated_grids() {
        use crate::runtime::{TestClassDefault, with_custom_classes_vm};
        with_custom_classes_vm(
            &[("/turf/floor", "/turf"), ("/area/remote", "/area")],
            &[
                ("/turf/floor", "name", TestClassDefault::Text("remote turf")),
                ("/area/remote", "name", TestClassDefault::Text("remote area")),
            ],
            |vm| {
                vm.view_size = (7, 7);
                let _default_area = vm.heap().alloc(vm.world.default_area, &[]);
                let turf_class = vm.class_paths.iter().position(|p| p == "/turf/floor").unwrap() as u32;
                let area_class = vm.class_paths.iter().position(|p| p == "/area/remote").unwrap() as u32;
                let remote_area = vm.heap().alloc(area_class, &[]);
                let remote_turf = vm.heap().alloc(
                    turf_class,
                    &[(vm.world.loc_id_spatial, Val::object(remote_area))],
                );
                {
                    let mut grid = vm.world.grid.borrow_mut();
                    grid.dimensions = (96, 24, 1);
                    grid.turfs = vec![0; 96 * 24];
                    grid.turfs[11 * 96 + 29] = remote_turf;
                }
                let world = from_vm(vm, &[], None);
                let area_index = *world.area_index.get(&remote_area).expect("indexed at boot");
                assert_ne!(area_index, 0);
                assert_eq!(world.turf_area_index_at_cell(11 * 96 + 29), Some(area_index));
                let area_appid = world.area_appids.get(area_index).expect("bound in snapshot");
                let body = world.appearance_body(area_appid).expect("area body stored");
                assert!(body.windows(12).any(|w| w == b"remote area\0"));
                // A viewport away from (29, 11) must not bind the offscreen area.
                let mut bound = HashSet::new();
                let _ = world.turf_grid_body_bound(51, 11, 0, world.viewport(), &mut bound);
                assert!(bound.contains(&0));
                assert!(!bound.contains(&area_index));
            },
        );
    }

    /// What a typed image sends: its type's plane, offsets, text and flags, and the
    /// written value, zero or null included, once one of them is changed.
    #[test]
    fn image_body_sends_type_values_and_written_zeroes() {
        use crate::runtime::{IMAGE_PATH, TestClassDefault::{Num, Text}, Val};
        let cue = "/image/cue";
        let defaults = [
            (cue, "plane", Num(28.0)), (cue, "appearance_flags", Num(10.0)), (cue, "pixel_x", Num(9.0)),
            (cue, "name", Text("cue")), (cue, "icon_state", Text("attack")), (cue, "maptext", Text("typed")),
        ];
        crate::runtime::with_custom_classes_vm(&[(cue, "/image")], &defaults, |vm| {
            let mut world = capture_world();
            let class = vm.class_paths.iter().position(|p| p == cue).unwrap() as u32;
            let mut fields = std::collections::HashMap::from([(vm.type_field, Val { tag: IMAGE_PATH, data: class })]);
            vm.image_defaults(class, &mut fields);
            let image = vm.heap().alloc(class, &fields.into_iter().collect::<Vec<_>>());
            let send = |world: &mut WireWorld| {
                let fields = vm.fields_of(image);
                let recorded = RecordedAppearance { vm, object: image, fields: &fields, filters: &[] };
                let mut sink = LiveOverlays::new(world);
                let live = image_appearance_body(vm, &[], image, 0, &mut sink).expect("live");
                assert_eq!(image_appearance_body(&recorded, &[], image, 0, &mut sink).as_ref(), Some(&live));
                AppearanceRecord::decode(&live, false).unwrap()
            };
            let sent = send(&mut world);
            assert_eq!((sent.vars.plane, sent.vars.pixel, sent.word >> 21), (28, [9, 0, 0, 0], 10));
            assert_eq!((sent.name.as_slice(), sent.icon_state.as_str(), sent.maptext.as_str()), (&b"cue"[..], "attack", "typed"));
            for name in ["plane", "pixel_x", "appearance_flags"] { vm.heap().set(image, vm.alloc_name(name), Val::num(0.0)); }
            for name in ["name", "icon_state", "maptext"] { vm.heap().set(image, vm.alloc_name(name), Val::null()); }
            let sent = send(&mut world);
            assert_eq!((sent.vars.plane, sent.vars.pixel, sent.word >> 21), (0, [0; 4], 0));
            assert_eq!((sent.name.as_slice(), sent.icon_state.as_str(), sent.maptext.as_str()), (&b""[..], "", ""));
        });
    }

    #[test]
    fn image_appearance_serializes_overlays_underlays_and_pointers() {
        crate::runtime::with_test_vm(|vm| {
            let mut world = capture_world();
            let frame = vm.standalone_frame(crate::runtime::WORLD, 0);
            let image_class = vm.class_paths.iter().position(|p| p == "/image").unwrap() as u32;
            let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
            let icon_id = vm.alloc_name("icon");
            let state_id = vm.alloc_name("icon_state");
            let plane_id = vm.alloc_name("plane");
            let layer_id = vm.alloc_name("layer");
            let overlays_id = vm.alloc_name("overlays");
            let underlays_id = vm.alloc_name("underlays");
            let ptr_id = vm.alloc_name("mouse_over_pointer");

            let resource = vm.icon_store.cache_resource("aerial.png".into(), vec![1, 2, 3]);
            vm.icon_store.set_client_ordinal(resource.data, 777);

            let leaf = vm.heap().alloc(obj_class, &[
                (state_id, Val { tag: 6, data: vm.alloc_string("basalt".into()) }),
                (plane_id, Val::num(-32767.0)),
            ]);
            let leaf_app = vm.read_appearance(&frame, Val::object(leaf));
            let nested_list = vm.lists().create(vec![leaf_app], false);
            let group = vm.heap().alloc(obj_class, &[
                (icon_id, resource),
                (plane_id, Val::num(-32767.0)),
                (overlays_id, Val { tag: 0x28, data: nested_list }),
            ]);
            let group_app = vm.read_appearance(&frame, Val::object(group));
            let under = vm.heap().alloc(obj_class, &[
                (state_id, Val { tag: 6, data: vm.alloc_string("under".into()) }),
                (plane_id, Val::num(-32767.0)),
            ]);
            let under_app = vm.read_appearance(&frame, Val::object(under));

            let img_ov = vm.lists().create(vec![group_app], false);
            let img_ul = vm.lists().create(vec![under_app], false);
            let image = vm.heap().alloc(image_class, &[
                (vm.type_field, Val { tag: 0x3f, data: image_class }),
                (plane_id, Val::num(-19.0)),
                (layer_id, Val::num(10.11)),
                (overlays_id, Val { tag: 0x28, data: img_ov }),
                (underlays_id, Val { tag: 0x28, data: img_ul }),
                (ptr_id, Val::num(2.0)),
            ]);

            let fields = vm.fields_of(image);
            let recorded = RecordedAppearance { vm, object: image, fields: &fields, filters: &[] };
            let mut sink = LiveOverlays::new(&mut world);
            let body = image_appearance_body(&recorded, &[], image, 0, &mut sink).expect("body");
            drop(sink);
            let (parent_id, parent_body, _) = world.intern_appearance(body);
            world.finish_overlay_publication();

            let parent = AppearanceRecord::decode(&parent_body, false).expect("decode parent");
            assert_eq!(parent.pointers, [Pointer::Number(2), Pointer::Number(0), Pointer::Number(1)]);
            let drop_ptr_id = vm.alloc_name("mouse_drop_pointer");
            vm.heap().set(image, drop_ptr_id, Val::num(0.0));
            let cleared_fields = vm.fields_of(image);
            let cleared_rec = RecordedAppearance { vm, object: image, fields: &cleared_fields, filters: &[] };
            let mut cleared_sink = LiveOverlays::new(&mut world);
            let cleared_body = image_appearance_body(&cleared_rec, &[], image, 0, &mut cleared_sink).expect("cleared");
            drop(cleared_sink);
            let cleared = AppearanceRecord::decode(&cleared_body, false).expect("decode cleared");
            assert_eq!(cleared.pointers, [Pointer::Number(2), Pointer::Number(0), Pointer::Number(0)]);
            world.finish_overlay_publication();
            assert_eq!(parent.overlays.len(), 1);
            assert_eq!(parent.underlays.len(), 1);
            let ov_id = parent.overlays[0];
            let ul_id = parent.underlays[0];
            let ov = AppearanceRecord::decode(world.appearance_body(ov_id).expect("overlay stored"), false).unwrap();
            assert_eq!(ov.icon, 777);
            assert_eq!(ov.overlays.len(), 1);
            let leaf_id = ov.overlays[0];
            let decoded_leaf = AppearanceRecord::decode(world.appearance_body(leaf_id).expect("nested stored"), false).unwrap();
            assert_eq!(decoded_leaf.icon_state, "basalt");
            let decoded_ul = AppearanceRecord::decode(world.appearance_body(ul_id).expect("underlay stored"), false).unwrap();
            assert_eq!(decoded_ul.icon_state, "under");

            // Releasing the image appearance drops its children cleanly after publication.
            world.release_appearance(parent_id);
            world.finish_overlay_publication();
            assert!(world.appearance_body(parent_id).is_none());
            assert!(world.appearance_body(ov_id).is_none());
            assert!(world.appearance_body(leaf_id).is_none());
            assert!(world.appearance_body(ul_id).is_none());
        });
    }

    #[test]
    fn overscan_margin_and_asymmetric_bounds_match_stock_rules() {
        // Growth, 1-tile hysteresis, and >=2-tile shrink per side.
        let m = overscan_margin(BASE_MARGIN, 32, 32, 0, 1, 0, 0);
        assert_eq!(m, [2, 2, 3, 2]);
        assert_eq!(overscan_margin(m, 32, 32, 0, 0, 0, 0), [2, 2, 3, 2]);
        let m = overscan_margin(m, 32, 32, 0, 64, 0, 0);
        assert_eq!(m, [2, 2, 4, 2]);
        assert_eq!(overscan_margin(m, 32, 32, 0, 32, 0, 0), [2, 2, 4, 2]);
        assert_eq!(overscan_margin(m, 32, 32, 0, 0, 0, 0), [2, 2, 2, 2]);

        // Shake sequence from probe_item17 Visit 2:
        let m = overscan_margin(BASE_MARGIN, 32, 32, 0, 16, -16, 0);
        assert_eq!(m, [2, 3, 3, 2]);
        let m = overscan_margin(m, 32, 32, 0, 32, 0, 32);
        assert_eq!(m, [2, 3, 3, 3]);
        let m = overscan_margin(m, 32, 32, -33, 0, 0, 0);
        assert_eq!(m, [4, 3, 3, 3]);
        let m = overscan_margin(m, 32, 32, 0, 64, -64, 0);
        assert_eq!(m, [2, 4, 4, 3]);
        let m = overscan_margin(m, 32, 32, 0, 0, 0, 0);
        assert_eq!(m, [2, 2, 2, 3]);

        // Asymmetric 0x003e words, cache origin, and view origin (80x80, view 19x15, eye 39,39).
        let mut world = capture_world();
        world.resize_grid(80, 80, 1);
        let right4 = Viewport::from_view(19, 15).with_margin([2, 2, 4, 2]);
        let words = |body: Vec<u8>| -> Vec<u16> {
            body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
        };
        assert_eq!(words(world.bounds_body_with(true, right4)),
            vec![80, 80, 33, 27, 25, 19, 19, 15, 2, 2, 4, 2]);
        assert_eq!(world.cache_rect(39, 39, right4), (24, 26, 33, 27));
        assert_eq!(world.view_origin_clamped(39, 39, right4), Some((28, 30)));

        let left4 = Viewport::from_view(19, 15).with_margin([4, 2, 2, 2]);
        assert_eq!(words(world.bounds_body_with(true, left4)),
            vec![80, 80, 33, 27, 25, 19, 19, 15, 4, 2, 2, 2]);
        assert_eq!(world.cache_rect(39, 39, left4), (22, 26, 33, 27));
        assert_eq!(world.view_origin_clamped(39, 39, left4), Some((26, 30)));
    }

    #[test]
    fn image_appearance_dynamic_overlay_from_mutable_appearance() {
        crate::runtime::with_test_vm(|vm| {
            let mut world = capture_world();
            let mut frame = vm.standalone_frame(crate::runtime::WORLD, 0);
            let icon_class = vm.class_paths.iter().position(|p| p == "/icon").unwrap() as u32;
            let ma_class = vm.class_paths.iter().position(|p| p == "/mutable_appearance").unwrap() as u32;
            let tile_bytes = include_bytes!("../../tests/probes_diff/imageoverlays/tile.dmi").to_vec();
            let tile_res = vm.icon_store.cache_resource("tile.dmi".into(), tile_bytes);
            let pix = vm.icon_new(&[tile_res]).unwrap();
            let dyn_id = vm.heap().alloc(icon_class, &[(vm.type_field, Val { tag: 0x20, data: icon_class }), (vm.icon_field, pix)]);
            let dyn_val = Val::object(dyn_id);
            let scaled = vm.scale_icon(pix, 16, 16).unwrap();
            let pix = vm.icon_in_place(pix, scaled);
            let blended = vm.icon_blend(pix, Val { tag: 0x06, data: vm.alloc_string("#88aa44".into()) }, Val::num(2.0), Val::num(1.0), Val::num(1.0)).unwrap();
            let pix = vm.icon_in_place(pix, blended);
            vm.heap().set(dyn_id, vm.icon_field, pix);

            let country_id = vm.heap().alloc(ma_class, &[(vm.type_field, Val { tag: 0x3f, data: ma_class })]);
            vm.world.dir_set.init_image_family(country_id, ma_class);
            frame.set_cache(Val::object(country_id));
            vm.assign(&mut frame, crate::Var::Field(vm.icon_field), dyn_val, 0).unwrap();

            let far_id = vm.heap().alloc(ma_class, &[(vm.type_field, Val { tag: 0x3f, data: ma_class })]);
            vm.world.dir_set.init_image_family(far_id, ma_class);
            let ov_list = vm.lists().create(vec![Val::object(country_id)], false);
            let overlays_id = vm.alloc_name("overlays");
            vm.heap().set(far_id, overlays_id, Val { tag: 0x28, data: ov_list });

            let plain_val = vm.new_image(&frame, &[], Val::null()).unwrap();
            let plain_fields = vm.fields_of(plain_val.data);
            let plain_rec = RecordedAppearance { vm, object: plain_val.data, fields: &plain_fields, filters: &[] };
            let mut plain_sink = LiveOverlays::new(&mut world);
            let plain_body = image_appearance_body(&plain_rec, &[], plain_val.data, 0, &mut plain_sink).expect("plain");
            drop(plain_sink);
            let plain = AppearanceRecord::decode(&plain_body, false).unwrap();
            assert_eq!(plain.pointers, [Pointer::Number(0), Pointer::Number(0), Pointer::Number(1)]);

            let aerial_val = vm.new_image(&frame, &[], Val::null()).unwrap();
            vm.write_appearance(&frame, aerial_val.data, Val::object(far_id));

            let pending = vm.icon_store.take_client_pending();
            assert_eq!(pending.len(), 1);
            for (i, (id, _)) in pending.into_iter().enumerate() {
                vm.icon_store.set_client_ordinal(id, 2 + i as u32);
            }

            let fields = vm.fields_of(aerial_val.data);
            let recorded = RecordedAppearance { vm, object: aerial_val.data, fields: &fields, filters: &[] };
            let mut sink = LiveOverlays::new(&mut world);
            let body = image_appearance_body(&recorded, &[], aerial_val.data, 0, &mut sink).expect("body");
            drop(sink);
            let parent = AppearanceRecord::decode(&body, false).unwrap();
            assert_eq!(parent.pointers, [Pointer::Number(0), Pointer::Number(0), Pointer::Number(0)]);
            assert_eq!(parent.overlays.len(), 1);
            let ov_id = parent.overlays[0];
            let ov = AppearanceRecord::decode(world.appearance_body(ov_id).unwrap(), false).unwrap();
            assert_eq!(ov.icon, 2);
        });
    }
}
