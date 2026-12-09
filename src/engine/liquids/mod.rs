//! Sparse, fixed-point, chunk-parallel native liquid simulation.
//!
//! Each z-level stores liquid state in sparse 16x16 chunks. Dry chunks are not
//! allocated and settled regions leave the active set completely empty. Every
//! simulation step reads a frozen snapshot of the previous step, computes
//! outgoing flows per active cell in parallel, and applies incoming flows per
//! affected destination chunk in canonical order so results are bit-for-bit
//! identical across 1 or N worker threads.

use crate::engine::jobs::frozen::FrozenCx;
use crate::engine::level::Rect;
use crate::engine::world_read::WorldRead;
use crate::runtime::{Val, Vm, WorldState};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

pub(crate) mod bridge;
pub(crate) mod events;
pub(crate) mod looks;
mod settle;
pub(crate) mod step;
#[cfg(test)]
mod tests;

pub(crate) type Registry = OnceCell<RefCell<Liquids>>;

pub(crate) const CHUNK_SIDE: u16 = 16;
pub(crate) const CHUNK_CELLS: usize = (CHUNK_SIDE as usize) * (CHUNK_SIDE as usize);
pub(crate) const MAX_AMOUNT: u32 = 16_000_000;
pub(crate) const MAX_KINDS: usize = 255;
pub(crate) const MAX_BANDS: usize = 7;

// Tile flag bits (match liquids-api.md).
#[cfg(test)]
pub(crate) const TILE_NONE: u8 = 0;
pub(crate) const TILE_SOLID: u8 = 1 << 0;
pub(crate) const TILE_OPEN_BELOW: u8 = 1 << 1;
pub(crate) const TILE_SEA: u8 = 1 << 2;
pub(crate) const TILE_NO_OVERLAY: u8 = 1 << 3;
pub(crate) const TILE_FLAG_MASK: u8 = 0x0F;

// Internal StaticChunk override presence bits.
const OVERRIDE_HAS_FLAGS: u8 = 1 << 7;
const OVERRIDE_HAS_ELEV: u8 = 1 << 6;

// Directional edge block bits (match BYOND NORTH/SOUTH/EAST/WEST/UP/DOWN).
pub(crate) const DIR_NORTH: u8 = 1;
pub(crate) const DIR_SOUTH: u8 = 2;
pub(crate) const DIR_EAST: u8 = 4;
pub(crate) const DIR_WEST: u8 = 8;
pub(crate) const DIR_UP: u8 = 16;
pub(crate) const DIR_DOWN: u8 = 32;
pub(crate) const DIR_CARDINALS: u8 = DIR_NORTH | DIR_SOUTH | DIR_EAST | DIR_WEST;
pub(crate) const DIR_ALL: u8 = DIR_CARDINALS | DIR_UP | DIR_DOWN;

pub(crate) const CARDINAL_BITS: [u8; 4] = [DIR_NORTH, DIR_SOUTH, DIR_EAST, DIR_WEST];
pub(crate) const CARDINAL_OPP_BITS: [u8; 4] = [DIR_SOUTH, DIR_NORTH, DIR_WEST, DIR_EAST];
pub(crate) const CARDINAL_DELTAS: [(i32, i32); 4] = [(0, 1), (0, -1), (1, 0), (-1, 0)];

pub(crate) type ChunkCoord = (u16, u16);

#[inline]
pub(crate) fn chunk_of(x: u16, y: u16) -> (ChunkCoord, usize) {
    debug_assert!(x >= 1 && y >= 1);
    let x0 = x - 1;
    let y0 = y - 1;
    let cx = x0 / CHUNK_SIDE;
    let cy = y0 / CHUNK_SIDE;
    let idx = usize::from(y0 % CHUNK_SIDE) * usize::from(CHUNK_SIDE) + usize::from(x0 % CHUNK_SIDE);
    ((cx, cy), idx)
}

#[inline]
pub(crate) fn cell_xy((cx, cy): ChunkCoord, idx: usize) -> (u16, u16) {
    let lx = (idx % usize::from(CHUNK_SIDE)) as u16;
    let ly = (idx / usize::from(CHUNK_SIDE)) as u16;
    (cx * CHUNK_SIDE + lx + 1, cy * CHUNK_SIDE + ly + 1)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Mask(pub [u64; 4]);

impl Mask {
    pub(crate) const EMPTY: Self = Self([0; 4]);
    pub(crate) const FULL: Self = Self([u64::MAX; 4]);
    const COL0: u64 = 0x0001_0001_0001_0001;
    const COL15: u64 = 0x8000_8000_8000_8000;

    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        self.0 == [0; 4]
    }

    #[inline]
    pub(crate) fn is_full(self) -> bool {
        self.0 == [u64::MAX; 4]
    }

    #[inline]
    pub(crate) fn count(self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    #[inline]
    pub(crate) fn get(self, idx: usize) -> bool {
        (self.0[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    #[inline]
    pub(crate) fn set(&mut self, idx: usize, on: bool) -> bool {
        let word = &mut self.0[idx / 64];
        let bit = 1u64 << (idx % 64);
        let prev = *word;
        if on {
            *word |= bit;
        } else {
            *word &= !bit;
        }
        prev != *word
    }

    #[inline]
    pub(crate) fn union(&mut self, other: Self) {
        for (dst, src) in self.0.iter_mut().zip(other.0) {
            *dst |= src;
        }
    }

    #[inline]
    pub(crate) fn subtract(&mut self, other: Self) {
        for (dst, src) in self.0.iter_mut().zip(other.0) {
            *dst &= !src;
        }
    }

    /// 4-neighbor dilation within this chunk plus edge spillovers to N, S, E, W neighbor chunks.
    pub(crate) fn dilate4(self) -> (Self, Self, Self, Self, Self) {
        let w = self.0;
        let mut inside = [0u64; 4];
        for i in 0..4 {
            let east = (w[i] & !Self::COL15) << 1;
            let west = (w[i] & !Self::COL0) >> 1;
            let north = (w[i] << 16) | if i > 0 { w[i - 1] >> 48 } else { 0 };
            let south = (w[i] >> 16) | if i < 3 { w[i + 1] << 48 } else { 0 };
            inside[i] = east | west | north | south;
        }
        let spill_n = Self([w[3] >> 48, 0, 0, 0]);
        let spill_s = Self([0, 0, 0, w[0] << 48]);
        let spill_e = Self([
            (w[0] & Self::COL15) >> 15,
            (w[1] & Self::COL15) >> 15,
            (w[2] & Self::COL15) >> 15,
            (w[3] & Self::COL15) >> 15,
        ]);
        let spill_w = Self([
            (w[0] & Self::COL0) << 15,
            (w[1] & Self::COL0) << 15,
            (w[2] & Self::COL0) << 15,
            (w[3] & Self::COL0) << 15,
        ]);
        (Self(inside), spill_n, spill_s, spill_e, spill_w)
    }

    pub(crate) fn indices(self) -> impl Iterator<Item = usize> {
        self.0.into_iter().enumerate().flat_map(|(i, mut bits)| {
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let shift = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(i * 64 + shift)
            })
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LiquidKind {
    pub id: u8,
    pub name: String,
    pub bands: [u32; MAX_BANDS],
    pub band_count: u8,
    pub flow_rate: u16,
    pub fall_rate: u32,
    pub spread_min: u32,
    pub full_amount: u32,
}

impl LiquidKind {
    pub(crate) fn new(id: u8, name: String) -> Self {
        let mut bands = [0u32; MAX_BANDS];
        bands[0] = 10;
        bands[1] = 250;
        bands[2] = 600;
        bands[3] = 1000;
        Self {
            id,
            name,
            bands,
            band_count: 4,
            flow_rate: 800,
            fall_rate: 1000,
            spread_min: 4,
            full_amount: 1000,
        }
    }

    #[inline]
    pub(crate) fn band_of(&self, amount: u32) -> u8 {
        if amount == 0 {
            return 0;
        }
        let mut band = 0u8;
        for i in 0..usize::from(self.band_count) {
            if amount >= self.bands[i] {
                band = (i as u8) + 1;
            } else {
                break;
            }
        }
        band
    }
}

#[derive(Clone)]
pub(crate) struct LiquidChunk {
    pub kind: [u8; CHUNK_CELLS],
    pub amount: [u32; CHUNK_CELLS],
    pub band: [u8; CHUNK_CELLS],
    pub non_empty: u16,
}

impl Default for LiquidChunk {
    fn default() -> Self {
        Self {
            kind: [0; CHUNK_CELLS],
            amount: [0; CHUNK_CELLS],
            band: [0; CHUNK_CELLS],
            non_empty: 0,
        }
    }
}

impl LiquidChunk {
    pub(crate) fn set_cell(&mut self, idx: usize, kind: u8, amount: u32, band: u8) {
        let was_wet = self.amount[idx] > 0;
        let is_wet = amount > 0 && kind > 0;
        if is_wet {
            self.kind[idx] = kind;
            self.amount[idx] = amount;
            self.band[idx] = band;
            if !was_wet {
                self.non_empty += 1;
            }
        } else {
            self.kind[idx] = 0;
            self.amount[idx] = 0;
            self.band[idx] = 0;
            if was_wet {
                self.non_empty -= 1;
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct StaticChunk {
    pub block_mask: [u8; CHUNK_CELLS],
    pub override_flags: [u8; CHUNK_CELLS],
    pub elevation: [i16; CHUNK_CELLS],
    pub sea_mask: Mask,
    pub non_default: u16,
}

impl Default for StaticChunk {
    fn default() -> Self {
        Self {
            block_mask: [0; CHUNK_CELLS],
            override_flags: [0; CHUNK_CELLS],
            elevation: [0; CHUNK_CELLS],
            sea_mask: Mask::EMPTY,
            non_default: 0,
        }
    }
}

impl StaticChunk {
    #[inline]
    fn cell_is_default(&self, idx: usize) -> bool {
        self.block_mask[idx] == 0 && self.override_flags[idx] == 0 && self.elevation[idx] == 0
    }

    fn update_count(&mut self, was_default: bool, idx: usize) {
        let now_default = self.cell_is_default(idx);
        if was_default && !now_default {
            self.non_default += 1;
        } else if !was_default && now_default {
            self.non_default -= 1;
        }
    }

    pub(crate) fn set_block(&mut self, idx: usize, mask: u8) -> u8 {
        let was_default = self.cell_is_default(idx);
        let old = self.block_mask[idx];
        self.block_mask[idx] = mask & DIR_ALL;
        self.update_count(was_default, idx);
        old
    }

    pub(crate) fn set_override(&mut self, idx: usize, flags: Option<u8>, elevation: Option<i16>) {
        let was_default = self.cell_is_default(idx);
        match flags {
            Some(f) => {
                let f = f & TILE_FLAG_MASK;
                let keep_elev = self.override_flags[idx] & OVERRIDE_HAS_ELEV;
                self.override_flags[idx] = OVERRIDE_HAS_FLAGS | keep_elev | f;
                self.sea_mask.set(idx, (f & TILE_SEA) != 0);
            }
            None => {
                if elevation.is_none() {
                    self.override_flags[idx] = 0;
                    self.elevation[idx] = 0;
                } else {
                    self.override_flags[idx] &= OVERRIDE_HAS_ELEV;
                }
                self.sea_mask.set(idx, false);
            }
        }
        if let Some(e) = elevation {
            self.override_flags[idx] |= OVERRIDE_HAS_ELEV;
            self.elevation[idx] = e;
        }
        self.update_count(was_default, idx);
    }

    pub(crate) fn clear_turf_override(&mut self, idx: usize) {
        let was_default = self.cell_is_default(idx);
        self.override_flags[idx] = 0;
        self.elevation[idx] = 0;
        self.sea_mask.set(idx, false);
        self.update_count(was_default, idx);
    }

    #[inline]
    pub(crate) fn resolve(&self, idx: usize, class_flags: u8, class_elev: i16) -> (u8, i16, u8) {
        let ov = self.override_flags[idx];
        let flags = if (ov & OVERRIDE_HAS_FLAGS) != 0 {
            ov & TILE_FLAG_MASK
        } else {
            class_flags
        };
        let elev = if (ov & OVERRIDE_HAS_ELEV) != 0 {
            self.elevation[idx]
        } else {
            class_elev
        };
        (flags, elev, self.block_mask[idx])
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct SeaConfig {
    pub kind: u8,
    pub height: i32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct StackLinks {
    pub below: u16,
    pub above: u16,
    pub plane_offset: Option<u16>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct SourceSpec {
    pub kind: u8,
    pub rate: u32,
    pub max_height: Option<i32>,
}

#[derive(Default, Clone)]
pub(crate) struct LevelLiquids {
    pub chunks: BTreeMap<ChunkCoord, LiquidChunk>,
    pub statics: BTreeMap<ChunkCoord, StaticChunk>,
    pub active: BTreeMap<ChunkCoord, Mask>,
    pub sea: Option<SeaConfig>,
    pub stack: StackLinks,
    pub sources: BTreeMap<(u16, u16), SourceSpec>,
    pub sinks: BTreeMap<(u16, u16), u32>,
    pub watched: BTreeMap<ChunkCoord, Mask>,
    /// Cached per-chunk sea bits derived from turf classes (when any sea class is registered).
    pub class_sea_cache: Option<BTreeMap<ChunkCoord, Mask>>,
}

impl LevelLiquids {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
            && self.statics.is_empty()
            && self.active.is_empty()
            && self.sea.is_none()
            && self.stack == StackLinks::default()
            && self.sources.is_empty()
            && self.sinks.is_empty()
            && self.watched.is_empty()
    }

    pub(crate) fn is_watched(&self, x: u16, y: u16) -> bool {
        let (cc, idx) = chunk_of(x, y);
        self.watched.get(&cc).is_some_and(|m| m.get(idx))
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        self.chunks.len() * (std::mem::size_of::<LiquidChunk>() + 32)
            + self.statics.len() * (std::mem::size_of::<StaticChunk>() + 32)
            + self.active.len() * (std::mem::size_of::<Mask>() + 32)
            + self.watched.len() * (std::mem::size_of::<Mask>() + 32)
            + self.sources.len() * 32
            + self.sinks.len() * 24
            + self
                .class_sea_cache
                .as_ref()
                .map_or(0, |m| m.len() * (std::mem::size_of::<Mask>() + 32))
    }

    pub(crate) fn mark_active(&mut self, x: u16, y: u16) {
        let (cc, idx) = chunk_of(x, y);
        self.active.entry(cc).or_default().set(idx, true);
    }

    pub(crate) fn get_cell(&self, x: u16, y: u16) -> (u8, u32, u8) {
        let (cc, idx) = chunk_of(x, y);
        match self.chunks.get(&cc) {
            Some(c) => (c.kind[idx], c.amount[idx], c.band[idx]),
            None => (0, 0, 0),
        }
    }

    pub(crate) fn set_cell(&mut self, x: u16, y: u16, kind: u8, amount: u32, band: u8) {
        let (cc, idx) = chunk_of(x, y);
        if amount > 0 && kind > 0 {
            self.chunks.entry(cc).or_default().set_cell(idx, kind, amount, band);
        } else if let Some(chunk) = self.chunks.get_mut(&cc) {
            chunk.set_cell(idx, 0, 0, 0);
            if chunk.non_empty == 0 {
                self.chunks.remove(&cc);
            }
        }
    }

    pub(crate) fn wet_tiles(&self) -> usize {
        self.chunks.values().map(|c| usize::from(c.non_empty)).sum()
    }

    pub(crate) fn active_tiles(&self) -> usize {
        self.active.values().map(|m| m.count()).sum()
    }

    #[cfg(test)]
    pub(crate) fn total_volume(&self) -> u64 {
        self.chunks
            .values()
            .flat_map(|c| c.amount.iter())
            .map(|&a| u64::from(a))
            .sum()
    }
}

/// Precomputed `(flags, elevation)` per turf class id with inheritance resolution.
#[derive(Default, Clone)]
pub(crate) struct ClassTable {
    declared: HashMap<u32, (u8, i16)>,
    resolved: Vec<(u8, i16)>,
    has_sea: bool,
}

impl ClassTable {
    pub(crate) fn register(&mut self, class_id: u32, flags: u8, elevation: i16, parents: &[u32]) {
        self.declared.insert(class_id, (flags & TILE_FLAG_MASK, elevation));
        self.rebuild(parents);
    }

    pub(crate) fn rebuild(&mut self, parents: &[u32]) {
        let n = parents.len();
        self.resolved.clear();
        self.resolved.resize(n, (0, 0));
        self.has_sea = false;
        for id in 0..n {
            let mut cur = id as u32;
            let mut hops = 0usize;
            while hops <= n {
                if let Some(&val) = self.declared.get(&cur) {
                    self.resolved[id] = val;
                    if (val.0 & TILE_SEA) != 0 {
                        self.has_sea = true;
                    }
                    break;
                }
                let parent = parents.get(cur as usize).copied().unwrap_or(u32::MAX);
                if parent == u32::MAX || parent == cur || (parent as usize) >= n {
                    break;
                }
                cur = parent;
                hops += 1;
            }
        }
    }

    #[inline]
    pub(crate) fn get(&self, class_id: u32) -> (u8, i16) {
        self.resolved.get(class_id as usize).copied().unwrap_or((0, 0))
    }

    #[inline]
    pub(crate) fn has_sea_classes(&self) -> bool {
        self.has_sea
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Config {
    pub enabled: bool,
    pub step_interval: u32,
    pub max_events: usize,
    pub max_events_per_tick: usize,
    pub mix_events: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            step_interval: 1,
            max_events: 4096,
            max_events_per_tick: 1024,
            mix_events: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MixNotice {
    pub x: u16,
    pub y: u16,
    pub z: u16,
    pub winner: u8,
    pub other: u8,
    pub total: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BandNotice {
    pub x: u16,
    pub y: u16,
    pub z: u16,
    pub old_kind: u8,
    pub old_band: u8,
    pub new_kind: u8,
    pub new_band: u8,
    pub amount: u32,
}

pub(crate) struct Liquids {
    pub dimensions: (u16, u16, u16),
    pub config: Config,
    pub kinds: Vec<LiquidKind>,
    pub kind_by_name: HashMap<String, u8>,
    pub classes: Arc<ClassTable>,
    pub watch_classes: Arc<events::WatchClasses>,
    pub looks: looks::LookStore,
    pub levels: BTreeMap<u16, LevelLiquids>,
    pub events: events::EventQueue,
    pub visual_dirty_cells: Vec<(u16, u16, u16)>,
    pub visual_dirty_sea_levels: Vec<u16>,
    pub visual_updates_last_tick: usize,
    pub tick_counter: u32,
    pub total_steps: u64,
    pub last_step_worker_ms: f32,
    pub last_step_game_ms: f32,
}

impl Liquids {
    pub(crate) fn new(dimensions: (u16, u16, u16)) -> Self {
        Self {
            dimensions,
            config: Config::default(),
            kinds: Vec::new(),
            kind_by_name: HashMap::new(),
            classes: Arc::new(ClassTable::default()),
            watch_classes: Arc::new(events::WatchClasses::default()),
            looks: looks::LookStore::default(),
            levels: BTreeMap::new(),
            events: events::EventQueue::default(),
            visual_dirty_cells: Vec::new(),
            visual_dirty_sea_levels: Vec::new(),
            visual_updates_last_tick: 0,
            tick_counter: 0,
            total_steps: 0,
            last_step_worker_ms: 0.0,
            last_step_game_ms: 0.0,
        }
    }

    pub(crate) fn register_kind(&mut self, mut kind: LiquidKind) -> Result<u8, String> {
        if let Some(&id) = self.kind_by_name.get(&kind.name) {
            kind.id = id;
            self.kinds[(id - 1) as usize] = kind;
            return Ok(id);
        }
        if self.kinds.len() >= MAX_KINDS {
            return Err("maximum number of liquid kinds reached (255)".into());
        }
        let id = (self.kinds.len() + 1) as u8;
        kind.id = id;
        self.kind_by_name.insert(kind.name.clone(), id);
        self.kinds.push(kind);
        Ok(id)
    }

    #[inline]
    pub(crate) fn kind(&self, id: u8) -> Option<&LiquidKind> {
        id.checked_sub(1).and_then(|i| self.kinds.get(i as usize))
    }

    #[inline]
    pub(crate) fn kind_id(&self, name: &str) -> Option<u8> {
        self.kind_by_name.get(name).copied()
    }

    #[inline]
    pub(crate) fn in_bounds(&self, x: u16, y: u16, z: u16) -> bool {
        x >= 1 && y >= 1 && z >= 1 && x <= self.dimensions.0 && y <= self.dimensions.1 && z <= self.dimensions.2
    }

    pub(crate) fn wake_neighborhood(&mut self, x: u16, y: u16, z: u16) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let (w, h, _) = self.dimensions;
        let (below, above) = self
            .levels
            .get(&z)
            .map(|l| (l.stack.below, l.stack.above))
            .unwrap_or((0, 0));
        let level = self.levels.entry(z).or_default();
        level.mark_active(x, y);
        for (dx, dy) in CARDINAL_DELTAS {
            let nx = i32::from(x) + dx;
            let ny = i32::from(y) + dy;
            if nx >= 1 && ny >= 1 && nx <= i32::from(w) && ny <= i32::from(h) {
                level.mark_active(nx as u16, ny as u16);
            }
        }
        if below > 0 && below <= self.dimensions.2 {
            self.levels.entry(below).or_default().mark_active(x, y);
        }
        if above > 0 && above <= self.dimensions.2 {
            self.levels.entry(above).or_default().mark_active(x, y);
        }
    }

    pub(crate) fn set_stack(&mut self, z: u16, below: u16, above: u16, plane_offset: Option<u16>) {
        let level = self.levels.entry(z).or_default();
        let offset_changed = level.stack.plane_offset != plane_offset;
        level.stack = StackLinks {
            below,
            above,
            plane_offset,
        };
        if offset_changed {
            let mut dirty = Vec::new();
            for (&cc, chunk) in &level.chunks {
                for idx in 0..CHUNK_CELLS {
                    if chunk.amount[idx] > 0 {
                        let (x, y) = cell_xy(cc, idx);
                        dirty.push((x, y, z));
                    }
                }
            }
            let has_sea = level.sea.is_some();
            self.visual_dirty_cells.extend(dirty);
            if has_sea && !self.visual_dirty_sea_levels.contains(&z) {
                self.visual_dirty_sea_levels.push(z);
            }
        }
    }

    pub(crate) fn set_block(&mut self, x: u16, y: u16, z: u16, mask: u8) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let (cc, idx) = chunk_of(x, y);
        let mask = mask & DIR_ALL;
        let old = {
            let level = self.levels.entry(z).or_default();
            if mask == 0 && !level.statics.contains_key(&cc) {
                return;
            }
            let chunk = level.statics.entry(cc).or_default();
            let old = chunk.set_block(idx, mask);
            if chunk.non_default == 0 {
                level.statics.remove(&cc);
            }
            old
        };
        // If any direction opened (or closed on a wet cell), wake neighbors.
        if (old & !mask) != 0 || old != mask {
            self.wake_neighborhood(x, y, z);
        }
    }

    pub(crate) fn set_tile(&mut self, x: u16, y: u16, z: u16, flags: Option<u8>, elevation: Option<i16>) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let (cc, idx) = chunk_of(x, y);
        {
            let level = self.levels.entry(z).or_default();
            if flags.is_none() && elevation.is_none() && !level.statics.contains_key(&cc) {
                return;
            }
            let chunk = level.statics.entry(cc).or_default();
            chunk.set_override(idx, flags, elevation);
            if chunk.non_default == 0 {
                level.statics.remove(&cc);
            }
        }
        self.visual_dirty_cells.push((x, y, z));
        self.wake_neighborhood(x, y, z);
    }

    pub(crate) fn set_region(&mut self, z: u16, x: u16, y: u16, w: u16, h: u16, flags: Option<u8>, elevation: Option<i16>) {
        if z < 1 || z > self.dimensions.2 || w == 0 || h == 0 {
            return;
        }
        let x1 = x.saturating_add(w - 1).min(self.dimensions.0);
        let y1 = y.saturating_add(h - 1).min(self.dimensions.1);
        if x < 1 || y < 1 || x > x1 || y > y1 {
            return;
        }
        let level = self.levels.entry(z).or_default();
        let cx0 = (x - 1) / CHUNK_SIDE;
        let cy0 = (y - 1) / CHUNK_SIDE;
        let cx1 = (x1 - 1) / CHUNK_SIDE;
        let cy1 = (y1 - 1) / CHUNK_SIDE;
        for cy in cy0..=cy1 {
            let row_lo = y.max(cy * CHUNK_SIDE + 1);
            let row_hi = y1.min((cy + 1) * CHUNK_SIDE);
            for cx in cx0..=cx1 {
                let col_lo = x.max(cx * CHUNK_SIDE + 1);
                let col_hi = x1.min((cx + 1) * CHUNK_SIDE);
                let cc = (cx, cy);
                if flags.is_none() && elevation.is_none() && !level.statics.contains_key(&cc) {
                    continue;
                }
                let chunk = level.statics.entry(cc).or_default();
                for py in row_lo..=row_hi {
                    let ly = usize::from((py - 1) % CHUNK_SIDE);
                    for px in col_lo..=col_hi {
                        let lx = usize::from((px - 1) % CHUNK_SIDE);
                        chunk.set_override(ly * usize::from(CHUNK_SIDE) + lx, flags, elevation);
                    }
                }
                if chunk.non_default == 0 {
                    level.statics.remove(&cc);
                }
            }
        }
        let has_sea = self.levels.get(&z).is_some_and(|l| l.sea.is_some());
        if has_sea && !self.visual_dirty_sea_levels.contains(&z) {
            self.visual_dirty_sea_levels.push(z);
        }
    }

    /// Direct mutation: add `amount` of `kind_id` to `(x, y, z)`.
    /// Returns `(added, band_change, mix_notice)`.
    pub(crate) fn add_liquid(
        &mut self,
        x: u16,
        y: u16,
        z: u16,
        kind_id: u8,
        amount: u32,
        tile_flags: u8,
    ) -> (u32, Option<BandNotice>, Option<MixNotice>) {
        if amount == 0 || !self.in_bounds(x, y, z) || (tile_flags & (TILE_SOLID | TILE_SEA)) != 0 {
            return (0, None, None);
        }
        let Some(k) = self.kind(kind_id).cloned() else {
            return (0, None, None);
        };
        let (old_kind, old_amt, old_band) = self
            .levels
            .get(&z)
            .map_or((0, 0, 0), |l| l.get_cell(x, y));
        let room = MAX_AMOUNT.saturating_sub(old_amt);
        let added = amount.min(room);
        if added == 0 {
            return (0, None, None);
        }
        let total = old_amt + added;
        let (new_kind, mix) = if old_amt == 0 || old_kind == kind_id {
            (kind_id, None)
        } else {
            let (winner, other) = if old_amt > added || (old_amt == added && old_kind < kind_id) {
                (old_kind, kind_id)
            } else {
                (kind_id, old_kind)
            };
            (
                winner,
                Some(MixNotice {
                    x,
                    y,
                    z,
                    winner,
                    other,
                    total,
                }),
            )
        };
        let new_band = self
            .kind(new_kind)
            .map_or_else(|| k.band_of(total), |nk| nk.band_of(total));
        self.levels
            .entry(z)
            .or_default()
            .set_cell(x, y, new_kind, total, new_band);
        self.wake_neighborhood(x, y, z);
        let band_notice = ((old_kind, old_band) != (new_kind, new_band)).then_some(BandNotice {
            x,
            y,
            z,
            old_kind,
            old_band,
            new_kind,
            new_band,
            amount: total,
        });
        (added, band_notice, mix)
    }

    /// Direct mutation: remove up to `amount` (optionally filtered by `only_kind`) from `(x, y, z)`.
    pub(crate) fn remove_liquid(
        &mut self,
        x: u16,
        y: u16,
        z: u16,
        amount: u32,
        only_kind: Option<u8>,
    ) -> (u32, Option<BandNotice>) {
        if amount == 0 || !self.in_bounds(x, y, z) {
            return (0, None);
        }
        let Some(level) = self.levels.get_mut(&z) else {
            return (0, None);
        };
        let (old_kind, old_amt, old_band) = level.get_cell(x, y);
        if old_amt == 0 || only_kind.is_some_and(|req| req != old_kind) {
            return (0, None);
        }
        let removed = amount.min(old_amt);
        let new_amt = old_amt - removed;
        let new_kind = if new_amt > 0 { old_kind } else { 0 };
        let new_band = if new_amt > 0 {
            self.kind(new_kind).map_or(0, |k| k.band_of(new_amt))
        } else {
            0
        };
        let level = self.levels.get_mut(&z).unwrap();
        level.set_cell(x, y, new_kind, new_amt, new_band);
        self.wake_neighborhood(x, y, z);
        let band_notice = ((old_kind, old_band) != (new_kind, new_band)).then_some(BandNotice {
            x,
            y,
            z,
            old_kind,
            old_band,
            new_kind,
            new_band,
            amount: new_amt,
        });
        (removed, band_notice)
    }

    pub(crate) fn has_active_work(&self) -> bool {
        self.config.enabled
            && self
                .levels
                .values()
                .any(|l| !l.active.is_empty() || !l.sources.is_empty() || !l.sinks.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn total_volume(&self) -> u64 {
        self.levels.values().map(LevelLiquids::total_volume).sum()
    }

    pub(crate) fn total_wet_tiles(&self) -> usize {
        self.levels.values().map(LevelLiquids::wet_tiles).sum()
    }

    pub(crate) fn total_active_tiles(&self) -> usize {
        self.levels.values().map(LevelLiquids::active_tiles).sum()
    }

    pub(crate) fn total_wet_chunks(&self) -> usize {
        self.levels.values().map(|l| l.chunks.len()).sum()
    }

    pub(crate) fn total_active_chunks(&self) -> usize {
        self.levels.values().map(|l| l.active.len()).sum()
    }

    pub(crate) fn memory_bytes(&self) -> usize {
        self.levels.values().map(LevelLiquids::approx_bytes).sum::<usize>()
            + self.events.len() * 48
            + self.visual_dirty_cells.capacity() * 6
    }

    pub(crate) fn set_source(
        &mut self,
        x: u16,
        y: u16,
        z: u16,
        kind: Option<u8>,
        rate: u32,
        max_height: Option<i32>,
    ) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let level = self.levels.entry(z).or_default();
        match (kind, rate) {
            (Some(k), r) if k > 0 && r > 0 => {
                level.sources.insert(
                    (x, y),
                    SourceSpec {
                        kind: k,
                        rate: r,
                        max_height,
                    },
                );
                level.mark_active(x, y);
            }
            _ => {
                level.sources.remove(&(x, y));
            }
        }
    }

    pub(crate) fn set_sink(&mut self, x: u16, y: u16, z: u16, rate: u32) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let level = self.levels.entry(z).or_default();
        if rate > 0 {
            level.sinks.insert((x, y), rate);
            level.mark_active(x, y);
        } else {
            level.sinks.remove(&(x, y));
        }
    }

    pub(crate) fn watch_tile(&mut self, x: u16, y: u16, z: u16, enabled: bool) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let (cc, idx) = chunk_of(x, y);
        let level = self.levels.entry(z).or_default();
        if enabled {
            level.watched.entry(cc).or_default().set(idx, true);
        } else if let Some(m) = level.watched.get_mut(&cc) {
            m.set(idx, false);
            if m.is_empty() {
                level.watched.remove(&cc);
            }
        }
    }

    pub(crate) fn watch_region(&mut self, z: u16, x: u16, y: u16, w: u16, h: u16, enabled: bool) {
        if z < 1 || z > self.dimensions.2 || w == 0 || h == 0 {
            return;
        }
        let x1 = x.saturating_add(w - 1).min(self.dimensions.0);
        let y1 = y.saturating_add(h - 1).min(self.dimensions.1);
        if x < 1 || y < 1 || x > x1 || y > y1 {
            return;
        }
        let level = self.levels.entry(z).or_default();
        let cx0 = (x - 1) / CHUNK_SIDE;
        let cy0 = (y - 1) / CHUNK_SIDE;
        let cx1 = (x1 - 1) / CHUNK_SIDE;
        let cy1 = (y1 - 1) / CHUNK_SIDE;
        for cy in cy0..=cy1 {
            let row_lo = y.max(cy * CHUNK_SIDE + 1);
            let row_hi = y1.min((cy + 1) * CHUNK_SIDE);
            for cx in cx0..=cx1 {
                let col_lo = x.max(cx * CHUNK_SIDE + 1);
                let col_hi = x1.min((cx + 1) * CHUNK_SIDE);
                let cc = (cx, cy);
                let full_chunk = col_lo == cx * CHUNK_SIDE + 1
                    && col_hi == (cx + 1) * CHUNK_SIDE
                    && row_lo == cy * CHUNK_SIDE + 1
                    && row_hi == (cy + 1) * CHUNK_SIDE;
                if full_chunk {
                    if enabled {
                        level.watched.insert(cc, Mask::FULL);
                    } else {
                        level.watched.remove(&cc);
                    }
                    continue;
                }
                if !enabled && !level.watched.contains_key(&cc) {
                    continue;
                }
                let mask = level.watched.entry(cc).or_default();
                for py in row_lo..=row_hi {
                    let ly = usize::from((py - 1) % CHUNK_SIDE);
                    for px in col_lo..=col_hi {
                        let lx = usize::from((px - 1) % CHUNK_SIDE);
                        mask.set(ly * usize::from(CHUNK_SIDE) + lx, enabled);
                    }
                }
                if mask.is_empty() {
                    level.watched.remove(&cc);
                }
            }
        }
    }

    /// Set or clear the sea boundary on level `z` and wake ONLY the non-sea shore fringe.
    /// Returns the number of fringe cells woken.
    pub(crate) fn set_sea(
        &mut self,
        z: u16,
        kind: Option<u8>,
        height: i32,
        lookup: &dyn step::StaticLookup,
    ) -> usize {
        if z < 1 || z > self.dimensions.2 {
            return 0;
        }
        let new_sea = kind.filter(|&k| k > 0).map(|k| SeaConfig { kind: k, height });
        let old_sea = self.levels.get(&z).and_then(|l| l.sea);
        if old_sea == new_sea {
            return 0;
        }

        // Check watched sea tiles for band changes before updating.
        let mut watched_sea_events = Vec::new();
        if let Some(level) = self.levels.get(&z)
            && !level.watched.is_empty()
        {
            for (&cc, &wmask) in &level.watched {
                for idx in wmask.indices() {
                    let (x, y) = cell_xy(cc, idx);
                    if x > self.dimensions.0 || y > self.dimensions.1 {
                        continue;
                    }
                    let (cf, ce) = lookup.class_props(x, y, z);
                    let (flags, elev, _) = level
                        .statics
                        .get(&cc)
                        .map_or((cf, ce, 0), |sc| sc.resolve(idx, cf, ce));
                    if (flags & TILE_SEA) == 0 || (flags & TILE_SOLID) != 0 {
                        continue;
                    }
                    let eval = |cfg: Option<SeaConfig>| -> (u8, u8, u32) {
                        let Some(s) = cfg else { return (0, 0, 0) };
                        let depth = (i64::from(s.height) - i64::from(elev)).clamp(0, i64::from(MAX_AMOUNT)) as u32;
                        if depth == 0 {
                            (0, 0, 0)
                        } else {
                            let b = self.kind(s.kind).map_or(0, |k| k.band_of(depth));
                            (s.kind, b, depth)
                        }
                    };
                    let (ok, ob, _) = eval(old_sea);
                    let (nk, nb, namt) = eval(new_sea);
                    if (ok, ob) != (nk, nb) {
                        watched_sea_events.push(BandNotice {
                            x,
                            y,
                            z,
                            old_kind: ok,
                            old_band: ob,
                            new_kind: nk,
                            new_band: nb,
                            amount: namt,
                        });
                    }
                }
            }
        }
        for ev in watched_sea_events {
            self.events.push_band(ev, self.config.max_events);
        }

        self.levels.entry(z).or_default().sea = new_sea;
        if !self.visual_dirty_sea_levels.contains(&z) {
            self.visual_dirty_sea_levels.push(z);
        }
        self.wake_sea_fringe(z, lookup)
    }

    /// Wake ONLY non-sea, non-solid tiles immediately adjacent to sea tiles on level `z`.
    /// Completely full interior ocean chunks are skipped in O(1).
    pub(crate) fn wake_sea_fringe(&mut self, z: u16, lookup: &dyn step::StaticLookup) -> usize {
        let (w, h, _) = self.dimensions;
        let max_cx = w.saturating_sub(1) / CHUNK_SIDE;
        let max_cy = h.saturating_sub(1) / CHUNK_SIDE;
        let Some(level) = self.levels.get_mut(&z) else {
            return 0;
        };

        // Build fast lookup of sea mask per chunk (union of explicit static sea_mask and class_sea_cache).
        let sea_of = |statics: &BTreeMap<ChunkCoord, StaticChunk>,
                      cache: Option<&BTreeMap<ChunkCoord, Mask>>,
                      cc: ChunkCoord|
         -> Mask {
            let mut m = statics.get(&cc).map_or(Mask::EMPTY, |s| s.sea_mask);
            if let Some(cm) = cache.and_then(|c| c.get(&cc)) {
                m.union(*cm);
            }
            m
        };

        let mut sea_chunks: Vec<(ChunkCoord, Mask)> = Vec::new();
        for (&cc, sc) in &level.statics {
            if !sc.sea_mask.is_empty() {
                let mut m = sc.sea_mask;
                if let Some(cm) = level.class_sea_cache.as_ref().and_then(|c| c.get(&cc)) {
                    m.union(*cm);
                }
                sea_chunks.push((cc, m));
            }
        }
        if let Some(cache) = &level.class_sea_cache {
            for (&cc, &cm) in cache {
                if !cm.is_empty()
                    && !level
                        .statics
                        .get(&cc)
                        .is_some_and(|s| !s.sea_mask.is_empty())
                {
                    sea_chunks.push((cc, cm));
                }
            }
        }

        if sea_chunks.is_empty() {
            return 0;
        }

        let mut fringe: BTreeMap<ChunkCoord, Mask> = BTreeMap::new();
        for (cc, m) in sea_chunks {
            let (cx, cy) = cc;
            // O(1) interior ocean chunk skip: if this chunk and all 4 neighbor chunks are 100% sea,
            // it has zero fringe tiles.
            if m.is_full() {
                let full_n = cy == max_cy
                    || sea_of(&level.statics, level.class_sea_cache.as_ref(), (cx, cy + 1)).is_full();
                let full_s = cy == 0
                    || sea_of(&level.statics, level.class_sea_cache.as_ref(), (cx, cy - 1)).is_full();
                let full_e = cx == max_cx
                    || sea_of(&level.statics, level.class_sea_cache.as_ref(), (cx + 1, cy)).is_full();
                let full_w = cx == 0
                    || sea_of(&level.statics, level.class_sea_cache.as_ref(), (cx - 1, cy)).is_full();
                if full_n && full_s && full_e && full_w {
                    continue;
                }
            }
            let (mut inside, mut sn, mut ss, mut se, mut sw) = m.dilate4();
            inside.subtract(m);
            if !inside.is_empty() {
                fringe.entry(cc).or_default().union(inside);
            }
            if !sn.is_empty() && cy < max_cy {
                let ncc = (cx, cy + 1);
                sn.subtract(sea_of(&level.statics, level.class_sea_cache.as_ref(), ncc));
                if !sn.is_empty() {
                    fringe.entry(ncc).or_default().union(sn);
                }
            }
            if !ss.is_empty() && cy > 0 {
                let scc = (cx, cy - 1);
                ss.subtract(sea_of(&level.statics, level.class_sea_cache.as_ref(), scc));
                if !ss.is_empty() {
                    fringe.entry(scc).or_default().union(ss);
                }
            }
            if !se.is_empty() && cx < max_cx {
                let ecc = (cx + 1, cy);
                se.subtract(sea_of(&level.statics, level.class_sea_cache.as_ref(), ecc));
                if !se.is_empty() {
                    fringe.entry(ecc).or_default().union(se);
                }
            }
            if !sw.is_empty() && cx > 0 {
                let wcc = (cx - 1, cy);
                sw.subtract(sea_of(&level.statics, level.class_sea_cache.as_ref(), wcc));
                if !sw.is_empty() {
                    fringe.entry(wcc).or_default().union(sw);
                }
            }
        }

        // Clip out-of-bounds and solid tiles so cliff walls around oceans never wake.
        let mut woken = 0usize;
        for (cc, mask) in fringe {
            let mut filtered = Mask::EMPTY;
            let sc = level.statics.get(&cc);
            for idx in mask.indices() {
                let (x, y) = cell_xy(cc, idx);
                if x > w || y > h {
                    continue;
                }
                let (cf, _) = lookup.class_props(x, y, z);
                let flags = sc.map_or(cf, |s| s.resolve(idx, cf, 0).0);
                if (flags & (TILE_SOLID | TILE_SEA)) == 0 {
                    filtered.set(idx, true);
                }
            }
            if !filtered.is_empty() {
                woken += filtered.count();
                level.active.entry(cc).or_default().union(filtered);
            }
        }
        woken
    }

    /// Read effective liquid state `(kind_id, amount, band, surface_height)` at `(x, y, z)`,
    /// handling both simulated tiles and `SEA` boundary tiles.
    pub(crate) fn get_effective(
        &self,
        x: u16,
        y: u16,
        z: u16,
        class_flags: u8,
        class_elev: i16,
    ) -> Option<(u8, u32, u8, i32)> {
        if !self.in_bounds(x, y, z) {
            return None;
        }
        let level = self.levels.get(&z)?;
        let (cc, idx) = chunk_of(x, y);
        let (flags, elev, _) = level
            .statics
            .get(&cc)
            .map_or((class_flags, class_elev, 0), |sc| sc.resolve(idx, class_flags, class_elev));
        if (flags & TILE_SOLID) != 0 {
            return None;
        }
        if (flags & TILE_SEA) != 0 {
            let sea = level.sea?;
            let depth = (i64::from(sea.height) - i64::from(elev)).clamp(0, i64::from(MAX_AMOUNT)) as u32;
            if depth == 0 {
                return None;
            }
            let band = self.kind(sea.kind).map_or(0, |k| k.band_of(depth));
            return Some((sea.kind, depth, band, sea.height));
        }
        let (k, amt, band) = level.get_cell(x, y);
        if amt == 0 || k == 0 {
            return None;
        }
        Some((k, amt, band, i32::from(elev) + amt as i32))
    }

    /// Clear liquid amounts, sources, and sinks in a rectangle in O(chunks).
    pub(crate) fn clear_region(&mut self, z: u16, x: u16, y: u16, w: u16, h: u16) {
        if z < 1 || z > self.dimensions.2 || w == 0 || h == 0 {
            return;
        }
        let x1 = x.saturating_add(w - 1).min(self.dimensions.0);
        let y1 = y.saturating_add(h - 1).min(self.dimensions.1);
        if x < 1 || y < 1 || x > x1 || y > y1 {
            return;
        }
        self.events.clear_rect(z, x, y, x1 - x + 1, y1 - y + 1);
        let Some(level) = self.levels.get_mut(&z) else {
            return;
        };
        level
            .sources
            .retain(|&(sx, sy), _| !(sx >= x && sx <= x1 && sy >= y && sy <= y1));
        level
            .sinks
            .retain(|&(sx, sy), _| !(sx >= x && sx <= x1 && sy >= y && sy <= y1));

        let cx0 = (x - 1) / CHUNK_SIDE;
        let cy0 = (y - 1) / CHUNK_SIDE;
        let cx1 = (x1 - 1) / CHUNK_SIDE;
        let cy1 = (y1 - 1) / CHUNK_SIDE;
        for cy in cy0..=cy1 {
            let row_lo = y.max(cy * CHUNK_SIDE + 1);
            let row_hi = y1.min((cy + 1) * CHUNK_SIDE);
            for cx in cx0..=cx1 {
                let col_lo = x.max(cx * CHUNK_SIDE + 1);
                let col_hi = x1.min((cx + 1) * CHUNK_SIDE);
                let cc = (cx, cy);
                let full_chunk = col_lo == cx * CHUNK_SIDE + 1
                    && col_hi == (cx + 1) * CHUNK_SIDE
                    && row_lo == cy * CHUNK_SIDE + 1
                    && row_hi == (cy + 1) * CHUNK_SIDE;
                if full_chunk {
                    if let Some(old) = level.chunks.remove(&cc) {
                        for idx in 0..CHUNK_CELLS {
                            if old.band[idx] > 0 {
                                let (px, py) = cell_xy(cc, idx);
                                self.visual_dirty_cells.push((px, py, z));
                            }
                        }
                    }
                    level.active.remove(&cc);
                    continue;
                }
                if let Some(chunk) = level.chunks.get_mut(&cc) {
                    for py in row_lo..=row_hi {
                        let ly = usize::from((py - 1) % CHUNK_SIDE);
                        for px in col_lo..=col_hi {
                            let lx = usize::from((px - 1) % CHUNK_SIDE);
                            let idx = ly * usize::from(CHUNK_SIDE) + lx;
                            if chunk.band[idx] > 0 {
                                self.visual_dirty_cells.push((px, py, z));
                            }
                            chunk.set_cell(idx, 0, 0, 0);
                        }
                    }
                    if chunk.non_empty == 0 {
                        level.chunks.remove(&cc);
                    }
                }
                if let Some(amask) = level.active.get_mut(&cc) {
                    for py in row_lo..=row_hi {
                        let ly = usize::from((py - 1) % CHUNK_SIDE);
                        for px in col_lo..=col_hi {
                            let lx = usize::from((px - 1) % CHUNK_SIDE);
                            amask.set(ly * usize::from(CHUNK_SIDE) + lx, false);
                        }
                    }
                    if amask.is_empty() {
                        level.active.remove(&cc);
                    }
                }
            }
        }
    }

    /// Drop an entire z-level's liquid state in O(chunks), severing stack links.
    pub(crate) fn clear_level(&mut self, z: u16) {
        self.levels.remove(&z);
        for level in self.levels.values_mut() {
            if level.stack.below == z {
                level.stack.below = 0;
            }
            if level.stack.above == z {
                level.stack.above = 0;
            }
        }
        self.events.clear_level(z);
        self.visual_dirty_cells.retain(|&(_, _, cz)| cz != z);
        self.visual_dirty_sea_levels.retain(|&cz| cz != z);
    }

    /// Called by `Rect::scrub` during `rd_level_release*` and `rd_level_commit`.
    /// Drops whole levels in O(1)/O(chunks) with zero per-wet-tile loop.
    pub(crate) fn replace_region(
        &mut self,
        z: u16,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        retiring: bool,
    ) {
        let full = x == 1 && y == 1 && w >= self.dimensions.0 && h >= self.dimensions.1;
        if full {
            if retiring {
                self.clear_level(z);
            } else if let Some(level) = self.levels.get_mut(&z) {
                level.chunks.clear();
                level.statics.clear();
                level.active.clear();
                level.sea = None;
                level.sources.clear();
                level.sinks.clear();
                level.watched.clear();
                level.class_sea_cache = None;
                self.events.clear_level(z);
                self.visual_dirty_cells.retain(|&(_, _, cz)| cz != z);
                self.visual_dirty_sea_levels.retain(|&cz| cz != z);
            }
            return;
        }
        // Partial footprint release on a shared z-level: drop interior chunks in O(chunks)
        // and mask off boundary chunks, without recording redundant visual dirties
        // (Rect::notify already sends TilesReplaced for the whole rect).
        let x1 = x.saturating_add(w - 1).min(self.dimensions.0);
        let y1 = y.saturating_add(h - 1).min(self.dimensions.1);
        if x < 1 || y < 1 || x > x1 || y > y1 {
            return;
        }
        self.events.clear_rect(z, x, y, x1 - x + 1, y1 - y + 1);
        self.visual_dirty_cells
            .retain(|&(vx, vy, vz)| !(vz == z && vx >= x && vx <= x1 && vy >= y && vy <= y1));
        let Some(level) = self.levels.get_mut(&z) else {
            return;
        };
        level
            .sources
            .retain(|&(sx, sy), _| !(sx >= x && sx <= x1 && sy >= y && sy <= y1));
        level
            .sinks
            .retain(|&(sx, sy), _| !(sx >= x && sx <= x1 && sy >= y && sy <= y1));
        level.class_sea_cache = None;

        let cx0 = (x - 1) / CHUNK_SIDE;
        let cy0 = (y - 1) / CHUNK_SIDE;
        let cx1 = (x1 - 1) / CHUNK_SIDE;
        let cy1 = (y1 - 1) / CHUNK_SIDE;
        for cy in cy0..=cy1 {
            let row_lo = y.max(cy * CHUNK_SIDE + 1);
            let row_hi = y1.min((cy + 1) * CHUNK_SIDE);
            for cx in cx0..=cx1 {
                let col_lo = x.max(cx * CHUNK_SIDE + 1);
                let col_hi = x1.min((cx + 1) * CHUNK_SIDE);
                let cc = (cx, cy);
                let full_chunk = col_lo == cx * CHUNK_SIDE + 1
                    && col_hi == (cx + 1) * CHUNK_SIDE
                    && row_lo == cy * CHUNK_SIDE + 1
                    && row_hi == (cy + 1) * CHUNK_SIDE;
                if full_chunk {
                    level.chunks.remove(&cc);
                    level.statics.remove(&cc);
                    level.active.remove(&cc);
                    level.watched.remove(&cc);
                    continue;
                }
                if let Some(chunk) = level.chunks.get_mut(&cc) {
                    for py in row_lo..=row_hi {
                        let ly = usize::from((py - 1) % CHUNK_SIDE);
                        for px in col_lo..=col_hi {
                            let lx = usize::from((px - 1) % CHUNK_SIDE);
                            chunk.set_cell(ly * usize::from(CHUNK_SIDE) + lx, 0, 0, 0);
                        }
                    }
                    if chunk.non_empty == 0 {
                        level.chunks.remove(&cc);
                    }
                }
                if let Some(sc) = level.statics.get_mut(&cc) {
                    for py in row_lo..=row_hi {
                        let ly = usize::from((py - 1) % CHUNK_SIDE);
                        for px in col_lo..=col_hi {
                            let lx = usize::from((px - 1) % CHUNK_SIDE);
                            let idx = ly * usize::from(CHUNK_SIDE) + lx;
                            sc.set_block(idx, 0);
                            sc.clear_turf_override(idx);
                        }
                    }
                    if sc.non_default == 0 {
                        level.statics.remove(&cc);
                    }
                }
                for map in [&mut level.active, &mut level.watched] {
                    if let Some(m) = map.get_mut(&cc) {
                        for py in row_lo..=row_hi {
                            let ly = usize::from((py - 1) % CHUNK_SIDE);
                            for px in col_lo..=col_hi {
                                let lx = usize::from((px - 1) % CHUNK_SIDE);
                                m.set(ly * usize::from(CHUNK_SIDE) + lx, false);
                            }
                        }
                        if m.is_empty() {
                            map.remove(&cc);
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn resize(&mut self, w: u16, h: u16, d: u16) {
        let old = std::mem::replace(&mut self.dimensions, (w, h, d));
        if w >= old.0 && h >= old.1 && d >= old.2 {
            return;
        }
        self.levels.retain(|&z, _| z <= d);
        for level in self.levels.values_mut() {
            if level.stack.below > d {
                level.stack.below = 0;
            }
            if level.stack.above > d {
                level.stack.above = 0;
            }
            level.sources.retain(|&(x, y), _| x <= w && y <= h);
            level.sinks.retain(|&(x, y), _| x <= w && y <= h);
            level.class_sea_cache = None;
            let max_cx = w.saturating_sub(1) / CHUNK_SIDE;
            let max_cy = h.saturating_sub(1) / CHUNK_SIDE;
            level.chunks.retain(|&(cx, cy), c| {
                if cx > max_cx || cy > max_cy {
                    return false;
                }
                if (cx + 1) * CHUNK_SIDE > w || (cy + 1) * CHUNK_SIDE > h {
                    for idx in 0..CHUNK_CELLS {
                        let (x, y) = cell_xy((cx, cy), idx);
                        if x > w || y > h {
                            c.set_cell(idx, 0, 0, 0);
                        }
                    }
                }
                c.non_empty > 0
            });
            level.statics.retain(|&(cx, cy), s| {
                if cx > max_cx || cy > max_cy {
                    return false;
                }
                if (cx + 1) * CHUNK_SIDE > w || (cy + 1) * CHUNK_SIDE > h {
                    for idx in 0..CHUNK_CELLS {
                        let (x, y) = cell_xy((cx, cy), idx);
                        if x > w || y > h {
                            s.set_block(idx, 0);
                            s.clear_turf_override(idx);
                        }
                    }
                }
                s.non_default > 0
            });
            for map in [&mut level.active, &mut level.watched] {
                map.retain(|&(cx, cy), m| {
                    if cx > max_cx || cy > max_cy {
                        return false;
                    }
                    if (cx + 1) * CHUNK_SIDE > w || (cy + 1) * CHUNK_SIDE > h {
                        for idx in 0..CHUNK_CELLS {
                            let (x, y) = cell_xy((cx, cy), idx);
                            if x > w || y > h {
                                m.set(idx, false);
                            }
                        }
                    }
                    !m.is_empty()
                });
            }
        }
        self.events.retain_in_bounds(w, h, d);
        self.visual_dirty_cells
            .retain(|&(x, y, z)| z <= d && x <= w && y <= h);
        self.visual_dirty_sea_levels.retain(|&z| z <= d);
    }

    /// Called when DM replaces the turf at `(x, y, z)` (`ChangeTurf` / `new /turf/...`).
    /// Clears turf flag overrides (preserving movable edge blocks) and wakes neighbors
    /// so mining next to a sealed water pocket floods automatically.
    pub(crate) fn turf_replaced(&mut self, x: u16, y: u16, z: u16, new_is_sea_class: bool) {
        if !self.in_bounds(x, y, z) {
            return;
        }
        let (cc, idx) = chunk_of(x, y);
        if let Some(level) = self.levels.get_mut(&z) {
            if let Some(sc) = level.statics.get_mut(&cc) {
                sc.clear_turf_override(idx);
                if sc.non_default == 0 {
                    level.statics.remove(&cc);
                }
            }
            if let Some(cache) = level.class_sea_cache.as_mut() {
                if new_is_sea_class {
                    cache.entry(cc).or_default().set(idx, true);
                } else if let Some(m) = cache.get_mut(&cc) {
                    m.set(idx, false);
                    if m.is_empty() {
                        cache.remove(&cc);
                    }
                }
            }
        }
        self.wake_neighborhood(x, y, z);
    }

    pub(crate) fn should_step_this_tick(&mut self) -> bool {
        if !self.has_active_work() {
            self.last_step_worker_ms = 0.0;
            self.last_step_game_ms = 0.0;
            return false;
        }
        self.tick_counter = self.tick_counter.wrapping_add(1);
        let interval = self.config.step_interval.max(1);
        if self.tick_counter % interval != 0 {
            self.last_step_worker_ms = 0.0;
            self.last_step_game_ms = 0.0;
            return false;
        }
        true
    }

    /// Run one deterministic step inside the tick frozen window across worker threads.
    pub(crate) fn step_frozen(&mut self, read: &WorldRead<'_>, cx: &FrozenCx<'_>) {
        let start = Instant::now();
        let lookup = WorldLookup {
            read,
            classes: Arc::clone(&self.classes),
            watch: Arc::clone(&self.watch_classes),
        };
        let report = step::step_with(self, &lookup, |len, body| {
            let chunk = (len / 16).clamp(1, 8);
            cx.par_for(len, chunk, |_, r, _| body(r));
        });
        let max_ev = self.config.max_events;
        let max_per_tick = self.config.max_events_per_tick;
        self.events.push_step_batch(
            report.band_notices,
            report.mix_notices,
            max_ev,
            max_per_tick,
        );
        self.visual_dirty_cells.extend(report.visual_dirty);
        let ms = start.elapsed().as_secs_f32() * 1000.0;
        self.last_step_worker_ms = ms;
        self.last_step_game_ms = ms;
    }

    pub(crate) fn take_visual_dirty(&mut self) -> (Vec<(u16, u16, u16)>, Vec<u16>) {
        (
            std::mem::take(&mut self.visual_dirty_cells),
            std::mem::take(&mut self.visual_dirty_sea_levels),
        )
    }

    pub(crate) fn has_visual_dirty(&self) -> bool {
        !self.visual_dirty_cells.is_empty() || !self.visual_dirty_sea_levels.is_empty()
    }

    pub(crate) fn reset_tick_timings(&mut self) {
        self.last_step_worker_ms = 0.0;
        self.last_step_game_ms = 0.0;
        self.visual_updates_last_tick = 0;
    }

    pub(crate) fn record_visual_flush(&mut self, refreshed: usize, elapsed_ms: f64) {
        self.visual_updates_last_tick = refreshed;
        self.last_step_game_ms += elapsed_ms as f32;
    }

    /// Collect all non-empty sea chunk masks `((cx, cy), [u64; 4])` on level `z`.
    pub(crate) fn sea_chunk_masks(&self, z: u16) -> Vec<(ChunkCoord, [u64; 4])> {
        let Some(level) = self.levels.get(&z) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for (&cc, sc) in &level.statics {
            let mut m = sc.sea_mask;
            if let Some(cache) = level.class_sea_cache.as_ref()
                && let Some(&cm) = cache.get(&cc)
            {
                // Apply per-tile explicit overrides on top of class sea mask.
                let mut combined = cm;
                for idx in 0..CHUNK_CELLS {
                    let ov = sc.override_flags[idx];
                    if (ov & OVERRIDE_HAS_FLAGS) != 0 {
                        combined.set(idx, (ov & TILE_SEA) != 0);
                    }
                }
                m = combined;
            }
            seen.insert(cc);
            if !m.is_empty() {
                out.push((cc, m.0));
            }
        }
        if let Some(cache) = level.class_sea_cache.as_ref() {
            for (&cc, &cm) in cache {
                if !seen.contains(&cc) && !cm.is_empty() {
                    out.push((cc, cm.0));
                }
            }
        }
        out
    }
}

/// Lock-free `Sync` lookup over a frozen `WorldRead` for worker threads.
pub(crate) struct WorldLookup<'a> {
    read: &'a WorldRead<'a>,
    classes: Arc<ClassTable>,
    watch: Arc<events::WatchClasses>,
}

impl step::StaticLookup for WorldLookup<'_> {
    #[inline]
    fn class_props(&self, x: u16, y: u16, z: u16) -> (u8, i16) {
        self.read
            .turf_at(i32::from(x), i32::from(y), i32::from(z))
            .and_then(|id| self.read.class_of(id))
            .map_or((0, 0), |c| self.classes.get(c))
    }

    #[inline]
    fn has_watched_occupant(&self, x: u16, y: u16, z: u16) -> bool {
        if !self.watch.is_active() {
            return false;
        }
        let Some(turf) = self.read.turf_at(i32::from(x), i32::from(y), i32::from(z)) else {
            return false;
        };
        self.read
            .contents(turf)
            .iter()
            .any(|&m| self.read.class_of(m).is_some_and(|c| self.watch.matches(c)))
    }
}

/// Single-thread VM-side lookup used by `rd_liquid_set_sea`.
pub(crate) struct VmStaticLookup<'a, 'b> {
    pub vm: &'a Vm<'b>,
    pub classes: Arc<ClassTable>,
}

impl step::StaticLookup for VmStaticLookup<'_, '_> {
    #[inline]
    fn class_props(&self, x: u16, y: u16, z: u16) -> (u8, i16) {
        if let Some(tiles) = self.vm.world.tiles.as_deref() {
            let id = crate::engine::tiles::tile_id(x, y, z);
            return tiles
                .class_of(id)
                .map_or((0, 0), |c| self.classes.get(c));
        }
        self.vm
            .turf_at(i32::from(x), i32::from(y), i32::from(z))
            .and_then(|id| self.vm.heap().class_of(id))
            .map_or((0, 0), |c| self.classes.get(c))
    }
}

pub(super) fn vm_has_watched_occupant(
    vm: &Vm<'_>,
    watch: &events::WatchClasses,
    turf_id: u32,
) -> bool {
    if !watch.is_active() {
        return false;
    }
    let contents = vm.world.contents.borrow();
    let heap = vm.heap();
    contents
        .get(turf_id)
        .iter()
        .any(|&m| heap.class_of(m).is_some_and(|c| watch.matches(c)))
}

/// Populate `level.class_sea_cache` once per level when sea turf classes are registered.
pub(super) fn build_class_sea_cache_for_level(vm: &Vm<'_>, liq: &mut Liquids, z: u16) {
    if liq
        .levels
        .get(&z)
        .is_some_and(|l| l.class_sea_cache.is_some())
    {
        return;
    }
    let (w, h, _) = liq.dimensions;
    let mut map: BTreeMap<ChunkCoord, Mask> = BTreeMap::new();
    if let Some(tiles) = vm.world.tiles.as_deref() {
        if tiles.level_may_have(z, |c| (liq.classes.get(c).0 & TILE_SEA) != 0) {
            for y in 1..=h {
                for x in 1..=w {
                    let id = crate::engine::tiles::tile_id(x, y, z);
                    if tiles
                        .class_of(id)
                        .is_some_and(|c| (liq.classes.get(c).0 & TILE_SEA) != 0)
                    {
                        let (cc, idx) = chunk_of(x, y);
                        map.entry(cc).or_default().set(idx, true);
                    }
                }
            }
        }
    } else {
        let heap = vm.heap();
        for y in 1..=h {
            for x in 1..=w {
                if let Some(id) = vm.turf_at(i32::from(x), i32::from(y), i32::from(z))
                    && heap
                        .class_of(id)
                        .is_some_and(|c| (liq.classes.get(c).0 & TILE_SEA) != 0)
                {
                    let (cc, idx) = chunk_of(x, y);
                    map.entry(cc).or_default().set(idx, true);
                }
            }
        }
    }
    liq.levels.entry(z).or_default().class_sea_cache = Some(map);
}

impl WorldState {
    pub(crate) fn liquid_replace_region(&self, rect: Rect, retiring: bool) {
        if let Some(reg) = self.liquids.get() {
            reg.borrow_mut()
                .replace_region(rect.z, rect.x, rect.y, rect.w, rect.h, retiring);
        }
    }

    pub(crate) fn liquid_turf_replaced(&self, id: u32) {
        let Some(reg) = self.liquids.get() else {
            return;
        };
        let Some((x, y, z)) = self.grid.borrow().positions.coords(id) else {
            return;
        };
        let class_id = self
            .tiles
            .as_deref()
            .and_then(|t| t.class_of(id))
            .or_else(|| self.heap().class_of(id));
        let mut liq = reg.borrow_mut();
        let new_is_sea = class_id.is_some_and(|c| (liq.classes.get(c).0 & TILE_SEA) != 0);
        liq.turf_replaced(x as u16, y as u16, z as u16, new_is_sea);
    }

    /// Compact visual cache key for `PendingTiles::looks`, or `0` when this turf
    /// has no engine-rendered liquid overlay. Encodes `(look_epoch, plane_offset, kind_id, band)`
    /// so stacked levels and updated looks never collide in the tile appearance cache.
    pub(crate) fn liquid_visual_key(&self, vm: &Vm<'_>, turf_id: u32) -> u64 {
        let Some(reg) = self.liquids.get() else {
            return 0;
        };
        let Some((x, y, z)) = self.grid.borrow().positions.coords(turf_id) else {
            return 0;
        };
        let (x, y, z) = (x as u16, y as u16, z as u16);
        let (kind_id, band, epoch, explicit_offset) = {
            let liq = reg.borrow();
            let (cf, ce) = vm
                .heap()
                .class_of(turf_id)
                .map_or((0, 0), |c| liq.classes.get(c));
            let (cc, idx) = chunk_of(x, y);
            let (flags, _, _) = liq
                .levels
                .get(&z)
                .and_then(|l| l.statics.get(&cc))
                .map_or((cf, ce, 0), |sc| sc.resolve(idx, cf, ce));
            if (flags & TILE_NO_OVERLAY) != 0 {
                return 0;
            }
            let Some((kind_id, _, band, _)) = liq.get_effective(x, y, z, cf, ce) else {
                return 0;
            };
            if band == 0 || !liq.looks.has_look(kind_id, band) {
                return 0;
            }
            let explicit = liq.levels.get(&z).and_then(|l| l.stack.plane_offset);
            (kind_id, band, liq.looks.epoch(), explicit)
        };
        let offset = explicit_offset
            .unwrap_or_else(|| crate::engine::level::stack::Plane::read(vm, z).map_or(0, |p| p.offset));
        let kind_band = (u64::from(kind_id) << 4) | u64::from(band);
        (u64::from(epoch) << 32) | (u64::from(offset) << 16) | kind_band
    }

    /// Returns the plane-shifted `APPEARANCE` overlay for `turf_id`, or `None` if dry / no look.
    pub(crate) fn liquid_overlay(&self, vm: &Vm<'_>, turf_id: u32) -> Option<Val> {
        let reg = self.liquids.get()?;
        let (x, y, z) = self.grid.borrow().positions.coords(turf_id)?;
        let (x, y, z) = (x as u16, y as u16, z as u16);
        let (kind_id, band, plane_offset) = {
            let liq = reg.borrow();
            let (cf, ce) = vm
                .heap()
                .class_of(turf_id)
                .map_or((0, 0), |c| liq.classes.get(c));
            let (cc, idx) = chunk_of(x, y);
            let (flags, _, _) = liq
                .levels
                .get(&z)
                .and_then(|l| l.statics.get(&cc))
                .map_or((cf, ce, 0), |sc| sc.resolve(idx, cf, ce));
            if (flags & TILE_NO_OVERLAY) != 0 {
                return None;
            }
            let (kind_id, _, band, _) = liq.get_effective(x, y, z, cf, ce)?;
            if band == 0 || !liq.looks.has_look(kind_id, band) {
                return None;
            }
            let explicit_offset = liq.levels.get(&z).and_then(|l| l.stack.plane_offset);
            (kind_id, band, explicit_offset)
        };
        let offset = plane_offset
            .unwrap_or_else(|| crate::engine::level::stack::Plane::read(vm, z).map_or(0, |p| p.offset));
        reg.borrow_mut().looks.overlay_for(vm, kind_id, band, offset)
    }

    pub(crate) fn liquid_is_sea_cell(&self, vm: &Vm<'_>, x: u16, y: u16, z: u16) -> bool {
        let Some(reg) = self.liquids.get() else {
            return false;
        };
        let liq = reg.borrow();
        let (cc, idx) = chunk_of(x, y);
        if let Some(sc) = liq.levels.get(&z).and_then(|l| l.statics.get(&cc)) {
            let ov = sc.override_flags[idx];
            if (ov & OVERRIDE_HAS_FLAGS) != 0 {
                return (ov & TILE_SEA) != 0;
            }
        }
        if !liq.classes.has_sea_classes() {
            return false;
        }
        let class_id = self
            .tiles
            .as_deref()
            .and_then(|t| t.class_of(crate::engine::tiles::tile_id(x, y, z)))
            .or_else(|| {
                vm.turf_at(i32::from(x), i32::from(y), i32::from(z))
                    .and_then(|id| vm.heap().class_of(id))
            });
        class_id.is_some_and(|c| (liq.classes.get(c).0 & TILE_SEA) != 0)
    }
}
