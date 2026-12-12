//! Coordinate handles for mapped turfs. The VM owns the map and every mutation is synchronous.
use crate::engine::level::{LookKey, Rect};
use crate::engine::phase::{PhaseCell, FrozenToken};
use crate::runtime::{
    DELETED_CLASS, Fields, Val,
    refcount::{RefCounts, counted},
};
use std::cell::{Cell as Counter, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use crate::engine::vars::{Bindings, FieldSlot, Member};

mod frozen;
pub(crate) use frozen::{FrozenTiles, TileInfo};

pub(crate) const TILE_BASE: u32 = 0x8000_0000;
pub(crate) const F_DENSE: u8 = 1;
pub(crate) const F_OPAQUE: u8 = 2;
pub(crate) const F_OWN: u8 = 4;
pub(crate) const F_CONTENTS: u8 = 8;
const NONE: u32 = u32::MAX;

pub(crate) fn is_tile(id: u32) -> bool {
    id & TILE_BASE != 0
}

pub(crate) fn tile_id(x: u16, y: u16, z: u16) -> u32 {
    assert!((1..=1024).contains(&x) && (1..=1024).contains(&y) && (1..=2048).contains(&z));
    TILE_BASE | (u32::from(z - 1) << 20) | (u32::from(y - 1) << 10) | u32::from(x - 1)
}

pub(crate) fn tile_xyz(id: u32) -> (u16, u16, u16) {
    (
        ((id & 1023) + 1) as u16,
        (((id >> 10) & 1023) + 1) as u16,
        (((id & !TILE_BASE) >> 20) + 1) as u16,
    )
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct Proto {
    pub class: u32,
    pub area: u32,
}
pub(crate) const EMPTY: Proto = Proto {
    class: DELETED_CLASS,
    area: NONE,
};

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub class: u16,
    pub area: u16,
    pub image: u16,
    pub look: u16,
    pub flags: u8,
}

#[derive(Default)]
struct Palette {
    ids: Vec<u32>,
    indices: HashMap<u32, u16>,
    // The packed interface also supports large worlds that exceed a 16-bit palette.
    overflow: HashMap<u32, u32>,
}

impl Palette {
    fn encode(&mut self, id: u32, value: u32) -> u16 {
        if let Some(&index) = self.indices.get(&value) {
            if !self.overflow.is_empty() {
                self.overflow.remove(&id);
            }
            return index;
        }
        if self.ids.len() >= u16::MAX as usize {
            self.overflow.insert(id, value);
            return u16::MAX;
        }
        let index = self.ids.len() as u16;
        self.ids.push(value);
        self.indices.insert(value, index);
        index
    }
    fn decode(&self, id: u32, index: u16) -> u32 {
        if index == u16::MAX {
            self.overflow[&id]
        } else {
            self.ids[index as usize]
        }
    }
}

pub(crate) fn tile_slot(id: u32) -> (u16, usize) {
    let x = id & 1023;
    let y = (id >> 10) & 1023;
    (
        ((y / 16) * 64 + x / 16) as u16,
        ((y % 16) * 16 + x % 16) as usize,
    )
}

fn slot(id: u32) -> (u16, usize) {
    tile_slot(id)
}

enum Chunk {
    Uniform(Cell),
    Dense(Box<[Cell; 256]>),
}
impl Chunk {
    fn read(&self, i: usize) -> Cell {
        match self {
            Self::Uniform(cell) => *cell,
            Self::Dense(cells) => cells[i],
        }
    }
    fn write(&mut self, i: usize, value: Cell) {
        match self {
            Self::Uniform(old) if *old == value => {}
            Self::Uniform(old) => {
                let mut cells = Box::new([*old; 256]);
                cells[i] = value;
                *self = Self::Dense(cells);
            }
            Self::Dense(cells) => cells[i] = value,
        }
    }
}

// A level has at most 64 x 64 chunks. Index by the two six-bit coordinates;
// allocate a row only when it contains an explicit chunk.
type ChunkRow = [Option<Chunk>; 64];

#[derive(Default)]
struct ChunkRows(Vec<Option<Box<ChunkRow>>>);

impl ChunkRows {
    fn get(&self, key: u16) -> Option<&Chunk> {
        let key = usize::from(key);
        self.0.get(key / 64)?.as_ref()?[key % 64].as_ref()
    }

    fn slot_mut(&mut self, key: u16) -> &mut Option<Chunk> {
        let key = usize::from(key);
        let row = key / 64;
        if self.0.len() <= row {
            self.0.resize_with(row + 1, || None);
        }
        &mut self.0[row].get_or_insert_with(|| Box::new(std::array::from_fn(|_| None)))[key % 64]
    }

    fn compact(&mut self, left: usize, bottom: usize, right: usize, top: usize, uniform: Cell) {
        for entry in self.0.iter_mut().take(top + 1).skip(bottom) {
            let Some(row) = entry else { continue };
            for slot in &mut row[left..=right] {
                if let Some(Chunk::Dense(cells)) = slot {
                    let first = cells[0];
                    if cells[1..].iter().all(|cell| *cell == first) {
                        *slot = Some(Chunk::Uniform(first));
                    }
                }
                if matches!(slot, Some(Chunk::Uniform(cell)) if *cell == uniform) {
                    *slot = None;
                }
            }
            if row.iter().all(Option::is_none) { *entry = None; }
        }
    }

    fn payload_bytes(&self) -> usize {
        self.0.capacity() * size_of::<Option<Box<ChunkRow>>>() + self.0.iter().flatten()
            .map(|row| size_of::<ChunkRow>() + row.iter().flatten().filter(|c| matches!(c, Chunk::Dense(_)))
                .count() * size_of::<[Cell; 256]>()).sum::<usize>()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.iter().flatten().map(|row| row.iter().flatten().count()).sum()
    }
}

// One creation range covers a whole level or a newly exposed strip. Clipping a
// range keeps its original stride, so resizing never changes a retained stamp.
struct BirthRange {
    left: u16,
    bottom: u16,
    right: u16,
    top: u16,
    stride: u16,
    first: u32,
    arrival: u64,
}
impl BirthRange {
    fn offset(&self, x: u16, y: u16) -> Option<u32> {
        if !(self.left..=self.right).contains(&x) || !(self.bottom..=self.top).contains(&y) {
            return None;
        }
        Some(u32::from(y - self.bottom) * u32::from(self.stride) + u32::from(x - self.left))
    }
}

struct Level {
    value_pages: crate::runtime::reclaim::FieldPages,
    looks: Vec<LookKey>,
    uniform: Cell,
    chunks: ChunkRows,
    classes: Palette,
    areas: Palette,
    area_counts: HashMap<u32, u32>,
    first: HashMap<u32, u32>,
    fields: HashMap<u32, Fields>,
    listeners: std::collections::BTreeSet<(u32,u32)>,
    creation: HashMap<u32, u32>,
    births: Vec<BirthRange>,
    // Only tiles reparented after creation need an insertion-order override.
    arrivals: HashMap<u32, u64>,
    movable_counts: HashMap<u32, u32>,
    chunk_movables: HashMap<u16, u32>,
    live_tiles: u32,
    only_native_horizontal_fields: bool,
    custom_adj_tiles: std::collections::HashSet<u32>,
}

impl Level {
    // Reserved payload bytes in level-owned buffers. Hash table control bytes and
    // allocator headers are deliberately excluded from the release receipt.
    fn payload_bytes(&self) -> usize {
        self.reserved_bytes() + self.fields.values().map(Fields::dense_bytes).sum::<usize>()
    }
    fn reserved_bytes(&self) -> usize {
        fn map_bytes<K, V>(map: &HashMap<K, V>) -> usize {
            map.capacity() * size_of::<(K, V)>()
        }
        let palette = |p: &Palette| {
            p.ids.capacity() * size_of::<u32>() + map_bytes(&p.indices) + map_bytes(&p.overflow)
        };
        self.chunks.payload_bytes()
            + self.looks.capacity() * size_of::<LookKey>()
            + palette(&self.classes)
            + palette(&self.areas)
            + map_bytes(&self.area_counts)
            + map_bytes(&self.first)
            + map_bytes(&self.fields)
            + map_bytes(&self.creation)
            + self.births.capacity() * size_of::<BirthRange>()
            + map_bytes(&self.arrivals)
            + map_bytes(&self.movable_counts)
            + map_bytes(&self.chunk_movables)
    }

    fn new(proto: Proto, cells: u32, flags: u8) -> Self {
        let mut classes = Palette::default();
        let mut areas = Palette::default();
        let uniform = Cell {
            class: classes.encode(0, proto.class),
            area: areas.encode(0, proto.area),
            flags,
            ..Cell::default()
        };
        let mut area_counts = HashMap::new();
        if proto.area != NONE && cells > 0 {
            area_counts.insert(proto.area, cells);
        }
        Self {
            uniform,
            value_pages: Default::default(),
            looks: Vec::new(),
            chunks: ChunkRows::default(),
            creation: HashMap::new(),
            births: Vec::new(),
            classes,
            areas,
            area_counts,
            first: HashMap::new(),
            fields: HashMap::new(),
            listeners: Default::default(),
            arrivals: HashMap::new(),
            movable_counts: HashMap::new(),
            chunk_movables: HashMap::new(),
            live_tiles: if proto.class != DELETED_CLASS { cells } else { 0 },
            only_native_horizontal_fields: true,
            custom_adj_tiles: std::collections::HashSet::new(),
        }
    }

    fn reserve_births(&mut self, x: u16, y: u16, right: u16, top: u16, map: &TileMap) {
        if x > right || y > top {
            return;
        }
        let stride = right - x + 1;
        let count = u32::from(stride) * u32::from(top - y + 1);
        let first = map.next_creation.get();
        map.next_creation.set(first.saturating_add(count));
        let arrival = map.sequence.get();
        map.sequence.set(arrival + u64::from(count));
        // Sequential row bands with no intervening allocation describe exactly
        // one birth range. Never merge across a gap in either ordering.
        if let Some(prev) = self.births.last_mut()
            && prev.left == x && prev.right == right && prev.stride == stride && prev.top + 1 == y {
            let old_count = u32::from(prev.top - prev.bottom + 1) * u32::from(stride);
            if prev.first.checked_add(old_count) == Some(first) && prev.arrival + u64::from(old_count) == arrival {
                prev.top = top;
                return;
            }
        }
        self.births.push(BirthRange {
            left: x,
            bottom: y,
            right,
            top,
            stride,
            first,
            arrival,
        });
    }
    fn row(&self, id: u32) -> Option<&Fields> { self.fields.get(&id) }

    fn look_key(&self, cell: Cell, class: impl FnOnce() -> u32) -> Option<LookKey> {
        if let Some(i) = cell.look.checked_sub(1) { return self.looks.get(usize::from(i)).copied(); }
        (cell.image == 0 && cell.flags & F_OWN == 0).then(|| LookKey { class: class(), image: 0, junction: 0, variant: 0 })
    }

    fn cell(&self, id: u32) -> Cell {
        let (chunk, index) = slot(id);
        self.chunks
            .get(chunk)
            .map_or(self.uniform, |chunk| chunk.read(index))
    }
    fn write(&mut self, id: u32, cell: Cell) {
        let (chunk, index) = slot(id);
        self.value_pages.invalidate(usize::from(chunk));
        self.store_cell(chunk, index, cell);
    }

    fn store_cell(&mut self, chunk: u16, index: usize, cell: Cell) {
        if cell != self.uniform || self.chunks.get(chunk).is_some() {
            self.chunks.slot_mut(chunk).get_or_insert(Chunk::Uniform(self.uniform)).write(index, cell);
        }
    }

    /// A newly exposed strip has no live owners. Shrink erased them before hiding
    /// the coordinates. Fill aligned chunks at once and preserve neighbors at its edges.
    fn expose_strip(&mut self, rect: Rect, proto: Proto, flags: u8) {
        let count = u32::from(rect.w) * u32::from(rect.h);
        if proto.class != DELETED_CLASS {
            self.live_tiles += count;
        }
        if proto.area != NONE {
            *self.area_counts.entry(proto.area).or_default() += count;
        }
        // Overflow indices carry a per-coordinate side entry, even for uniform terrain.
        let needs_overflow = |palette: &Palette, value| {
            !palette.overflow.is_empty()
                || (palette.ids.len() >= usize::from(u16::MAX) && !palette.indices.contains_key(&value))
        };
        if needs_overflow(&self.classes, proto.class) || needs_overflow(&self.areas, proto.area) {
            for id in rect.ids() {
                let class = self.classes.encode(id, proto.class);
                let area = self.areas.encode(id, proto.area);
                self.write(id, Cell { class, area, flags, ..Cell::default() });
            }
            return;
        }
        let cell = Cell {
            class: self.classes.encode(0, proto.class),
            area: self.areas.encode(0, proto.area),
            flags,
            ..Cell::default()
        };
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h); // exclusive
        for cy in bottom / 16..top.div_ceil(16) {
            for cx in left / 16..right.div_ceil(16) {
                let key = cy * 64 + cx;
                if cell == self.uniform && self.chunks.get(key).is_none() {
                    continue;
                }
                let x0 = left.saturating_sub(cx * 16);
                let y0 = bottom.saturating_sub(cy * 16);
                let x1 = (right - cx * 16).min(16);
                let y1 = (top - cy * 16).min(16);
                let entry = self.chunks.slot_mut(key);
                if (x0, y0, x1, y1) == (0, 0, 16, 16) {
                    *entry = (cell != self.uniform).then_some(Chunk::Uniform(cell));
                } else {
                    let chunk = entry.get_or_insert(Chunk::Uniform(self.uniform));
                    for y in y0..y1 {
                        for x in x0..x1 {
                            chunk.write(usize::from(y * 16 + x), cell);
                        }
                    }
                }
            }
        }
    }
    /// Replace every cell in `rect` with `proto` without per-tile `change_area`
    /// churn. Aligned 16x16 chunks update `area_counts` in bulk and drop dense
    /// storage immediately (or push it into `dropped_chunks` for off-thread drop).
    fn reset_rect(
        &mut self,
        rect: Rect,
        proto: Proto,
        flags: u8,
        mut dropped_chunks: Option<&mut Vec<Chunk>>,
    ) {
        let needs_overflow = |palette: &Palette, value| {
            !palette.overflow.is_empty()
                || (palette.ids.len() >= usize::from(u16::MAX) && !palette.indices.contains_key(&value))
        };
        if needs_overflow(&self.classes, proto.class) || needs_overflow(&self.areas, proto.area) {
            let is_live = proto.class != DELETED_CLASS;
            for id in rect.ids() {
                let was_live = self.class(id) != DELETED_CLASS;
                if was_live && !is_live {
                    self.live_tiles -= 1;
                } else if !was_live && is_live {
                    self.live_tiles += 1;
                }
                self.change_area(id, proto.area, None);
                let cell = Cell {
                    class: self.classes.encode(id, proto.class),
                    area: self.cell(id).area,
                    flags,
                    ..Cell::default()
                };
                self.write(id, cell);
            }
            return;
        }
        let target = Cell {
            class: self.classes.encode(0, proto.class),
            area: self.areas.encode(0, proto.area),
            flags,
            ..Cell::default()
        };
        let proto_area = target.area;
        let deleted_class_idx = self.classes.indices.get(&DELETED_CLASS).copied();
        let target_is_live = proto.class != DELETED_CLASS;
        let track_live = deleted_class_idx.is_some() || !target_is_live;
        let mut became_live: u32 = 0;
        let mut became_dead: u32 = 0;
        let mut removed_by_idx = vec![0u32; self.areas.ids.len()];
        let mut added_proto: u32 = 0;
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        for cy in bottom / 16..top.div_ceil(16) {
            let y0 = usize::from(bottom.saturating_sub(cy * 16));
            let y1 = usize::from((top - cy * 16).min(16));
            for cx in left / 16..right.div_ceil(16) {
                let x0 = usize::from(left.saturating_sub(cx * 16));
                let x1 = usize::from((right - cx * 16).min(16));
                let key = cy * 64 + cx;
                self.value_pages.invalidate(usize::from(key));
                if (x0, y0, x1, y1) == (0, 0, 16, 16) {
                    if let Some(chunk) = self.chunks.get(key) {
                        match chunk {
                            Chunk::Uniform(c) => {
                                if c.area != proto_area {
                                    removed_by_idx[usize::from(c.area)] += 256;
                                    added_proto += 256;
                                }
                                if track_live && (Some(c.class) != deleted_class_idx) != target_is_live {
                                    if target_is_live {
                                        became_live += 256;
                                    } else {
                                        became_dead += 256;
                                    }
                                }
                            }
                            Chunk::Dense(cells) => {
                                for c in cells.iter() {
                                    if c.area != proto_area {
                                        removed_by_idx[usize::from(c.area)] += 1;
                                        added_proto += 1;
                                    }
                                    if track_live && (Some(c.class) != deleted_class_idx) != target_is_live {
                                        if target_is_live {
                                            became_live += 1;
                                        } else {
                                            became_dead += 1;
                                        }
                                    }
                                }
                            }
                        }
                        let prev = std::mem::replace(
                            self.chunks.slot_mut(key),
                            (target != self.uniform).then_some(Chunk::Uniform(target)),
                        );
                        if let Some(old @ Chunk::Dense(_)) = prev
                            && let Some(out) = dropped_chunks.as_deref_mut()
                        {
                            out.push(old);
                        }
                    } else if target != self.uniform {
                        if self.uniform.area != proto_area {
                            removed_by_idx[usize::from(self.uniform.area)] += 256;
                            added_proto += 256;
                        }
                        if track_live && (Some(self.uniform.class) != deleted_class_idx) != target_is_live {
                            if target_is_live {
                                became_live += 256;
                            } else {
                                became_dead += 256;
                            }
                        }
                        *self.chunks.slot_mut(key) = Some(Chunk::Uniform(target));
                    }
                } else {
                    if self.chunks.get(key).is_none() && target == self.uniform {
                        continue;
                    }
                    let chunk = self
                        .chunks
                        .slot_mut(key)
                        .get_or_insert(Chunk::Uniform(self.uniform));
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let idx = y * 16 + x;
                            let old = chunk.read(idx);
                            if old.area != proto_area {
                                removed_by_idx[usize::from(old.area)] += 1;
                                added_proto += 1;
                            }
                            if track_live && (Some(old.class) != deleted_class_idx) != target_is_live {
                                if target_is_live {
                                    became_live += 1;
                                } else {
                                    became_dead += 1;
                                }
                            }
                            chunk.write(idx, target);
                        }
                    }
                }
            }
        }
        if track_live {
            self.live_tiles = self.live_tiles + became_live - became_dead;
        }
        for (idx, count) in removed_by_idx.into_iter().enumerate() {
            if count == 0 {
                continue;
            }
            let old_area = self.areas.ids[idx];
            if old_area != NONE {
                let entry = self.area_counts.get_mut(&old_area).expect("counted tile area");
                *entry -= count;
                if *entry == 0 {
                    self.area_counts.remove(&old_area);
                }
            }
        }
        if added_proto != 0 && proto.area != NONE {
            *self.area_counts.entry(proto.area).or_default() += added_proto;
        }
    }

    fn area(&self, id: u32) -> u32 {
        self.areas.decode(id, self.cell(id).area)
    }
    fn class(&self, id: u32) -> u32 {
        self.classes.decode(id, self.cell(id).class)
    }
    fn arrival(&self, id: u32) -> Option<u64> {
        self.arrivals.get(&id).copied().or_else(|| {
            let (x, y, _) = tile_xyz(id);
            self.births.iter().rev().find_map(|r| r.offset(x, y).map(|n| r.arrival + u64::from(n)))
        })
    }

    fn change_area(&mut self, id: u32, area: u32, arrival: Option<u64>) {
        let old = self.area(id);
        if old == area {
            return;
        }
        let first = &mut self.first;
        if first.get(&old) == Some(&id) {
            first.remove(&old);
        }
        if let Some(current) = first.get_mut(&area) {
            *current = (*current).min(id);
        }
        if old != NONE {
            let count = self.area_counts.get_mut(&old).expect("counted tile area");
            *count -= 1;
            if *count == 0 {
                self.area_counts.remove(&old);
            }
        }
        self.arrivals.remove(&id);
        if area != NONE {
            *self.area_counts.entry(area).or_default() += 1;
            if let Some(seq) = arrival {
                self.arrivals.insert(id, seq);
            }
        }
        let mut cell = self.cell(id);
        cell.area = self.areas.encode(id, area);
        self.write(id, cell);
    }
}

type Coord = (i32, i32, i32);
type CoordPage = std::cell::OnceCell<Box<[Coord; 256]>>;
type CoordLevel = std::cell::OnceCell<Box<[CoordPage]>>;

#[derive(Clone, PartialEq)]
struct ImageRow {
    version: u8,
    derived: bool,
    class: u32,
    values: Vec<(u32, Val)>,
    aliases: HashMap<u32, u32>,
}

impl ImageRow {
    fn canonical(&self, field: u32) -> u32 { self.aliases.get(&field).copied().unwrap_or(field) }

    fn value(&self, field: u32) -> Option<Val> {
        let field = self.canonical(field);
        self.values.binary_search_by_key(&field, |p| p.0).ok().map(|i| self.values[i].1)
    }
}

pub(crate) struct TileMap {
    pub(crate) vertical: super::level::vertical::Registry,
    pub(crate) see_through: super::level::see_through::Registry,
    pub(crate) certified: super::level::certify::Registry,
    pub(crate) bindings: Rc<Bindings>,
    pub(crate) listener_fields: Vec<u32>,
    pub(crate) adj_fields: Vec<u32>,
    pub(crate) band_watch: Rc<crate::engine::level::bands::Watch>,
    images: PhaseCell<Vec<ImageRow>>,
    has_installed_looks: Counter<bool>,
    borrowed: std::cell::OnceCell<Box<[CoordLevel]>>,
    width: Counter<u16>,
    height: Counter<u16>,
    levels: PhaseCell<Vec<Level>>,
    // Only map shrink needs tombstones. Keep the last stamp per erased coordinate
    // so held values read as deleted and wire fingerprints retain their identity.
    erased: RefCell<HashMap<(u16, u16), Box<[u32; 256]>>>,
    sequence: Counter<u64>,
    counts: Rc<RefCell<RefCounts>>,
    next_creation: Rc<Counter<u32>>,
    pub(crate) type_field: u32,
    density: u32,
    opacity: u32,
    class_flags: Vec<u8>,
}

impl TileMap {
    /// Rows in the tile image palette; ids are `u16`, so 65,535 is the ceiling.
    pub(crate) fn image_rows(&self) -> usize { self.images.borrow().len() }

    pub(crate) fn storage_bytes(&self) -> usize {
        use crate::engine::memory::{map_bytes, vec_bytes};
        let levels = self.levels.borrow();
        let images = self.images.borrow();
        let erased = self.erased.borrow();
        vec_bytes(&levels) + levels.iter().map(Level::payload_bytes).sum::<usize>()
            + vec_bytes(&images) + images.iter().map(|row| vec_bytes(&row.values) + map_bytes(&row.aliases)).sum::<usize>()
            + map_bytes(&erased) + erased.len() * size_of::<[u32; 256]>()
    }

    pub(crate) fn new(
        type_field: u32,
        density: u32,
        opacity: u32,
        class_flags: Vec<u8>,
        counts: Rc<RefCell<RefCounts>>,
        next_creation: Rc<Counter<u32>>,
    ) -> Self {
        Self {
            vertical: Default::default(),
            see_through: Default::default(),
            certified: Default::default(),
            band_watch: Default::default(),
            images: PhaseCell::default(),
            has_installed_looks: Counter::new(false),
            borrowed: Default::default(),
            bindings: Rc::default(),
            listener_fields: Vec::new(),
            adj_fields: Vec::new(),
            width: Counter::new(0),
            height: Counter::new(0),
            levels: PhaseCell::default(),
            erased: RefCell::default(),
            sequence: Counter::new(0),
            counts,
            next_creation,
            type_field,
            density,
            opacity,
            class_flags,
        }
    }

    // Borrowed tuples are required only by old &Coords consumers. Cache immutable
    // geometry by chunk, never membership or liveness, which can change on resize.
    pub(crate) fn borrowed_coords(&self, id: u32) -> Option<&Coord> {
        self.class_of(id)?;
        let (x, y, z) = tile_xyz(id);
        let levels = self
            .borrowed
            .get_or_init(|| (0..2048).map(|_| CoordLevel::new()).collect());
        let pages =
            levels[z as usize - 1].get_or_init(|| (0..4096).map(|_| CoordPage::new()).collect());
        let (chunk, index) = slot(id);
        let cells = pages[chunk as usize].get_or_init(|| {
            let left = i32::from((x - 1) & !15) + 1;
            let bottom = i32::from((y - 1) & !15) + 1;
            Box::new(std::array::from_fn(|i| {
                (left + (i % 16) as i32, bottom + (i / 16) as i32, z.into())
            }))
        });
        Some(&cells[index])
    }
    pub(crate) fn dims(&self) -> (u16, u16, u16) {
        (
            self.width.get(),
            self.height.get(),
            self.levels.borrow().len() as u16,
        )
    }
    pub(crate) fn prepare_value_pages(&self) {
        let (w, h, _) = self.dims();
        if w == 0 || h == 0 { return; }
        let last_key = usize::from(slot(tile_id(w, h, 1)).0);
        for level in self.levels.borrow_mut().iter_mut() { level.value_pages.prepare(last_key + 1); }
    }

    fn flags(&self, class: u32) -> u8 {
        self.class_flags.get(class as usize).copied().unwrap_or(0)
    }
    fn level(&self, id: u32) -> Option<usize> {
        let (x, y, z) = tile_xyz(id);
        (is_tile(id) && x <= self.width.get() && y <= self.height.get())
            .then_some(usize::from(z - 1))
    }
    pub(crate) fn grow_z(&self, new_z: u16, proto: Proto) {
        assert!(new_z <= 2048);
        let cells = u32::from(self.width.get()) * u32::from(self.height.get());
        let mut levels = self.levels.borrow_mut();
        while levels.len() < new_z as usize {
            let mut level = Level::new(proto, cells, self.flags(proto.class));
            level.reserve_births(1, 1, self.width.get(), self.height.get(), self);
            levels.push(level);
        }
        if self.see_through.active() {
            self.see_through.bump();
        }
    }
    // Callers unlink removed cells (and their counted edges and movables) first.
    pub(crate) fn truncate_z(&self, depth: u16) {
        self.band_watch.resize();
        self.levels.borrow_mut().truncate(depth as usize);
        if self.see_through.active() {
            self.see_through.bump();
        }
    }

    pub(crate) fn truncate_z_defer(&self, depth: u16, jobs: &crate::engine::jobs::JobSystem) {
        self.band_watch.resize();
        let dropped: Vec<Level> = {
            let mut levels = self.levels.borrow_mut();
            let keep = (depth as usize).min(levels.len());
            levels.drain(keep..).collect()
        };
        if !dropped.is_empty() {
            if self.see_through.active() {
                self.see_through.bump();
            }
            jobs.defer_drop(dropped);
        }
    }

    pub(crate) fn resize_xy(&self, w: u16, h: u16) {
        self.resize_xy_with_default(w, h, None);
    }

    pub(crate) fn resize_xy_with_default(&self, w: u16, h: u16, proto: Option<Proto>) {
        assert!(w <= 1024 && h <= 1024);
        self.band_watch.resize();
        let mut levels = self.levels.borrow_mut();
        let (old_w, old_h) = (self.width.replace(w), self.height.replace(h));
        for (zi, level) in levels.iter_mut().enumerate() {
            let z = zi as u16 + 1;
            if w < old_w || h < old_h {
                for y in 1..=old_h {
                    let start = if y > h { 1 } else { w + 1 };
                    for x in start..=old_w {
                        if level.class(tile_id(x, y, z)) != DELETED_CLASS {
                            level.live_tiles -= 1;
                        }
                    }
                }
            }
            level.first.clear();
            level.value_pages.invalidate_all();
            level.births.retain_mut(|range| {
                range.right = range.right.min(w);
                range.top = range.top.min(h);
                range.left <= range.right && range.bottom <= range.top
            });
            level.reserve_births(old_w + 1, 1, w, h.min(old_h), self);
            level.reserve_births(1, old_h + 1, w, h, self);
            if let Some(proto) = proto {
                let flags = self.flags(proto.class);
                if w > old_w && h.min(old_h) > 0 {
                    level.expose_strip(Rect { z, x: old_w + 1, y: 1, w: w - old_w, h: h.min(old_h) }, proto, flags);
                }
                if h > old_h && w > 0 {
                    level.expose_strip(Rect { z, x: 1, y: old_h + 1, w, h: h - old_h }, proto, flags);
                }
                continue;
            }
            // Outside the previous bounds an implicit cell still has the level prototype.
            // Account for those cells before the caller installs the new strip.
            for y in 1..=h {
                let start = if y > old_h { 1 } else { old_w + 1 };
                for x in start..=w {
                    let id = tile_id(x, y, z);
                    if level.class(id) != DELETED_CLASS {
                        level.live_tiles += 1;
                    }
                    let area = level.area(id);
                    if area != NONE {
                        *level.area_counts.entry(area).or_default() += 1;
                    }
                }
            }
        }
        if self.see_through.active() {
            self.see_through.bump();
        }
    }
    pub(crate) fn compact_chunks(&self) {
        for level in self.levels.borrow_mut().iter_mut() {
            level.chunks.compact(0, 0, 63, 63, level.uniform);
        }
    }
    /// A palette can retain a former class, so this is only a cheap negative test.
    pub(crate) fn level_may_have(&self, z: u16, mut matches: impl FnMut(u32) -> bool) -> bool {
        let levels = self.levels.borrow();
        let Some(level) = z.checked_sub(1).and_then(|i| levels.get(usize::from(i))) else {
            return false;
        };
        level.classes.ids.iter().chain(level.classes.overflow.values()).any(|&c| matches(c))
    }

    /// Cheap negative test: does 0-based level `z0` have any registered
    /// native see-through class in its palette?
    pub(crate) fn level_may_have_see_through(&self, z0: u16) -> bool {
        if !self.see_through.active() {
            return false;
        }
        let levels = self.levels.borrow();
        let Some(level) = levels.get(usize::from(z0)) else {
            return false;
        };
        let st = self.see_through.classes_ref();
        let is_st = |c: u32| st.get(c as usize).copied().unwrap_or(false);
        level.classes.ids.iter().any(|&c| is_st(c))
            || (!level.classes.overflow.is_empty()
                && level.classes.overflow.values().any(|&c| is_st(c)))
    }

    /// Compute the 0-based bounding box `(min_px, min_py, max_px_excl, max_py_excl)`
    /// of cells inside `[ox, x_end) x [oy, y_end)` on 0-based level `z0` that are
    /// projected down by native see-through (either directly see-through or
    /// 8-adjacent to a see-through tile on `z0`, including a 1-tile ring outside
    /// `[ox, x_end) x [oy, y_end)` for border holders).
    /// Uniform 16x16 chunks are handled in O(1) and dense 16x16 chunks are
    /// cached as 16-row `u16` bitmasks keyed on `(z0, cx, cy)` (invalidated by
    /// `see_through.generation()`). Returns `(projected_bounds, tiles_scanned)`.
    pub(crate) fn see_through_projected_bounds(
        &self,
        z0: u16,
        ox: u16,
        oy: u16,
        x_end: u16,
        y_end: u16,
        width: u16,
        height: u16,
        dense_chunk_masks: &mut std::collections::HashMap<(u16, u16, u16), Option<[u16; 16]>>,
    ) -> (Option<(u16, u16, u16, u16)>, usize) {
        if !self.see_through.active() || ox >= x_end || oy >= y_end || width == 0 || height == 0 {
            return (None, 0);
        }
        let levels = self.levels.borrow();
        let Some(level) = levels.get(usize::from(z0)) else {
            return (None, 0);
        };
        let st = self.see_through.classes_ref();
        let is_st_class = |c: u32| st.get(c as usize).copied().unwrap_or(false);
        let scan_x0 = ox.saturating_sub(1);
        let scan_y0 = oy.saturating_sub(1);
        let scan_x1 = x_end.saturating_add(1).min(width);
        let scan_y1 = y_end.saturating_add(1).min(height);
        if scan_x0 >= scan_x1 || scan_y0 >= scan_y1 {
            return (None, 0);
        }
        let mut min_x = u16::MAX;
        let mut min_y = u16::MAX;
        let mut max_x_excl = 0u16;
        let mut max_y_excl = 0u16;
        let mut add_rect = |lx0: u16, ly0: u16, lx1: u16, ly1: u16| {
            let px0 = lx0.saturating_sub(1).max(ox);
            let py0 = ly0.saturating_sub(1).max(oy);
            let px1 = lx1.saturating_add(1).min(x_end);
            let py1 = ly1.saturating_add(1).min(y_end);
            if px0 < px1 && py0 < py1 {
                min_x = min_x.min(px0);
                min_y = min_y.min(py0);
                max_x_excl = max_x_excl.max(px1);
                max_y_excl = max_y_excl.max(py1);
            }
        };
        let mut scanned = 0usize;
        let cx0 = scan_x0 >> 4;
        let cy0 = scan_y0 >> 4;
        let cx1 = (scan_x1 - 1) >> 4;
        let cy1 = (scan_y1 - 1) >> 4;
        let uniform_class = level.uniform.class;
        for cy in cy0..=cy1 {
            let chunk_y0 = cy << 4;
            let chunk_y1 = ((cy + 1) << 4).min(height);
            let ry0 = chunk_y0.max(scan_y0);
            let ry1 = chunk_y1.min(scan_y1);
            for cx in cx0..=cx1 {
                let chunk_x0 = cx << 4;
                let chunk_x1 = ((cx + 1) << 4).min(width);
                let rx0 = chunk_x0.max(scan_x0);
                let rx1 = chunk_x1.min(scan_x1);
                let key = cy * 64 + cx;
                match level.chunks.get(key) {
                    None => {
                        if uniform_class != u16::MAX {
                            if is_st_class(level.classes.ids[usize::from(uniform_class)]) {
                                add_rect(rx0, ry0, rx1, ry1);
                            }
                        } else {
                            for y in ry0..ry1 {
                                for x in rx0..rx1 {
                                    scanned += 1;
                                    let c = level.classes.decode(tile_id(x + 1, y + 1, z0 + 1), u16::MAX);
                                    if is_st_class(c) {
                                        add_rect(x, y, x + 1, y + 1);
                                    }
                                }
                            }
                        }
                    }
                    Some(Chunk::Uniform(cell)) => {
                        if cell.class != u16::MAX {
                            if is_st_class(level.classes.ids[usize::from(cell.class)]) {
                                add_rect(rx0, ry0, rx1, ry1);
                            }
                        } else {
                            for y in ry0..ry1 {
                                for x in rx0..rx1 {
                                    scanned += 1;
                                    let c = level.classes.decode(tile_id(x + 1, y + 1, z0 + 1), u16::MAX);
                                    if is_st_class(c) {
                                        add_rect(x, y, x + 1, y + 1);
                                    }
                                }
                            }
                        }
                    }
                    Some(Chunk::Dense(cells)) => {
                        let mask = if let Some(&cached) = dense_chunk_masks.get(&(z0, cx, cy)) {
                            cached
                        } else {
                            let mut rows = [0u16; 16];
                            let mut any = false;
                            for y in chunk_y0..chunk_y1 {
                                let ly = usize::from(y & 15);
                                let row_off = ly << 4;
                                let mut bits = 0u16;
                                for x in chunk_x0..chunk_x1 {
                                    scanned += 1;
                                    let lx = usize::from(x & 15);
                                    let cls_idx = cells[row_off | lx].class;
                                    let c = if cls_idx == u16::MAX {
                                        level.classes.decode(tile_id(x + 1, y + 1, z0 + 1), u16::MAX)
                                    } else {
                                        level.classes.ids[usize::from(cls_idx)]
                                    };
                                    if is_st_class(c) {
                                        bits |= 1u16 << lx;
                                    }
                                }
                                if bits != 0 {
                                    rows[ly] = bits;
                                    any = true;
                                }
                            }
                            let val = any.then_some(rows);
                            dense_chunk_masks.insert((z0, cx, cy), val);
                            val
                        };
                        if let Some(rows) = mask {
                            let span = rx1 - rx0;
                            let x_mask = (((1u32 << span) - 1) << (rx0 & 15)) as u16;
                            for y in ry0..ry1 {
                                let bits = rows[usize::from(y & 15)] & x_mask;
                                if bits != 0 {
                                    let lx0 = chunk_x0 + bits.trailing_zeros() as u16;
                                    let lx1 = chunk_x0 + (16 - bits.leading_zeros() as u16);
                                    add_rect(lx0, y, lx1, y + 1);
                                }
                            }
                        }
                    }
                }
            }
        }
        let bounds = (min_x < max_x_excl && min_y < max_y_excl)
            .then_some((min_x, min_y, max_x_excl, max_y_excl));
        (bounds, scanned)
    }

    /// Cheap cached chunk test: does 16x16 chunk `(cx, cy)` on 0-based level `z0`
    /// (including its 1-tile neighbor ring for border projection) contain any
    /// registered native see-through tile?
    pub(crate) fn chunk_has_see_through_with_ring(
        &self,
        z0: u16,
        cx: u16,
        cy: u16,
        width: u16,
        height: u16,
        dense_chunk_masks: &mut std::collections::HashMap<(u16, u16, u16), Option<[u16; 16]>>,
        chunk_has_st_ring: &mut std::collections::HashMap<(u16, u16, u16), bool>,
    ) -> (bool, usize) {
        if let Some(&cached) = chunk_has_st_ring.get(&(z0, cx, cy)) {
            return (cached, 0);
        }
        let chunk_x0 = cx << 4;
        let chunk_y0 = cy << 4;
        if chunk_x0 >= width || chunk_y0 >= height {
            chunk_has_st_ring.insert((z0, cx, cy), false);
            return (false, 0);
        }
        let chunk_x1 = ((cx + 1) << 4).min(width);
        let chunk_y1 = ((cy + 1) << 4).min(height);
        let (bounds, scanned) = self.see_through_projected_bounds(
            z0,
            chunk_x0,
            chunk_y0,
            chunk_x1,
            chunk_y1,
            width,
            height,
            dense_chunk_masks,
        );
        let has = bounds.is_some();
        chunk_has_st_ring.insert((z0, cx, cy), has);
        (has, scanned)
    }
    pub(crate) fn class_of(&self, id: u32) -> Option<u32> {
        let class = self.levels.borrow().get(self.level(id)?)?.class(id);
        (class != DELETED_CLASS).then_some(class)
    }
    pub(crate) fn area_of(&self, id: u32) -> Option<u32> {
        let area = self.levels.borrow().get(self.level(id)?)?.area(id);
        (area != NONE).then_some(area)
    }
    pub(crate) fn set_class(&self, id: u32, class: u32) {
        self.reset_class(id, class);
        if let Some(zi) = self.level(id)
            && let Some(level) = self.levels.borrow_mut().get_mut(zi)
        {
            let seq = self.next_creation.get();
            self.next_creation.set(seq.saturating_add(1));
            level.creation.insert(id, seq);
        }
    }

    pub(crate) fn reset_class(&self, id: u32, class: u32) {
        self.band_watch.write(id);
        let Some(zi) = self.level(id) else { return };
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(zi) else {
            return;
        };
        if !level.listeners.is_empty() {
            for &f in &self.listener_fields {level.listeners.remove(&(id,f));}
        }
        level.custom_adj_tiles.remove(&id);
        self.counts.borrow_mut().clear_vars_memo(id);
        let old = level.cell(id);
        let old_class = level.class(id);
        if old.flags & F_OWN != 0 {
            self.bindings.clear(id, old_class, |_, v| self.replace_reference(id, Some(v), None));
        }
        if let Some(fields) = level.fields.remove(&id) {
            for (_, v) in fields.entries() {
                self.replace_reference(id, Some(v), None);
            }
        }
        let was_live = old_class != DELETED_CLASS;
        let is_live = class != DELETED_CLASS;
        if was_live && !is_live {
            level.live_tiles -= 1;
        } else if !was_live && is_live {
            level.live_tiles += 1;
        }
        let cell = Cell {
            area: old.area,
            class: level.classes.encode(id, class),
            flags: (old.flags & F_CONTENTS) | self.flags(class),
            ..Cell::default()
        };
        level.write(id, cell);
        if self.see_through.active()
            && old_class != class
            && (self.see_through.is_class(old_class) || self.see_through.is_class(class))
        {
            self.see_through.bump();
        }
    }
    pub(crate) fn install(&self, id: u32, proto: Proto) {
        self.reset_class(id, proto.class);
        self.levels.borrow_mut()[usize::from(tile_xyz(id).2 - 1)].change_area(id, proto.area, None);
    }
    // Untouched mapped turfs have cell order. Replacements need a new creation sequence.
    pub(crate) fn created_seq(&self, id: u32) -> u32 {
        let levels = self.levels.borrow();
        let Some(level) = self.level(id).and_then(|zi| levels.get(zi)) else {
            return 0;
        };
        if level.class(id) == DELETED_CLASS {
            return 0;
        }
        let (x, y, _) = tile_xyz(id);
        level
            .creation
            .get(&id)
            .copied()
            .or_else(|| {
                level
                    .births
                    .iter()
                    .rev()
                    .find_map(|range| range.offset(x, y).map(|n| range.first.saturating_add(n)))
            })
            .unwrap_or(0)
    }
    pub(crate) fn erase(&self, id: u32) {
        let stamp = self.created_seq(id);
        if stamp == 0 { return; }
        let (_, _, z) = tile_xyz(id);
        let (chunk, index) = slot(id);
        self.erased.borrow_mut().entry((z, chunk)).or_insert_with(|| Box::new([0; 256]))[index] = stamp;
        self.set_movables(id, 0);
        self.set_area(id, NONE);
        self.reset_class(id, DELETED_CLASS);
        if let Some(zi) = self.level(id)
            && let Some(level) = self.levels.borrow_mut().get_mut(zi)
        {
            level.creation.remove(&id);
        }
    }
    pub(crate) fn erased_stamp(&self, id: u32) -> Option<u32> {
        let (_, _, z) = tile_xyz(id);
        let (chunk, index) = slot(id);
        let stamp = self.erased.borrow().get(&(z, chunk))?[index];
        (stamp != 0).then_some(stamp)
    }
    pub(crate) fn set_area(&self, id: u32, area: u32) {
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("tile area membership");
        self.band_watch.write(id);
        let Some(zi) = self.level(id) else { return };
        let mut levels = self.levels.borrow_mut();
        if let Some(level) = levels.get_mut(zi) {
            if level.class(id) == DELETED_CLASS {
                return;
            }
            let seq = self.sequence.get();
            self.sequence.set(seq + 1);
            level.change_area(id, area, Some(seq));
        }
    }
    pub(crate) fn own(&self, id: u32, field: u32) -> Option<Val> {
        let levels = self.levels.borrow();
        let level = levels.get(self.level(id)?)?;
        let cell = level.cell(id);
        self.own_in_cell(level, id, cell, level.classes.decode(id, cell.class), field)
    }

    /// Keep the class and cell from the eligibility check for the storage lookup.
    pub(crate) fn field_if(&self, id: u32, field: u32, accept: impl FnOnce(u32) -> bool)
        -> Option<(u32, Option<Val>)>
    {
        let levels = self.levels.borrow();
        let level = levels.get(self.level(id)?)?;
        let cell = level.cell(id);
        let class = level.classes.decode(id, cell.class);
        if class == DELETED_CLASS || !accept(class) { return None; }
        Some((class, self.own_in_cell(level, id, cell, class, field)))
    }

    fn own_in_cell(&self, level: &Level, id: u32, cell: Cell, class: u32, field: u32) -> Option<Val> {
        if cell.flags & F_OWN == 0 {
            return self.image_value(cell.image, self.image_field(cell.image, field));
        }
        let field = self.image_field(cell.image, field);
        let member = self.bindings.member(class, field);
        let stored_field = member.map_or(field, |m| m.field);
        member.and_then(|m| self.bindings.own(id, m))
            .or_else(|| level.fields.get(&id)?.get(&stored_field).copied())
            .or_else(|| self.image_value(cell.image, field))
    }
    /// Read the current tile through the field site's resolved column or sparse position.
    pub(crate) fn site_own(&self, id: u32, field: u32, member: Option<Member>, position: &Counter<usize>) -> Option<Val> {
        let levels = self.levels.borrow();
        let level = levels.get(self.level(id)?)?;
        let cell = level.cell(id);
        if cell.flags & F_OWN == 0 { return self.image_value(cell.image, field); }
        let canonical = self.image_field(cell.image, field);
        // Image aliases are per installed image and can change without a class change.
        let member = if canonical == field { member } else { self.bindings.member(level.class(id), canonical) };
        member.and_then(|m| self.bindings.own(id, m))
            .or_else(|| level.fields.get(&id)?.get_at_site(member.map_or(canonical, |m| m.field), position))
            .or_else(|| self.image_value(cell.image, canonical))
    }

    /// A physical override, excluding image values and packed entries.
    pub(crate) fn raw_own(&self, id: u32, field: u32) -> Option<Val> {
        let levels = self.levels.borrow();
        levels.get(self.level(id)?)?.fields.get(&id)?.get(&field).copied()
    }
    fn field_flag(&self, field: u32) -> u8 {
        if field == self.density {
            F_DENSE
        } else if field == self.opacity {
            F_OPAQUE
        } else {
            0
        }
    }
    pub(crate) fn set_own(&self, id: u32, field: u32, v: Val) -> Option<Val> {
        self.set_own_with_slot(id, field, v, None)
    }

    pub(crate) fn set_own_with_slot(&self, id: u32, field: u32, v: Val, cached: Option<FieldSlot<'_>>) -> Option<Val> {
        let zi = self.level(id)?;
        let mut levels = self.levels.borrow_mut();
        let level = levels.get_mut(zi)?;
        let cell = level.cell(id);
        let class = level.classes.decode(id, cell.class);
        if class == DELETED_CLASS {
            return None;
        }
        let canonical = self.image_field(cell.image, field);
        let cached = cached.filter(|_| canonical == field);
        let field = canonical;
        let member = cached.map_or_else(|| self.bindings.member(class, field), |s| s.member);
        let old = if let Some(m) = member {
            self.write_bound(level, id, m, v, true).unwrap()
        } else {
            level.only_native_horizontal_fields = false;
            let old = level.fields.entry(id).or_default().insert_at_site(field, v, cached.map(|s| s.position));
            self.replace_reference(id, old, Some(v));
            self.note_write(level, id, field, v);
            old
        };
        // Visual writes compare against the previous effective value. The
        // image row retains its own counted edge when a tile shadows it.
        old.or_else(|| self.image_value(cell.image, field))
    }
    pub(crate) fn level_only_horizontal_adj(&self, z: u16, lists_clean: bool) -> bool {
        let Some(zi) = z.checked_sub(1).map(usize::from) else { return false };
        let levels = self.levels.borrow();
        let Some(level) = levels.get(zi) else { return false };
        level.only_native_horizontal_fields && lists_clean
    }

    pub(crate) fn custom_adj_tiles_in(&self, rect: Rect, out: &mut Vec<u32>) {
        let Some(zi) = rect.z.checked_sub(1).map(usize::from) else { return };
        let levels = self.levels.borrow();
        let Some(level) = levels.get(zi) else { return };
        for &id in &level.custom_adj_tiles {
            if rect.contains(id) {
                out.push(id);
            }
        }
    }

    pub(crate) fn has_no_own_fields(&self, id: u32) -> bool {
        let Some(zi) = self.level(id) else { return true };
        let levels = self.levels.borrow();
        let Some(level) = levels.get(zi) else { return true };
        level.fields.is_empty() || (level.cell(id).flags & F_OWN) == 0
    }

    /// Bulk-install one bound column over a freshly replaced tile band (`rect`),
    /// returning false if the column needs per-tile metadata/watch/cleanup hooks.
    pub(crate) fn install_bound_column(
        &self,
        rect: Rect,
        fields: &[Option<Member>],
        cells: &[Cell],
        separate: bool,
        value_at: impl FnMut(usize, usize) -> Val,
        fallbacks: &mut Vec<(u32, u32, Val)>,
    ) -> bool {
        let Some(first_member) = fields.iter().copied().flatten().next() else {
            return true;
        };
        if separate || self.band_watch.active_on_z(rect.z) {
            return false;
        }
        let col = first_member.column;
        for m in fields.iter().flatten() {
            if self.field_flag(m.field) != 0
                || self.listener_fields.contains(&m.field)
                || self.adj_fields.contains(&m.field)
            {
                return false;
            }
        }
        let mut counts = self.counts.borrow_mut();
        if let Some(journal) = &counts.cleanup
            && fields.iter().flatten().any(|m| journal.watches_field(m.field))
        {
            return false;
        }
        let mut wrote_list = false;
        self.bindings.install_tile_column(
            rect,
            col,
            fields,
            cells,
            value_at,
            |id, v| {
                if v.tag == 0x28 {
                    wrote_list = true;
                }
                counts.mark_object_dirty(id);
                counts.add_in(crate::runtime::refcount::Holder::Tile(id), v);
            },
            fallbacks,
        );
        drop(counts);
        let mut levels = self.levels.borrow_mut();
        if let Some(level) = levels.get_mut(usize::from(rect.z - 1)) {
            if wrote_list {
                level.only_native_horizontal_fields = false;
            }
            let (left, bottom) = (rect.x - 1, rect.y - 1);
            let (right, top) = (left + rect.w, bottom + rect.h);
            for cy in bottom / 16..top.div_ceil(16) {
                for cx in left / 16..right.div_ceil(16) {
                    level.value_pages.invalidate(usize::from(cy * 64 + cx));
                }
            }
        }
        true
    }

    /// Batch-install horizontal `atmos_adjacent_turfs` lists onto freshly replaced
    /// tiles under single `levels` and `counts` borrows without breaking the level's
    /// horizontal-only invariant.
    pub(crate) fn install_native_adj_batch(&self, z: u16, field: u32, entries: &[(u32, Val)]) -> bool {
        if entries.is_empty() {
            return true;
        }
        if self.band_watch.active_on_z(z)
            || self.field_flag(field) != 0
            || self.listener_fields.contains(&field)
        {
            return false;
        }
        let mut counts = self.counts.borrow_mut();
        if let Some(journal) = &counts.cleanup
            && journal.watches_field(field)
        {
            return false;
        }
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(usize::from(z - 1)) else {
            return false;
        };
        let bound_col = if self.bindings.active() {
            let mut col: Option<crate::engine::vars::ColumnId> = None;
            let mut all_bound = true;
            let mut any_bound = false;
            let mut last_class = u32::MAX;
            let mut last_member: Option<Member> = None;
            for &(id, _) in entries {
                let class = level.class(id);
                let member = if class == last_class {
                    last_member
                } else {
                    last_class = class;
                    last_member = self.bindings.member(class, field);
                    last_member
                };
                match member {
                    Some(m) if self.bindings.kind(m.column) == crate::engine::vars::ColKind::Val => {
                        any_bound = true;
                        if let Some(c) = col {
                            if c != m.column {
                                return false;
                            }
                        } else {
                            col = Some(m.column);
                        }
                    }
                    Some(_) => return false,
                    None => all_bound = false,
                }
            }
            if any_bound && !all_bound {
                return false;
            }
            if all_bound { col } else { None }
        } else {
            None
        };
        if let Some(col) = bound_col {
            self.bindings.install_tile_val_batch(col, entries, |id, v| {
                counts.mark_object_dirty(id);
                counts.add_in(crate::runtime::refcount::Holder::Tile(id), v);
            });
            let mut last_chunk = u16::MAX;
            for &(id, _) in entries {
                let (chunk, _) = slot(id);
                if chunk != last_chunk {
                    level.value_pages.invalidate(usize::from(chunk));
                    last_chunk = chunk;
                }
                let mut cell = level.cell(id);
                if cell.flags & F_OWN == 0 {
                    cell.flags |= F_OWN;
                    level.write(id, cell);
                }
            }
            return true;
        }
        level.fields.reserve(entries.len());
        let mut last_chunk = u16::MAX;
        for &(id, list_val) in entries {
            let (chunk, _) = slot(id);
            if chunk != last_chunk {
                level.value_pages.invalidate(usize::from(chunk));
                last_chunk = chunk;
            }
            let old = level.fields.entry(id).or_default().insert_detached(field, list_val);
            if let Some(old) = old
                && counted::tracked(old)
            {
                counts.remove(old);
            }
            counts.mark_object_dirty(id);
            counts.add_in(crate::runtime::refcount::Holder::Tile(id), list_val);
            let mut cell = level.cell(id);
            if cell.flags & F_OWN == 0 {
                cell.flags |= F_OWN;
                level.write(id, cell);
            }
        }
        true
    }

    /// Batch-read `(id, class, area, image, has_sparse_fields)` for tiles on level `z`
    /// under a single `levels` borrow for bulk lighting installation.
    pub(crate) fn lighting_tile_meta(
        &self,
        z: u16,
        ids: &[u32],
        out: &mut Vec<(u32, u32, u32, u16, bool)>,
    ) {
        out.clear();
        let Some(zi) = z.checked_sub(1).map(usize::from) else {
            return;
        };
        let levels = self.levels.borrow();
        let Some(level) = levels.get(zi) else {
            return;
        };
        let empty_fields = level.fields.is_empty();
        for &id in ids {
            let cell = level.cell(id);
            let class = level.classes.decode(id, cell.class);
            if class == DELETED_CLASS {
                continue;
            }
            let area = level.areas.decode(id, cell.area);
            if area == NONE {
                continue;
            }
            let has_sparse = !empty_fields && (cell.flags & F_OWN) != 0 && level.fields.contains_key(&id);
            out.push((id, class, area, cell.image, has_sparse));
        }
    }

    /// Batch-install dark lighting underlay (`dark_list`) and optional `luminosity`
    /// onto verified tiles under single `levels` and `counts` borrows.
    /// Does not disturb `level.only_native_horizontal_fields` because `underlays`
    /// holds only an immutable appearance list, never `atmos_adjacent_turfs`.
    pub(crate) fn install_dark_receivers(
        &self,
        z: u16,
        under_field: u32,
        dark_list: Val,
        lum_field: u32,
        entries: &[(u32, bool, bool)],
    ) -> bool {
        if entries.is_empty() {
            return true;
        }
        if self.field_flag(under_field) != 0
            || self.field_flag(lum_field) != 0
            || self.listener_fields.contains(&under_field)
            || self.listener_fields.contains(&lum_field)
            || self.bindings.column("underlays").is_some()
            || self.bindings.column("luminosity").is_some()
        {
            return false;
        }
        let mut counts = self.counts.borrow_mut();
        let journal = counts.cleanup.clone();
        let watch_journal = journal.as_ref().is_some_and(|j| {
            j.watches_field(under_field) || j.watches_field(lum_field)
        });
        let watch_band = self.band_watch.active_on_z(z);
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(usize::from(z - 1)) else {
            return false;
        };
        level.fields.reserve(entries.len());
        let mut last_chunk = u16::MAX;
        let has_looks = self.has_installed_looks.get();
        for &(id, area_lit, lum_changed) in entries {
            let (chunk, idx) = slot(id);
            if chunk != last_chunk {
                level.value_pages.invalidate(usize::from(chunk));
                last_chunk = chunk;
            }
            let row = level.fields.entry(id).or_default();
            let old_under = row.insert_detached(under_field, dark_list);
            if let Some(old) = old_under
                && counted::tracked(old)
            {
                counts.remove(old);
            }
            counts.mark_object_dirty(id);
            counts.add_in(crate::runtime::refcount::Holder::Tile(id), dark_list);
            if lum_changed {
                let lum_val = Val::num(u8::from(area_lit) as f32);
                let old_lum = row.insert_detached(lum_field, lum_val);
                if let Some(old) = old_lum
                    && counted::tracked(old)
                {
                    counts.remove(old);
                }
            }
            if watch_journal
                && let Some(j) = journal.as_ref()
            {
                j.tile_field(id, under_field);
                if lum_changed {
                    j.tile_field(id, lum_field);
                }
            }
            if watch_band {
                self.band_watch.write_field(id, Some(under_field), Some(dark_list));
                if lum_changed {
                    self.band_watch.write_field(
                        id,
                        Some(lum_field),
                        Some(Val::num(u8::from(area_lit) as f32)),
                    );
                }
            }
            let mut cell = level.cell(id);
            let old_cell = cell;
            cell.flags |= F_OWN;
            if has_looks && cell.look != 0 {
                cell.look = 0;
            }
            if cell != old_cell {
                level.store_cell(chunk, idx, cell);
            }
        }
        true
    }

    pub(crate) fn set_bound(&self, id: u32, m: Member, v: Val, accept_override: bool) -> Result<Option<Val>, ()> {
        let mut levels = self.levels.borrow_mut();
        let level = levels.get_mut(self.level(id).ok_or(())?).ok_or(())?;
        self.write_bound(level, id, m, v, accept_override)
    }
    fn write_bound(&self, level: &mut Level, id: u32, m: Member, v: Val, accept_override: bool) -> Result<Option<Val>, ()> {
        if v.tag == 0x28 {
            level.only_native_horizontal_fields = false;
        }
        let old = match self.bindings.store(id, m, v) {
            Ok(packed) => {
                let raw = level.fields.get_mut(&id).and_then(|f| f.remove_detached(m.field));
                if raw.is_some() && level.fields[&id].len() == 0 { level.fields.remove(&id); }
                packed.or(raw)
            }
            Err(()) if accept_override => {
                level.only_native_horizontal_fields = false;
                let packed = self.bindings.take(id, m);
                let raw = level.fields.entry(id).or_default().insert_detached(m.field, v);
                packed.or(raw)
            }
            Err(()) => return Err(()),
        };
        self.replace_reference(id, old, Some(v));
        self.note_write(level, id, m.field, v);
        Ok(old)
    }
    fn replace_reference(&self, id: u32, old: Option<Val>, new: Option<Val>) {
        if old.is_some_and(counted::tracked) || new.is_some_and(counted::tracked) {
            RefCounts::guard_dirty(&self.counts, true, id);
            counted::track_replace_in(&self.counts, crate::runtime::refcount::Holder::Tile(id), old, new);
        }
    }

    fn note_write(&self, level: &mut Level, id: u32, field: u32, v: Val) {
        // A sparse field or column can change while the cell flags stay equal.
        level.value_pages.invalidate(usize::from(slot(id).0));
        self.band_watch.write_field(id, Some(field), Some(v));
        if let Some(journal) = &self.counts.borrow().cleanup { journal.tile_field(id, field); }
        if self.listener_fields.contains(&field) {
            if v.tag == 0x28 {level.listeners.insert((id,field));} else {level.listeners.remove(&(id,field));}
        }
        if self.adj_fields.contains(&field) {
            if v.tag == 0x28 {
                level.custom_adj_tiles.insert(id);
            } else {
                level.custom_adj_tiles.remove(&id);
            }
        }
        let flag = self.field_flag(field);
        let mut cell = level.cell(id);
        let flags = (cell.flags & !flag) | F_OWN | if v.truthy() { flag } else { 0 };
        if flags != cell.flags {
            cell.flags = flags;
            level.write(id, cell);
        }
    }
    pub(crate) fn unset(&self, id: u32, field: u32) -> Option<Val> {
        self.band_watch.write_field(id, Some(field), None);
        if let Some(journal) = &self.counts.borrow().cleanup { journal.tile_field(id, field); }
        let zi = self.level(id)?;
        let mut levels = self.levels.borrow_mut();
        let level = levels.get_mut(zi)?;
        let field = self.image_field(level.cell(id).image, field);
        let m = self.bindings.member(level.class(id), field);
        let field = m.map_or(field, |m| m.field);
        let old = m.and_then(|m| self.bindings.take(id, m))
            .or_else(|| level.fields.get_mut(&id)?.remove_detached(field))?;
        if self.listener_fields.contains(&field) {level.listeners.remove(&(id,field));}
        if self.adj_fields.contains(&field) {level.custom_adj_tiles.remove(&id);}
        self.replace_reference(id, Some(old), None);
        let mut cell = level.cell(id);
        if level.fields.get(&id).is_some_and(|f| f.len() == 0) {
            level.fields.remove(&id);
        }
        if !level.fields.contains_key(&id) {
            cell.flags &= !F_OWN;
            self.bindings.entries(id, level.class(id), |_, _| cell.flags |= F_OWN);
        }
        let flag = self.field_flag(field);
        cell.flags = (cell.flags & !flag) | (self.flags(level.class(id)) & flag);
        level.write(id, cell);
        Some(old)
    }
    // Image references belong to the rooted image row. The collector only
    // visits edges stored on the tile itself.
    pub(crate) fn stored_fields(&self, id: u32, out: &mut Vec<(u32, Val)>) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = self.level(id).and_then(|zi| levels.get(zi)) {
            if let Some(row) = level.fields.get(&id) {
                out.extend(row.entries());
            }
            self.bindings.entries(id, level.class(id), |m, v| out.push((m.field, v)));
        }
    }

    /// Sparse unbound overrides only (skipping bound columns).
    pub(crate) fn unbound_fields_of(&self, id: u32, out: &mut Vec<(u32, Val)>) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = self.level(id).and_then(|zi| levels.get(zi))
            && let Some(row) = level.fields.get(&id)
        {
            out.extend(row.entries());
        }
    }

    /// Batch-remove scrubbed unbound signal fields under single `levels` and
    /// `counts` borrows without queueing every removed tile into the cleanup journal.
    pub(crate) fn scrub_unbound_fields(&self, z: u16, clears: &[(u32, Option<u32>, Option<u32>)]) {
        if clears.is_empty() {
            return;
        }
        let Some(zi) = z.checked_sub(1).map(usize::from) else { return };
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(zi) else { return };
        let mut counts = self.counts.borrow_mut();
        let has_listeners = !level.listeners.is_empty();
        let watch_active = self.band_watch.active_on_z(z);
        for &(id, f1, f2) in clears {
            let mut removed_any = false;
            if let Some(fields) = level.fields.get_mut(&id) {
                for f in [f1, f2].into_iter().flatten() {
                    if let Some(old) = fields.remove_detached(f) {
                        removed_any = true;
                        if has_listeners && self.listener_fields.contains(&f) {
                            level.listeners.remove(&(id, f));
                        }
                        if counted::tracked(old) {
                            counts.mark_object_dirty(id);
                            counts.remove(old);
                        }
                        if watch_active {
                            self.band_watch.write_field(id, Some(f), None);
                        }
                    }
                }
            }
            if !removed_any {
                continue;
            }
            level.value_pages.invalidate(usize::from(slot(id).0));
            if level.fields.get(&id).is_some_and(|f| f.len() == 0) {
                level.fields.remove(&id);
                let mut cell = level.cell(id);
                if cell.flags & F_OWN != 0 {
                    cell.flags &= !F_OWN;
                    let class = level.class(id);
                    if self.bindings.class_has(class) {
                        self.bindings.entries(id, class, |_, _| cell.flags |= F_OWN);
                    }
                    level.write(id, cell);
                }
            }
        }
    }

    /// Fields which must release an edge before new /turf releases its area.
    /// Immutable image fields are rooted once by the image and have no tile edge.
    fn replacement_prefix(&self, id: u32, loc: u32) -> Option<Vec<u32>> {
        let levels = self.levels.borrow();
        let level = levels.get(self.level(id)?)?;
        let cell = level.cell(id);
        let mut fields = Vec::new();
        if cell.flags & F_OWN == 0 {
            return Some(fields);
        }
        let class = level.classes.decode(id, cell.class);
        // When both image and binding aliases apply, retain the ordinary
        // effective-field walk, including its two layers of canonicalization.
        if cell.image != 0 && self.bindings.class_has(class) {
            return None;
        }
        if let Some(row) = level.fields.get(&id) {
            fields.extend(row.entries()
                .take_while(|(field, _)| *field < loc)
                .filter(|(field, value)| *field != self.type_field && counted::tracked(*value))
                .map(|(field, _)| field));
        }
        if self.bindings.class_has(class) {
            self.bindings.entries(id, class, |m, v| {
                if m.field < loc && m.field != self.type_field && counted::tracked(v) {
                    fields.push(m.field);
                }
            });
            fields.sort_unstable();
        }
        Some(fields)
    }

    pub(crate) fn retire_before_area(&self, id: u32, loc: u32) -> bool {
        let Some(fields) = self.replacement_prefix(id, loc) else { return false; };
        for field in fields {
            self.unset(id, field);
        }
        true
    }
    pub(crate) fn own_fields(&self, id: u32, out: &mut Vec<(u32, Val)>) {
        self.stored_fields(id, out);
        out.sort_unstable_by_key(|p| p.0);
        let stored = out.len();
        let levels = self.levels.borrow();
        let Some(level) = self.level(id).and_then(|zi| levels.get(zi)) else { return };
        if let Some(index) = level.cell(id).image.checked_sub(1) {
            let class = level.class(id);
            for &(field, value) in &self.images.borrow()[usize::from(index)].values {
                let field = self.bindings.member(class, field).map_or(field, |m| m.field);
                if out[..stored].binary_search_by_key(&field, |p| p.0).is_err() {
                    out.push((field, value));
                }
            }
            out.sort_unstable_by_key(|p| p.0);
        }
    }
    pub(crate) fn migrate_bindings(&self, id: u32, class: u32, scratch: &mut Vec<(u32, Val)>) {
        let mut levels = self.levels.borrow_mut();
        let level = &mut levels[usize::from(tile_xyz(id).2 - 1)];
        if let Some(fields) = level.fields.get_mut(&id) {
            fields.extract_bound(&self.bindings, class, scratch);
            for &(field, value) in scratch.iter() {
                self.replace_reference(id, Some(value), None);
                let m = self.bindings.member(class, field).unwrap();
                self.write_bound(level, id, m, value, true).unwrap();
            }
            if level.fields.get(&id).is_some_and(|f| f.len() == 0) { level.fields.remove(&id); }
        }
    }

    pub(crate) fn define_image(
        &self,
        class: u32,
        values: Vec<(u32, Val)>,
        aliases: HashMap<u32, u32>,
    ) -> Result<u16, String> {
        self.register_image(class, values, aliases, 2)
    }

    pub(crate) fn register_image(&self, class: u32, values: Vec<(u32, Val)>,
        aliases: HashMap<u32, u32>, version: u8) -> Result<u16, String> {
        self.intern_image(ImageRow { class, values, aliases, version, derived: false })
    }

    pub(crate) fn cached_image_value(&self, field: u32, matches: impl Fn(Val) -> bool) -> Option<Val> {
        self.images.borrow().iter().filter_map(|row| row.value(field)).find(|&v| matches(v))
    }

    pub(crate) fn image_version(&self, image: u16) -> u8 {
        image.checked_sub(1).and_then(|i| self.images.borrow().get(i as usize).map(|r| r.version)).unwrap_or(0)
    }

    pub(crate) fn specialize_image(&self, image: u16, fields: &[(u32, Val)]) -> Result<u16, String> {
        self.specialize_image_with_aliases(image, fields, &[])
    }

    pub(crate) fn specialize_image_with_aliases(
        &self,
        image: u16,
        fields: &[(u32, Val)],
        aliases: &[(u32, u32)],
    ) -> Result<u16, String> {
        if fields.is_empty() && aliases.is_empty() { return Ok(image) }
        let mut row = self.images.borrow()[usize::from(image - 1)].clone();
        row.derived = true;
        for &(alias, canonical) in aliases {
            if alias != canonical {
                row.aliases.insert(alias, canonical);
            }
        }
        for &(field, value) in fields {
            let field = row.canonical(field);
            match row.values.binary_search_by_key(&field, |pair| pair.0) {
                Ok(i) => row.values[i].1 = value,
                Err(i) => row.values.insert(i, (field, value)),
            }
        }
        self.intern_image(row)
    }

    fn intern_image(&self, row: ImageRow) -> Result<u16, String> {
        let mut images = self.images.borrow_mut();
        if let Some(i) = images.iter().position(|r| r == &row) {
            return Ok((i + 1) as u16);
        }
        let image_idx = images.len() as u32;
        let id = u16::try_from(images.len() + 1).map_err(|_| "image palette full")?;
        // An interned row remains usable by its image id across level releases.
        for &(_, value) in &row.values {
            counted::track_add_in(&self.counts, crate::runtime::refcount::Holder::TileImage(image_idx), value);
        }
        images.push(row);
        Ok(id)
    }

    /// Field names and values of every image row, for the value scan.
    pub(crate) fn visit_image_rows(&self, mut visit: impl FnMut(u32, Val)) {
        for row in self.images.borrow().iter() {
            for &(field, value) in &row.values { visit(field, value); }
            for (&alias, &field) in &row.aliases { visit(alias, Val::null()); visit(field, Val::null()); }
        }
    }

    /// Enumerate each registered row once, including rows with no installed tiles.
    pub(crate) fn visit_image_values(&self, first: usize, mut visit: impl FnMut(u16, Val)) -> usize {
        let images = self.images.borrow();
        for (index, row) in images.iter().enumerate().skip(first) {
            for &(_, value) in &row.values { visit((index + 1) as u16, value); }
        }
        images.len()
    }

    /// Candidate map roots from physical overrides and allocated reference columns.
    pub(crate) fn field_owners(&self, owners: &mut std::collections::HashSet<u32>) {
        for level in self.levels.borrow().iter() { owners.extend(level.fields.keys().copied()); }
        self.bindings.tile_reference_owners(owners);
    }

    pub(crate) fn class_images(&self, class: u32) -> Vec<u16> {
        self.images
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, row)| row.class == class && !row.derived)
            .map(|(i, _)| (i + 1) as u16)
            .collect()
    }

    pub(crate) fn image_class(&self, image: u16) -> Option<u32> {
        self.images
            .borrow()
            .get(usize::from(image.checked_sub(1)?))
            .map(|r| r.class)
    }

    fn image_field(&self, image: u16, field: u32) -> u32 {
        let Some(i) = image.checked_sub(1) else {
            return field;
        };
        self.images.borrow()[usize::from(i)].canonical(field)
    }
    pub(crate) fn image_value(&self, image: u16, field: u32) -> Option<Val> {
        let i = usize::from(image.checked_sub(1)?);
        let images = self.images.borrow();
        images.get(i)?.value(field)
    }

    pub(crate) fn look(&self, id: u32) -> Option<LookKey> {
        let levels = self.levels.borrow();
        let level = levels.get(self.level(id)?)?;
        let cell = level.cell(id);
        level.look_key(cell, || level.classes.decode(id, cell.class))
    }
    pub(crate) fn has_installed_looks(&self) -> bool {
        self.has_installed_looks.get()
    }
    pub(crate) fn invalidate_look(&self, id: u32) {
        if !self.has_installed_looks.get() {
            return;
        }
        let Some(zi) = self.level(id) else { return };
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(zi) else {
            return;
        };
        let mut cell = level.cell(id);
        if cell.look != 0 {
            cell.look = 0;
            level.write(id, cell);
        }
    }

    // A whole-plane replacement can drop every old chunk and palette together.
    // Preserve birth ranges for coordinates outside a partial replacement.
    pub(crate) fn replace_rect(
        &self,
        rect: Rect,
        proto: Proto,
        block: Option<(&[Cell], &[u32], &[u32], &[LookKey])>,
    ) -> usize {
        self.replace_impl(rect, proto, block, true, None)
    }

    pub(crate) fn replace_band(&self, rect: Rect, proto: Proto,
        block: Option<(&[Cell], &[u32], &[u32], &[LookKey])>) -> usize {
        self.replace_impl(rect, proto, block, false, None)
    }

    pub(crate) fn replace_band_defer(
        &self,
        rect: Rect,
        proto: Proto,
        block: Option<(&[Cell], &[u32], &[u32], &[LookKey])>,
        jobs: &crate::engine::jobs::JobSystem,
    ) -> usize {
        self.replace_impl(rect, proto, block, false, Some(jobs))
    }

    fn replace_impl(
        &self,
        rect: Rect,
        proto: Proto,
        block: Option<(&[Cell], &[u32], &[u32], &[LookKey])>,
        measure: bool,
        jobs: Option<&crate::engine::jobs::JobSystem>,
    ) -> usize {
        if self.see_through.active() {
            self.see_through.bump();
        }
        self.band_watch.write_rect(rect);
        let (w, h, _) = self.dims();
        let whole = (rect.x, rect.y, rect.w, rect.h) == (1, 1, w, h);
        let mut dropped_pages = crate::engine::vars::DroppedPages::default();
        let mut dropped_fields: Vec<Fields> = Vec::new();
        let mut dropped_chunks: Vec<Chunk> = Vec::new();
        let mut deferred_level: Option<Level> = None;
        let freed = {
            let mut levels = self.levels.borrow_mut();
            let level = &mut levels[usize::from(rect.z - 1)];
            // Only release reports freed space. An install should not scan all of the
            // old level's buffers to compute a value its caller will discard.
            let before = (measure && block.is_none()).then(|| level.payload_bytes());
            let mut dense_bytes = 0;
            {
                let mut counts = self.counts.borrow_mut();
                counts.clear_tile_vars_memos(rect);
                if level
                    .classes
                    .ids
                    .iter()
                    .chain(level.classes.overflow.values())
                    .any(|&c| self.bindings.class_has(c))
                {
                    self.bindings.clear_tile_rect_into(
                        rect,
                        |id| level.class(id),
                        |id, v| {
                            if counted::tracked(v) {
                                counts.mark_object_dirty(id);
                                counts.remove(v);
                            }
                        },
                        jobs.is_some().then_some(&mut dropped_pages),
                    );
                }
                let n = usize::from(rect.w) * usize::from(rect.h);
                if whole {
                    let old_level = std::mem::replace(
                        level,
                        Level::new(proto, u32::from(w) * u32::from(h), self.flags(proto.class)),
                    );
                    for (&id, fields) in &old_level.fields {
                        dense_bytes += fields.dense_bytes();
                        for (_, v) in fields.entries() {
                            if counted::tracked(v) {
                                counts.mark_object_dirty(id);
                                counts.remove(v);
                            }
                        }
                    }
                    if jobs.is_some() {
                        deferred_level = Some(old_level);
                    }
                } else {
                    if !level.fields.is_empty() {
                        let mut unlink_fields = |id, fields: &Fields| {
                            dense_bytes += fields.dense_bytes();
                            for (_, v) in fields.entries() {
                                if counted::tracked(v) {
                                    counts.mark_object_dirty(id);
                                    counts.remove(v);
                                }
                            }
                        };
                        if level.fields.capacity() > n {
                            for id in rect.ids() {
                                if let Some(fields) = level.fields.remove(&id) {
                                    unlink_fields(id, &fields);
                                    if jobs.is_some() && fields.dense_bytes() > 0 {
                                        dropped_fields.push(fields);
                                    }
                                }
                            }
                        } else if jobs.is_some() {
                            let keys: Vec<u32> = level
                                .fields
                                .keys()
                                .copied()
                                .filter(|&id| rect.contains(id))
                                .collect();
                            for id in keys {
                                if let Some(fields) = level.fields.remove(&id) {
                                    unlink_fields(id, &fields);
                                    if fields.dense_bytes() > 0 {
                                        dropped_fields.push(fields);
                                    }
                                }
                            }
                        } else {
                            level.fields.retain(|&id, fields| {
                                if !rect.contains(id) { return true; }
                                unlink_fields(id, fields);
                                false
                            });
                        }
                    }
                }
            }
            if !whole {
                let n = usize::from(rect.w) * usize::from(rect.h);
                fn clear_keys<V>(map: &mut HashMap<u32,V>, rect: Rect, n: usize) {
                    if map.is_empty() {
                        return;
                    }
                    if map.capacity() > n {
                        for id in rect.ids() { map.remove(&id); }
                    } else { map.retain(|&id,_| !rect.contains(id)); }
                }
                if !level.listeners.is_empty() {
                    let removed=Self::listeners(level,rect).collect::<Vec<_>>();
                    for key in removed {level.listeners.remove(&key);}
                }
                if !level.custom_adj_tiles.is_empty() {
                    level.custom_adj_tiles.retain(|&id| !rect.contains(id));
                }
                clear_keys(&mut level.creation,rect,n);
                clear_keys(&mut level.arrivals,rect,n);
                level.births.retain(|r| {
                    !(r.left >= rect.x
                        && r.bottom >= rect.y
                        && r.right < rect.x + rect.w
                        && r.top < rect.y + rect.h)
                });
            }
            level.reserve_births(
                rect.x,
                rect.y,
                rect.x + rect.w - 1,
                rect.y + rect.h - 1,
                self,
            );
            level.first.clear();
            let mut chunked = false;
            if let Some((cells, classes, areas, looks)) = block {
                self.has_installed_looks.set(true);
                let class_index: Vec<_> = classes
                    .iter()
                    .map(|&c| level.classes.encode(0, c))
                    .collect();
                let area_index: Vec<_> = areas.iter().map(|&a| level.areas.encode(0, a)).collect();
                let mut seen: HashMap<_, _> = level
                    .looks
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(i, k)| (k, i as u16 + 1))
                    .collect();
                let look_index: Vec<_> = looks
                    .iter()
                    .map(|&key| {
                        *seen.entry(key).or_insert_with(|| {
                            // Overflow looks still resolve correctly through the ordinary per-cell path.
                            if level.looks.len() == u16::MAX as usize {
                                return 0;
                            }
                            level.looks.push(key);
                            level.looks.len() as u16
                        })
                    })
                    .collect();
                let mut counts = vec![0u32; areas.len()];
                if whole {
                    level.area_counts.clear();
                }
                if whole && !class_index.contains(&u16::MAX) && !area_index.contains(&u16::MAX) {
                    chunked = true;
                    let has_deleted = classes.contains(&DELETED_CLASS);
                    let mut live = 0u32;
                    // Dense input is row-major. Translate palette indices while copying
                    // sixteen adjacent cells at a time, with one hash insertion per chunk.
                    for cy in 0..h.div_ceil(16) {
                        for cx in 0..w.div_ceil(16) {
                            let mut chunk = [level.uniform; 256];
                            for dy in 0..(h - cy * 16).min(16) {
                                let i =
                                    usize::from(cy * 16 + dy) * usize::from(w) + usize::from(cx * 16);
                                let len = usize::from((w - cx * 16).min(16));
                                for (dst, src) in chunk[usize::from(dy) * 16..]
                                    .iter_mut()
                                    .zip(&cells[i..i + len])
                                {
                                    let ai = usize::from(src.area);
                                    let ci = usize::from(src.class);
                                    counts[ai] += 1;
                                    if has_deleted && classes[ci] != DELETED_CLASS {
                                        live += 1;
                                    }
                                    *dst = Cell {
                                        class: class_index[ci],
                                        area: area_index[ai],
                                        look: look_index[usize::from(src.look)],
                                        ..*src
                                    };
                                }
                            }
                            let first = chunk[0];
                            let data = if chunk[1..].iter().all(|&v| v == first) {
                                if first == level.uniform {
                                    continue;
                                }
                                Chunk::Uniform(first)
                            } else {
                                Chunk::Dense(Box::new(chunk))
                            };
                            *level.chunks.slot_mut(cy * 64 + cx) = Some(data);
                        }
                    }
                    level.live_tiles = if has_deleted { live } else { u32::from(w) * u32::from(h) };
                    for (&a, n) in areas.iter().zip(counts) {
                        if n != 0 {
                            *level.area_counts.entry(a).or_default() += n;
                        }
                    }
                } else if !whole
                    && !class_index.contains(&u16::MAX)
                    && !area_index.contains(&u16::MAX)
                    && level.classes.overflow.is_empty()
                    && level.areas.overflow.is_empty()
                {
                    chunked = true;
                    let deleted_class_idx = level.classes.indices.get(&DELETED_CLASS).copied();
                    let has_deleted = classes.contains(&DELETED_CLASS);
                    let track_live = deleted_class_idx.is_some() || has_deleted;
                    let mut removed_by_idx = vec![0u32; level.areas.ids.len()];
                    let mut old_live: u32 = 0;
                    let mut new_live: u32 = 0;
                    let (left, bottom) = (rect.x - 1, rect.y - 1);
                    let (right, top) = (left + rect.w, bottom + rect.h);
                    let rw = usize::from(rect.w);
                    for cy in bottom / 16..top.div_ceil(16) {
                        let y0 = usize::from(bottom.saturating_sub(cy * 16));
                        let y1 = usize::from((top - cy * 16).min(16));
                        for cx in left / 16..right.div_ceil(16) {
                            let x0 = usize::from(left.saturating_sub(cx * 16));
                            let x1 = usize::from((right - cx * 16).min(16));
                            let key = cy * 64 + cx;
                            level.value_pages.invalidate(usize::from(key));
                            if (x0, y0, x1, y1) == (0, 0, 16, 16) {
                                match level.chunks.get(key) {
                                    None => {
                                        removed_by_idx[usize::from(level.uniform.area)] += 256;
                                        if track_live && Some(level.uniform.class) != deleted_class_idx {
                                            old_live += 256;
                                        }
                                    }
                                    Some(Chunk::Uniform(c)) => {
                                        removed_by_idx[usize::from(c.area)] += 256;
                                        if track_live && Some(c.class) != deleted_class_idx {
                                            old_live += 256;
                                        }
                                    }
                                    Some(Chunk::Dense(old_cells)) => {
                                        for c in old_cells.iter() {
                                            removed_by_idx[usize::from(c.area)] += 1;
                                            if track_live && Some(c.class) != deleted_class_idx {
                                                old_live += 1;
                                            }
                                        }
                                    }
                                }
                                let mut chunk = [level.uniform; 256];
                                for dy in 0..16 {
                                    let row_i =
                                        (usize::from(cy * 16) + dy - usize::from(bottom)) * rw
                                            + (usize::from(cx * 16) - usize::from(left));
                                    for (dst, src) in chunk[dy * 16..dy * 16 + 16]
                                        .iter_mut()
                                        .zip(&cells[row_i..row_i + 16])
                                    {
                                        let ai = usize::from(src.area);
                                        let ci = usize::from(src.class);
                                        counts[ai] += 1;
                                        if track_live && classes[ci] != DELETED_CLASS {
                                            new_live += 1;
                                        }
                                        *dst = Cell {
                                            class: class_index[ci],
                                            area: area_index[ai],
                                            look: look_index[usize::from(src.look)],
                                            ..*src
                                        };
                                    }
                                }
                                let first = chunk[0];
                                let next = if chunk[1..].iter().all(|&v| v == first) {
                                    (first != level.uniform).then_some(Chunk::Uniform(first))
                                } else {
                                    Some(Chunk::Dense(Box::new(chunk)))
                                };
                                let prev = std::mem::replace(level.chunks.slot_mut(key), next);
                                if let Some(old @ Chunk::Dense(_)) = prev
                                    && jobs.is_some()
                                {
                                    dropped_chunks.push(old);
                                }
                            } else {
                                let slot = level.chunks.slot_mut(key);
                                let chunk = slot.get_or_insert(Chunk::Uniform(level.uniform));
                                for dy in y0..y1 {
                                    let row_i =
                                        (usize::from(cy * 16) + dy - usize::from(bottom)) * rw
                                            + (usize::from(cx * 16) + x0 - usize::from(left));
                                    for (dx, src) in (x0..x1).zip(&cells[row_i..row_i + (x1 - x0)]) {
                                        let idx = dy * 16 + dx;
                                        let old = chunk.read(idx);
                                        removed_by_idx[usize::from(old.area)] += 1;
                                        if track_live && Some(old.class) != deleted_class_idx {
                                            old_live += 1;
                                        }
                                        let ai = usize::from(src.area);
                                        let ci = usize::from(src.class);
                                        counts[ai] += 1;
                                        if track_live && classes[ci] != DELETED_CLASS {
                                            new_live += 1;
                                        }
                                        chunk.write(
                                            idx,
                                            Cell {
                                                class: class_index[ci],
                                                area: area_index[ai],
                                                look: look_index[usize::from(src.look)],
                                                ..*src
                                            },
                                        );
                                    }
                                }
                                if let Some(Chunk::Dense(arr)) = slot {
                                    let first = arr[0];
                                    if arr[1..].iter().all(|&v| v == first) {
                                        let prev = std::mem::replace(
                                            slot,
                                            (first != level.uniform).then_some(Chunk::Uniform(first)),
                                        );
                                        if let Some(old @ Chunk::Dense(_)) = prev
                                            && jobs.is_some()
                                        {
                                            dropped_chunks.push(old);
                                        }
                                    }
                                } else if matches!(slot, Some(Chunk::Uniform(c)) if *c == level.uniform) {
                                    *slot = None;
                                }
                            }
                        }
                    }
                    if track_live {
                        level.live_tiles = level.live_tiles - old_live + new_live;
                    }
                    for (idx, count) in removed_by_idx.into_iter().enumerate() {
                        if count == 0 {
                            continue;
                        }
                        let old_area = level.areas.ids[idx];
                        if old_area != NONE {
                            let entry = level.area_counts.get_mut(&old_area).expect("counted tile area");
                            *entry -= count;
                            if *entry == 0 {
                                level.area_counts.remove(&old_area);
                            }
                        }
                    }
                    for (&a, n) in areas.iter().zip(counts) {
                        if n != 0 && a != NONE {
                            *level.area_counts.entry(a).or_default() += n;
                        }
                    }
                } else {
                    if whole {
                        level.live_tiles = 0;
                    }
                    for (id, mut cell) in rect.ids().zip(cells.iter().copied()) {
                        let ai = usize::from(cell.area);
                        let ci = usize::from(cell.class);
                        let is_live = classes[ci] != DELETED_CLASS;
                        if whole {
                            counts[ai] += 1;
                            if is_live {
                                level.live_tiles += 1;
                            }
                        } else {
                            let was_live = level.class(id) != DELETED_CLASS;
                            if was_live && !is_live {
                                level.live_tiles -= 1;
                            } else if !was_live && is_live {
                                level.live_tiles += 1;
                            }
                            level.change_area(id, areas[ai], None);
                        }
                        cell.class = class_index[ci];
                        cell.area = area_index[ai];
                        if cell.class == u16::MAX {
                            level.classes.overflow.insert(id, classes[ci]);
                        } else if !level.classes.overflow.is_empty() {
                            level.classes.overflow.remove(&id);
                        }
                        if cell.area == u16::MAX {
                            level.areas.overflow.insert(id, areas[ai]);
                        } else if !level.areas.overflow.is_empty() {
                            level.areas.overflow.remove(&id);
                        }
                        cell.look = look_index[usize::from(cell.look)];
                        level.write(id, cell);
                    }
                    if whole {
                        for (&a, n) in areas.iter().zip(counts) {
                            if n != 0 {
                                *level.area_counts.entry(a).or_default() += n;
                            }
                        }
                    }
                }
            } else if !whole {
                level.reset_rect(
                    rect,
                    proto,
                    self.flags(proto.class),
                    jobs.is_some().then_some(&mut dropped_chunks),
                );
            }
            // Compact just the overlapping chunks. Border padding still names the old prototype.
            if !whole && !chunked {
                level.chunks.compact(usize::from((rect.x - 1) / 16), usize::from((rect.y - 1) / 16),
                    usize::from((rect.x + rect.w - 2) / 16), usize::from((rect.y + rect.h - 2) / 16),
                    level.uniform);
            }
            before.map_or(dense_bytes, |n| n.saturating_sub(level.payload_bytes()))
        };
        if let Some(jobs) = jobs
            && (!dropped_pages.is_empty()
                || !dropped_fields.is_empty()
                || !dropped_chunks.is_empty()
                || deferred_level.is_some())
        {
            jobs.defer_drop((dropped_pages, dropped_fields, dropped_chunks, deferred_level));
        }
        freed
    }
    // Every coordinate was released and the watch saw no intervening edit.
    // Keep the new birth ranges, including gaps from unrelated VM allocations.
    pub(crate) fn compact_released_plane(&self, rect: Rect, proto: Proto, first: u32) {
        self.compact_released_plane_impl(rect, proto, first, None);
    }

    pub(crate) fn compact_released_plane_defer(
        &self,
        rect: Rect,
        proto: Proto,
        first: u32,
        jobs: &crate::engine::jobs::JobSystem,
    ) {
        self.compact_released_plane_impl(rect, proto, first, Some(jobs));
    }

    fn compact_released_plane_impl(
        &self,
        rect: Rect,
        proto: Proto,
        first: u32,
        jobs: Option<&crate::engine::jobs::JobSystem>,
    ) {
        let (w,h,_) = self.dims();
        if (rect.x,rect.y,rect.w,rect.h) != (1,1,w,h) { return }
        let old = {
            let mut levels = self.levels.borrow_mut();
            let l = &mut levels[usize::from(rect.z-1)];
            let births = std::mem::take(&mut l.births);
            let old = std::mem::replace(
                l,
                Level::new(proto, u32::from(w)*u32::from(h), self.flags(proto.class)),
            );
            l.births.extend(births.into_iter().filter(|r| r.first >= first));
            old
        };
        if let Some(jobs) = jobs {
            jobs.defer_drop(old);
        }
        if self.see_through.active() {
            self.see_through.bump();
        }
    }
    pub(crate) fn level_bytes(&self, z: u16) -> usize {
        self.levels.borrow()[usize::from(z-1)].reserved_bytes()
    }
    pub(crate) fn installed_image(&self, id: u32) -> u16 {
        self.levels.borrow()[usize::from(tile_xyz(id).2-1)].cell(id).image
    }
    pub(crate) fn has_own(&self, id: u32) -> bool {
        self.level(id)
            .and_then(|zi| {
                self.levels
                    .borrow()
                    .get(zi)
                    .map(|l| l.cell(id).flags & F_OWN != 0)
            })
            .unwrap_or(false)
    }
    pub(crate) fn ids(&self) -> impl Iterator<Item = u32> {
        let (w, h, d) = self.dims();
        (1..=d).flat_map(move |z| (1..=h).flat_map(move |y| (1..=w).map(move |x| tile_id(x, y, z))))
    }
    pub(crate) fn live_tile_count(&self) -> usize {
        self.levels.borrow().iter().map(|l| l.live_tiles as usize).sum()
    }
    pub(crate) fn area_tiles(&self, area: u32, z: u16, out: &mut Vec<u32>) {
        out.clear();
        let levels = self.levels.borrow();
        let Some(level) = z.checked_sub(1).and_then(|i| levels.get(i as usize)) else {
            return;
        };
        let Some(&count) = level.area_counts.get(&area) else {
            return;
        };
        let (width, height) = (self.width.get(), self.height.get());
        if count == u32::from(width) * u32::from(height) && count != 0 {
            out.reserve(count as usize);
            for y in 1..=height {
                out.extend(tile_id(1, y, z)..=tile_id(width, y, z));
            }
            return;
        }
        for y in 1..=height {
            for x in 1..=width {
                let id = tile_id(x, y, z);
                if level.area(id) == area {
                    out.push(id);
                }
            }
        }
    }
    pub(crate) fn area_tile_count(&self, area: u32, z: u16) -> u32 {
        z.checked_sub(1)
            .and_then(|i| {
                self.levels
                    .borrow()
                    .get(i as usize)?
                    .area_counts
                    .get(&area)
                    .copied()
            })
            .unwrap_or(0)
    }

    /// Invoke `hit` for every lighting page `(px, py, z)` (covering 1-based tiles
    /// `px*side .. px*side + side - 1`) that contains at least one tile of `area`.
    pub(crate) fn visit_area_pages(
        &self,
        area: u32,
        side: i32,
        pages: impl IntoIterator<Item = (i32, i32, i32)>,
        mut hit: impl FnMut((i32, i32, i32)),
    ) {
        let levels = self.levels.borrow();
        let (w, h) = (i32::from(self.width.get()), i32::from(self.height.get()));
        if w == 0 || h == 0 || side <= 0 {
            return;
        }
        // Quick exit when `area` owns no tiles on any level.
        if !levels.iter().any(|l| l.area_counts.get(&area).copied().unwrap_or(0) != 0) {
            return;
        }
        for key @ (px, py, z) in pages {
            if z < 1 {
                continue;
            }
            let Some(level) = levels.get((z - 1) as usize) else {
                continue;
            };
            let count = level.area_counts.get(&area).copied().unwrap_or(0);
            if count == 0 {
                continue;
            }
            let x0 = (px * side).max(1);
            let y0 = (py * side).max(1);
            let x1 = (px * side + side - 1).min(w);
            let y1 = (py * side + side - 1).min(h);
            if x0 > x1 || y0 > y1 {
                continue;
            }
            if count == (w as u32) * (h as u32) {
                hit(key);
                continue;
            }
            let encoded = level.areas.indices.get(&area).copied();
            let has_overflow = !level.areas.overflow.is_empty();
            if encoded.is_none() && !has_overflow {
                continue;
            }
            let (x0, y0, x1, y1) = (x0 as u16, y0 as u16, x1 as u16, y1 as u16);
            let z_u16 = z as u16;
            let mut found = false;
            'chunks: for cy in (y0 - 1) / 16..=(y1 - 1) / 16 {
                let row_y0 = y0.max(cy * 16 + 1);
                let row_y1 = y1.min(cy * 16 + 16);
                for cx in (x0 - 1) / 16..=(x1 - 1) / 16 {
                    let ckey = cy * 64 + cx;
                    match level.chunks.get(ckey) {
                        None => {
                            let a = level.uniform.area;
                            if a != u16::MAX {
                                if encoded == Some(a) {
                                    found = true;
                                    break 'chunks;
                                }
                            } else if has_overflow {
                                let col_x0 = x0.max(cx * 16 + 1);
                                let col_x1 = x1.min(cx * 16 + 16);
                                for y in row_y0..=row_y1 {
                                    for x in col_x0..=col_x1 {
                                        if level.areas.overflow.get(&tile_id(x, y, z_u16)) == Some(&area) {
                                            found = true;
                                            break 'chunks;
                                        }
                                    }
                                }
                            }
                        }
                        Some(Chunk::Uniform(cell)) => {
                            let a = cell.area;
                            if a != u16::MAX {
                                if encoded == Some(a) {
                                    found = true;
                                    break 'chunks;
                                }
                            } else if has_overflow {
                                let col_x0 = x0.max(cx * 16 + 1);
                                let col_x1 = x1.min(cx * 16 + 16);
                                for y in row_y0..=row_y1 {
                                    for x in col_x0..=col_x1 {
                                        if level.areas.overflow.get(&tile_id(x, y, z_u16)) == Some(&area) {
                                            found = true;
                                            break 'chunks;
                                        }
                                    }
                                }
                            }
                        }
                        Some(Chunk::Dense(cells)) => {
                            let col_x0 = x0.max(cx * 16 + 1);
                            let col_x1 = x1.min(cx * 16 + 16);
                            for y in row_y0..=row_y1 {
                                let row_off = usize::from((y - 1) & 15) * 16;
                                for x in col_x0..=col_x1 {
                                    let a = cells[row_off + usize::from((x - 1) & 15)].area;
                                    if a != u16::MAX {
                                        if encoded == Some(a) {
                                            found = true;
                                            break 'chunks;
                                        }
                                    } else if has_overflow
                                        && level.areas.overflow.get(&tile_id(x, y, z_u16)) == Some(&area)
                                    {
                                        found = true;
                                        break 'chunks;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if found {
                hit(key);
            }
        }
    }

    pub(crate) fn clear_area(&self, area: u32) {
        let depth = self.dims().2;
        let mut row = Vec::new();
        for z in 1..=depth {
            if self.area_tile_count(area, z) == 0 {
                continue;
            }
            self.area_tiles(area, z, &mut row);
            for &tile in &row {
                self.set_area(tile, NONE);
            }
        }
    }

    pub(crate) fn find_fields_on_tile(&self, id: u32, targets: &[Val], out: &mut Vec<(u32, u32)>) {
        if targets.is_empty() {
            return;
        }
        let Some(zi) = self.level(id) else {
            return;
        };
        let levels = self.levels.borrow();
        let Some(level) = levels.get(zi) else {
            return;
        };
        let class = level.class(id);
        if class == crate::DELETED_CLASS {
            return;
        }
        if let Some(fields) = level.fields.get(&id) {
            for (field, value) in fields.entries() {
                if targets.contains(&value) {
                    out.push((id, field));
                }
            }
        }
        if self.bindings.class_has(class) {
            self.bindings.entries(id, class, |m, v| {
                if targets.contains(&v) {
                    out.push((id, m.field));
                }
            });
        }
    }

    pub(crate) fn find_field_holders(&self, targets: &[Val], out: &mut Vec<(u32, u32)>) {
        if targets.is_empty() {
            return;
        }
        self.find_field_holders_matching(|v| targets.contains(&v), out);
    }

    pub(crate) fn find_field_holders_matching(
        &self,
        pred: impl Fn(Val) -> bool,
        out: &mut Vec<(u32, u32)>,
    ) {
        let levels = self.levels.borrow();
        for level in levels.iter() {
            for (&tile, fields) in &level.fields {
                for (field, value) in fields.entries() {
                    if pred(value) {
                        out.push((tile, field));
                    }
                }
            }
        }
    }

    pub(crate) fn scrub_image_rows_at(&self, indices: &[u32], targets: &[Val]) {
        if indices.is_empty() || targets.is_empty() {
            return;
        }
        let mut images = self.images.borrow_mut();
        for &idx in indices {
            if let Some(row) = images.get_mut(idx as usize) {
                for (_, value) in &mut row.values {
                    if targets.contains(value) {
                        let old = std::mem::replace(value, Val::null());
                        counted::track_remove(&self.counts, old);
                    }
                }
            }
        }
    }

    pub(crate) fn scrub_image_rows(&self, targets: &[Val]) {
        if targets.is_empty() {
            return;
        }
        self.scrub_image_rows_matching(|v| targets.contains(&v));
    }

    pub(crate) fn scrub_image_rows_matching(&self, pred: impl Fn(Val) -> bool) {
        let mut images = self.images.borrow_mut();
        for row in images.iter_mut() {
            for (_, value) in &mut row.values {
                if pred(*value) {
                    let old = std::mem::replace(value, Val::null());
                    counted::track_remove(&self.counts, old);
                }
            }
        }
    }
    pub(crate) fn first_in_area(&self, area: u32) -> Option<u32> {
        for (zi, level) in self.levels.borrow_mut().iter_mut().enumerate() {
            if !level.area_counts.contains_key(&area) {
                continue;
            }
            if let Some(&id) = level.first.get(&area) {
                return Some(id);
            }
            for y in 1..=self.height.get() {
                for x in 1..=self.width.get() {
                    let id = tile_id(x, y, zi as u16 + 1);
                    if level.area(id) == area {
                        level.first.insert(area, id);
                        return Some(id);
                    }
                }
            }
        }
        None
    }
    pub(crate) fn area_members(&self, area: u32) -> Vec<u32> {
        let mut members = Vec::new();
        let mut row = Vec::new();
        for z in 1..=self.dims().2 {
            self.area_tiles(area, z, &mut row);
            let levels = self.levels.borrow();
            let level = &levels[z as usize - 1];
            for &id in &row {
                let sequence = level.arrival(id).expect("live mapped member has a creation range");
                members.push((sequence, id));
            }
        }
        members.sort_unstable();
        members.into_iter().map(|(_, id)| id).collect()
    }
    pub(crate) fn move_member(&self, id: u32, arriving: bool) {
        let Some(zi) = self.level(id) else { return };
        let count = {
            let levels = self.levels.borrow();
            let Some(level) = levels.get(zi) else { return };
            if level.class(id) == DELETED_CLASS {
                return;
            }
            level.movable_counts.get(&id).copied().unwrap_or(0)
        };
        self.set_movables(
            id,
            if arriving {
                count + 1
            } else {
                count.saturating_sub(1)
            },
        );
    }
    pub(crate) fn set_movables(&self, id: u32, n: u32) {
        self.band_watch.write(id);
        let Some(zi) = self.level(id) else { return };
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(zi) else {
            return;
        };
        let (chunk, index) = slot(id);
        let old = level.movable_counts.remove(&id).unwrap_or(0);
        if n != 0 {
            level.movable_counts.insert(id, n);
        }
        let total = level.chunk_movables.entry(chunk).or_default();
        *total = *total - old + n;
        if *total == 0 {
            level.chunk_movables.remove(&chunk);
        }
        let mut cell = level.cell(id);
        cell.flags = (cell.flags & !F_CONTENTS) | if n > 0 { F_CONTENTS } else { 0 };
        // The frozen field visitor never reads F_CONTENTS. All field,
        // binding, class, area and image writes retain their invalidation.
        level.store_cell(chunk, index, cell);
    }
    pub(crate) fn movables_in(&self, z: u16, x: u16, y: u16, w: u16, h: u16) -> u32 {
        let levels = self.levels.borrow();
        let Some(level) = z.checked_sub(1).and_then(|i| levels.get(i as usize)) else {
            return 0;
        };
        let mut count = 0;
        let right = x.saturating_add(w);
        let top = y.saturating_add(h);
        for (&chunk, &n) in &level.chunk_movables {
            let left = (chunk % 64) * 16 + 1;
            let bottom = (chunk / 64) * 16 + 1;
            if left >= x && bottom >= y && left + 16 <= right && bottom + 16 <= top {
                count += n;
            } else {
                for cy in bottom.max(y)..(bottom + 16).min(top) {
                    for cx in left.max(x)..(left + 16).min(right) {
                        count += level
                            .movable_counts
                            .get(&tile_id(cx, cy, z))
                            .copied()
                            .unwrap_or(0);
                    }
                }
            }
        }
        count
    }
    /// Check a validated rectangle without constructing a DM list of every turf.
    pub(crate) fn matches_pristine(&self, rect: Rect, proto: Proto) -> bool {
        let levels = self.levels.borrow();
        let level = &levels[usize::from(rect.z) - 1];
        let flags = self.flags(proto.class);
        if !level.classes.overflow.is_empty() || !level.areas.overflow.is_empty() {
            let matches = |id, cell: Cell| {
                cell.flags == flags
                    && cell.image == 0
                    && cell.look == 0
                    && level.classes.decode(id, cell.class) == proto.class
                    && level.areas.decode(id, cell.area) == proto.area
            };
            if level.chunks.0.iter().all(Option::is_none) {
                return matches(tile_id(rect.x, rect.y, rect.z), level.uniform);
            }
            return rect.ids().all(|id| matches(id, level.cell(id)));
        }
        let (Some(&want_class), Some(&want_area)) = (
            level.classes.indices.get(&proto.class),
            level.areas.indices.get(&proto.area),
        ) else {
            return false;
        };
        let want = Cell {
            class: want_class,
            area: want_area,
            image: 0,
            look: 0,
            flags,
        };
        if level.chunks.0.iter().all(Option::is_none) {
            return level.uniform == want;
        }
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        for cy in bottom / 16..top.div_ceil(16) {
            let y0 = usize::from(bottom.saturating_sub(cy * 16));
            let y1 = usize::from((top - cy * 16).min(16));
            for cx in left / 16..right.div_ceil(16) {
                let x0 = usize::from(left.saturating_sub(cx * 16));
                let x1 = usize::from((right - cx * 16).min(16));
                match level.chunks.get(cy * 64 + cx) {
                    None => {
                        if level.uniform != want {
                            return false;
                        }
                    }
                    Some(Chunk::Uniform(c)) => {
                        if *c != want {
                            return false;
                        }
                    }
                    Some(Chunk::Dense(cells)) => {
                        for y in y0..y1 {
                            for x in x0..x1 {
                                if cells[y * 16 + x] != want {
                                    return false;
                                }
                            }
                        }
                    }
                }
            }
        }
        true
    }

    /// Distinct live area ids present inside `rect`, in sorted order.
    pub(crate) fn areas_in(&self, rect: Rect) -> Vec<u32> {
        let levels = self.levels.borrow();
        let level = &levels[usize::from(rect.z) - 1];
        if (rect.x, rect.y, rect.w, rect.h) == (1, 1, self.width.get(), self.height.get()) {
            let mut out: Vec<u32> = level
                .area_counts
                .keys()
                .copied()
                .filter(|&a| a != NONE)
                .collect();
            out.sort_unstable();
            return out;
        }
        if !level.areas.overflow.is_empty() {
            return rect
                .ids()
                .map(|id| level.area(id))
                .filter(|&a| a != NONE)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
        }
        let mut seen = vec![false; level.areas.ids.len()];
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        for cy in bottom / 16..top.div_ceil(16) {
            let y0 = usize::from(bottom.saturating_sub(cy * 16));
            let y1 = usize::from((top - cy * 16).min(16));
            for cx in left / 16..right.div_ceil(16) {
                let x0 = usize::from(left.saturating_sub(cx * 16));
                let x1 = usize::from((right - cx * 16).min(16));
                match level.chunks.get(cy * 64 + cx) {
                    None => seen[usize::from(level.uniform.area)] = true,
                    Some(Chunk::Uniform(c)) => seen[usize::from(c.area)] = true,
                    Some(Chunk::Dense(cells)) => {
                        for y in y0..y1 {
                            for x in x0..x1 {
                                seen[usize::from(cells[y * 16 + x].area)] = true;
                            }
                        }
                    }
                }
            }
        }
        let mut out: Vec<u32> = seen
            .into_iter()
            .enumerate()
            .filter_map(|(i, hit)| hit.then(|| level.areas.ids[i]).filter(|&a| a != NONE))
            .collect();
        out.sort_unstable();
        out
    }

    /// True when every coordinate in `strip` (a horizontal slice of `op_rect`)
    /// carries the exact creation serial recorded in `births` with no per-tile overrides.
    pub(crate) fn births_match(
        &self,
        strip: Rect,
        births: &crate::engine::level::bands::Births,
        op_rect: Rect,
    ) -> bool {
        if strip.z != op_rect.z || strip.x != op_rect.x || strip.w != op_rect.w {
            return false;
        }
        let levels = self.levels.borrow();
        let level = &levels[usize::from(strip.z) - 1];
        if !level.creation.is_empty() {
            let area = usize::from(strip.w) * usize::from(strip.h);
            let has_override = if level.creation.len() < area {
                level.creation.keys().any(|&id| strip.contains(id))
            } else {
                strip.ids().any(|id| level.creation.contains_key(&id))
            };
            if has_override {
                return false;
            }
        }
        let width = usize::from(op_rect.w);
        for y in strip.y..strip.y + strip.h {
            let row_start = usize::from(y - op_rect.y) * width;
            let row_end = row_start + width;
            let mut pos = row_start;
            while pos < row_end {
                let Some((b_start, b_end, b_first)) = births.range_at(pos) else {
                    return false;
                };
                let Some(want_first) = b_first.checked_add((pos - b_start) as u32) else {
                    return false;
                };
                let x = strip.x + (pos - row_start) as u16;
                let Some((idx, range)) = level
                    .births
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, r)| (r.left..=r.right).contains(&x) && (r.bottom..=r.top).contains(&y))
                else {
                    return false;
                };
                let Some(off) = range.offset(x, y) else {
                    return false;
                };
                if range.first.saturating_add(off) != want_first {
                    return false;
                }
                let mut sub_end = row_end
                    .min(b_end)
                    .min(row_start + usize::from(range.right - strip.x + 1));
                let cur_x_end = x + (sub_end - pos) as u16;
                for later in &level.births[idx + 1..] {
                    if (later.bottom..=later.top).contains(&y)
                        && later.right >= x
                        && later.left < cur_x_end
                    {
                        if later.left <= x {
                            return false;
                        }
                        sub_end = sub_end.min(row_start + usize::from(later.left - strip.x));
                    }
                }
                let span = (sub_end - pos) as u32;
                if want_first.checked_add(span - 1).is_none()
                    || range.first.checked_add(off + span - 1).is_none()
                {
                    return false;
                }
                pos = sub_end;
            }
        }
        true
    }

    /// Visit tiles in `rect` whose class satisfies `interesting(class)` using chunks.
    pub(crate) fn visit_class_obligations(
        &self,
        rect: Rect,
        mut interesting: impl FnMut(u32) -> bool,
        mut visit: impl FnMut(u32, u32),
    ) {
        let levels = self.levels.borrow();
        let level = &levels[usize::from(rect.z) - 1];
        let mut flags = vec![false; level.classes.ids.len()];
        let mut any = false;
        for (i, &c) in level.classes.ids.iter().enumerate() {
            if c != DELETED_CLASS && interesting(c) {
                flags[i] = true;
                any = true;
            }
        }
        if !level.classes.overflow.is_empty() {
            for id in rect.ids() {
                let c = level.class(id);
                if c != DELETED_CLASS && interesting(c) {
                    visit(id, c);
                }
            }
            return;
        }
        if !any {
            return;
        }
        let (left, bottom) = (rect.x - 1, rect.y - 1);
        let (right, top) = (left + rect.w, bottom + rect.h);
        for cy in bottom / 16..top.div_ceil(16) {
            let y0 = bottom.saturating_sub(cy * 16);
            let y1 = (top - cy * 16).min(16);
            for cx in left / 16..right.div_ceil(16) {
                let x0 = left.saturating_sub(cx * 16);
                let x1 = (right - cx * 16).min(16);
                match level.chunks.get(cy * 64 + cx) {
                    None => {
                        let ci = usize::from(level.uniform.class);
                        if flags[ci] {
                            let c = level.classes.ids[ci];
                            for y in y0..y1 {
                                for x in x0..x1 {
                                    visit(tile_id(cx * 16 + x + 1, cy * 16 + y + 1, rect.z), c);
                                }
                            }
                        }
                    }
                    Some(Chunk::Uniform(cell)) => {
                        let ci = usize::from(cell.class);
                        if flags[ci] {
                            let c = level.classes.ids[ci];
                            for y in y0..y1 {
                                for x in x0..x1 {
                                    visit(tile_id(cx * 16 + x + 1, cy * 16 + y + 1, rect.z), c);
                                }
                            }
                        }
                    }
                    Some(Chunk::Dense(cells)) => {
                        for y in y0..y1 {
                            for x in x0..x1 {
                                let ci = usize::from(cells[usize::from(y) * 16 + usize::from(x)].class);
                                if flags[ci] {
                                    visit(
                                        tile_id(cx * 16 + x + 1, cy * 16 + y + 1, rect.z),
                                        level.classes.ids[ci],
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Tiles in `rect`, in row-major order, where `wanted` accepts the value of any of
    /// `fields`. Reads nothing for a tile whose class, image and stored fields rule it
    /// out, so scanning installed terrain costs one look at each cell.
    /// `default` gives a class's declared value. Engine-computed variables are not covered.
    pub(crate) fn tiles_with_value(
        &self,
        rect: Rect,
        fields: &[u32],
        default: impl Fn(u32, u32) -> Option<Val>,
        wanted: impl Fn(u32, Val) -> bool,
    ) -> Vec<u32> {
        let levels = self.levels.borrow();
        let level = &levels[usize::from(rect.z) - 1];
        // A bound variable lives in a column, which only a read of the tile can see.
        let class_may = |class: u32| {
            class != DELETED_CLASS
                && fields.iter().any(|&f| {
                    self.bindings.member(class, f).is_some()
                        || default(class, f).is_some_and(|v| wanted(f, v))
                })
        };
        let image_may: Vec<bool> = std::iter::once(false)
            .chain(self.images.borrow().iter().map(|row| {
                fields.iter().any(|&f| row.value(f).is_some_and(|v| wanted(f, v)))
            }))
            .collect();
        let mut out = Vec::new();
        if level.classes.overflow.is_empty() {
            let class_may: Vec<bool> = level.classes.ids.iter().map(|&c| class_may(c)).collect();
            let may = |cell: Cell| {
                class_may[usize::from(cell.class)] || image_may[usize::from(cell.image)]
            };
            let (left, bottom) = (rect.x - 1, rect.y - 1);
            let (right, top) = (left + rect.w, bottom + rect.h);
            for cy in bottom / 16..top.div_ceil(16) {
                let y0 = bottom.saturating_sub(cy * 16);
                let y1 = (top - cy * 16).min(16);
                for cx in left / 16..right.div_ceil(16) {
                    let x0 = left.saturating_sub(cx * 16);
                    let x1 = (right - cx * 16).min(16);
                    let chunk = level.chunks.get(cy * 64 + cx);
                    if !matches!(chunk, Some(Chunk::Dense(_)))
                        && !may(chunk.map_or(level.uniform, |c| c.read(0)))
                    {
                        continue;
                    }
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let i = usize::from(y) * 16 + usize::from(x);
                            if may(chunk.map_or(level.uniform, |c| c.read(i))) {
                                out.push(tile_id(cx * 16 + x + 1, cy * 16 + y + 1, rect.z));
                            }
                        }
                    }
                }
            }
        } else {
            out.extend(rect.ids().filter(|&id| {
                class_may(level.class(id)) || image_may[usize::from(level.cell(id).image)]
            }));
        }
        let stored = |row: &Fields| {
            fields.iter().any(|f| row.get(f).is_some_and(|&v| wanted(*f, v)))
        };
        if usize::from(rect.w) * usize::from(rect.h) <= level.fields.len() {
            out.extend(rect.ids().filter(|id| level.fields.get(id).is_some_and(stored)));
        } else {
            out.extend(
                level.fields.iter().filter(|&(&id, row)| rect.contains(id) && stored(row)).map(|(&id, _)| id),
            );
        }
        out.sort_unstable();
        out.dedup();
        // A stored value hides the image's, and the image's hides the class's.
        out.retain(|&id| {
            let cell = level.cell(id);
            let class = level.classes.decode(id, cell.class);
            class != DELETED_CLASS
                && fields.iter().any(|&f| {
                    self.own_in_cell(level, id, cell, class, f)
                        .or_else(|| default(class, f))
                        .is_some_and(|v| wanted(f, v))
                })
        });
        out
    }

    /// Visit unbound sparse field entries on tiles inside `rect`.
    pub(crate) fn visit_unbound_fields(
        &self,
        rect: Rect,
        mut visit: impl FnMut(u32, u32, u32, Val),
    ) {
        let levels = self.levels.borrow();
        let level = &levels[usize::from(rect.z) - 1];
        if level.fields.is_empty() {
            return;
        }
        let area = usize::from(rect.w) * usize::from(rect.h);
        if area <= level.fields.len() {
            for id in rect.ids() {
                if let Some(row) = level.fields.get(&id) {
                    let class = level.class(id);
                    if class != DELETED_CLASS {
                        for (f, v) in row.entries() {
                            visit(id, class, f, v);
                        }
                    }
                }
            }
        } else {
            for (&id, row) in &level.fields {
                if rect.contains(id) {
                    let class = level.class(id);
                    if class != DELETED_CLASS {
                        for (f, v) in row.entries() {
                            visit(id, class, f, v);
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn any_image_has_field(&self, mut predicate: impl FnMut(u32) -> bool) -> bool {
        self.images
            .borrow()
            .iter()
            .any(|row| row.values.iter().any(|&(f, _)| predicate(f)))
    }
    /// Occupied turf locations in row-major order, scoped to a validated rectangle.
    pub(crate) fn occupied_tiles_in(&self, rect: Rect) -> Vec<u32> {
        let levels = self.levels.borrow();
        let occupied = &levels[usize::from(rect.z) - 1].movable_counts;
        if usize::from(rect.w) * usize::from(rect.h) <= occupied.len() {
            return rect.ids().filter(|id| occupied.contains_key(id)).collect();
        }
        let mut ids: Vec<_> = occupied.keys().copied().filter(|&id| rect.contains(id)).collect();
        ids.sort_unstable();
        ids
    }
    fn listeners(level: &Level, rect: Rect) -> impl Iterator<Item=(u32,u32)> + '_ {
        (rect.y..rect.y+rect.h).flat_map(move |y| {
            let first = tile_id(rect.x,y,rect.z);
            let last = first+u32::from(rect.w-1);
            level.listeners.range((first,0)..=(last,u32::MAX)).copied()
        })
    }
    pub(crate) fn listener_owners(&self, rect: Rect, fields: &[u32]) -> Vec<u32> {
        if fields.iter().all(|f| self.listener_fields.contains(f)) {
            let levels = self.levels.borrow();
            let mut ids = Self::listeners(&levels[usize::from(rect.z-1)],rect).map(|p| p.0).collect::<Vec<_>>();
            ids.dedup();
            return ids;
        }
        // Small embedders can introduce a dynamic field after creating their map.
        let mut ids = Vec::new();
        self.touched_in(rect.z,rect.x,rect.y,rect.w,rect.h,&mut ids);
        ids
    }
    /// Exclude engine columns (including the materialized air adjacency list).
    /// Game lighting, signals, components and active-atmos flags live in fields.
    pub(crate) fn unbound_fields_in(&self, rect: Rect, out: &mut Vec<u32>) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = levels.get(usize::from(rect.z) - 1) {
            if usize::from(rect.w) * usize::from(rect.h) <= level.fields.capacity() {
                out.extend(rect.ids().filter(|id| level.fields.contains_key(id)));
            } else {
                out.extend(level.fields.keys().copied().filter(|&id| rect.contains(id)));
                out.sort_unstable();
            }
        }
    }
    /// Collect only tiles in `rect` whose unbound field list contains at least
    /// one `(field, val)` pair matching `pred`. Avoids touching hundreds of
    /// thousands of tiles that only carry overlays, baseturfs, or air fields.
    pub(crate) fn unbound_fields_matching(
        &self,
        rect: Rect,
        mut pred: impl FnMut(u32, Val) -> bool,
        out: &mut Vec<u32>,
    ) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = levels.get(usize::from(rect.z) - 1) {
            if usize::from(rect.w) * usize::from(rect.h) <= level.fields.capacity() {
                for id in rect.ids() {
                    if let Some(fields) = level.fields.get(&id)
                        && fields.entries().any(|(f, v)| pred(f, v))
                    {
                        out.push(id);
                    }
                }
            } else {
                for (&id, fields) in level.fields.iter() {
                    if rect.contains(id) && fields.entries().any(|(f, v)| pred(f, v)) {
                        out.push(id);
                    }
                }
                out.sort_unstable();
            }
        }
    }
    pub(crate) fn touched_in(&self, z: u16, x: u16, y: u16, w: u16, h: u16, out: &mut Vec<u32>) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = z.checked_sub(1).and_then(|i| levels.get(i as usize)) {
            if self.bindings.active() || level.fields.len() > usize::from(w)*usize::from(h) {
                // F_OWN covers both representations. Visit each coordinate once
                // even when all planet columns are populated.
                let right = x.saturating_add(w).min(self.width.get() + 1);
                let top = y.saturating_add(h).min(self.height.get() + 1);
                for cy in y.max(1)..top {
                    for cx in x.max(1)..right {
                        let id = tile_id(cx, cy, z);
                        if level.cell(id).flags & F_OWN != 0 { out.push(id); }
                    }
                }
                return;
            }
            out.extend(level.fields.keys().copied().filter(|&id| {
                let (cx, cy, _) = tile_xyz(id);
                (x..x.saturating_add(w)).contains(&cx) && (y..y.saturating_add(h)).contains(&cy)
            }));
            out.sort_unstable();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacting_a_chunk_range_preserves_neighbours_and_frees_empty_rows() {
        let mut chunks = ChunkRows::default();
        let default = Cell::default();
        let special = Cell { area: 7, ..default };
        *chunks.slot_mut(63) = Some(Chunk::Uniform(special));
        *chunks.slot_mut(4094) = Some(Chunk::Uniform(special));
        *chunks.slot_mut(4095) = Some(Chunk::Dense(Box::new([default; 256])));
        chunks.compact(63, 63, 63, 63, default);
        assert!(chunks.get(4095).is_none());
        assert_eq!(chunks.get(4094).unwrap().read(0), special);
        chunks.compact(62, 63, 62, 63, special);
        assert!(chunks.0[63].is_none());
        assert_eq!(chunks.get(63).unwrap().read(255), special);
    }
    fn map() -> TileMap {
        let map = TileMap::new(
            2,
            3,
            4,
            vec![0, F_DENSE, F_OPAQUE],
            Default::default(),
            Rc::new(Counter::new(1)),
        );
        map.resize_xy(33, 20);
        map.grow_z(2, Proto { class: 1, area: 7 });
        map
    }
    #[test]
    fn tile_handles_round_trip_at_bit_boundaries() {
        assert!(!is_tile(TILE_BASE - 1));
        for z in [1, 2, 1024, 2048] {
            for y in [1, 16, 17, 1024] {
                for x in [1, 16, 17, 1024] {
                    let id = tile_id(x, y, z);
                    assert!(is_tile(id));
                    assert_eq!(tile_xyz(id), (x, y, z));
                }
            }
        }
        assert_eq!(tile_id(1, 1, 1), TILE_BASE);
        assert_eq!(tile_id(1024, 1024, 2048), u32::MAX);
    }
    #[test]
    fn cold_rectangle_checks_class_area_fields_and_occupancy_at_the_far_edge() {
        let map = map();
        let rect = Rect { z: 1, x: 15, y: 14, w: 6, h: 5 };
        let proto = Proto { class: 1, area: 7 };
        let inside = tile_id(20, 18, 1);
        assert!(map.matches_pristine(rect, proto));
        assert!(!map.matches_pristine(rect, Proto { class: 1, area: 8 }));
        let mut members = Vec::new();
        map.area_tiles(7, 1, &mut members);
        let all: Vec<_> = (1..=20).flat_map(|y| (1..=33).map(move |x| tile_id(x, y, 1))).collect();
        assert_eq!(members, all);
        map.set_movables(tile_id(21, 18, 1), 1);
        assert!(map.matches_pristine(rect, proto));
        map.set_movables(inside, 1);
        assert!(!map.matches_pristine(rect, proto));
        map.set_movables(inside, 0);
        map.set_own(inside, 11, Val::num(1.));
        assert!(!map.matches_pristine(rect, proto));
        map.install(inside, Proto { class: 2, area: 7 });
        assert!(!map.matches_pristine(rect, proto));
        map.install(inside, Proto { class: 1, area: 8 });
        assert!(!map.matches_pristine(rect, proto));
        map.area_tiles(7, 1, &mut members);
        assert_eq!(members, all.into_iter().filter(|&id| id != inside).collect::<Vec<_>>());
        map.install(inside, proto);
        assert!(map.matches_pristine(rect, proto));
    }
    #[test]
    fn tiles_with_a_value_are_the_ones_a_read_of_every_tile_finds() {
        let map = map();
        let default = |class: u32, field: u32| match (class, field) {
            (2, 21) => Some(Val::num(1.)),
            (_, 23) => Some(Val::num(5.)),
            _ => None,
        };
        // 21 and 22 count when set, 23 when its 8 bit is on.
        let wanted = |field: u32, v: Val| {
            if field == 23 { v.as_f32() as i64 & 8 != 0 } else { v.truthy() }
        };
        let fields = [21, 22, 23];
        let check = |rect: Rect| {
            let found = map.tiles_with_value(rect, &fields, default, wanted);
            let read: Vec<u32> = rect
                .ids()
                .filter(|&id| {
                    let class = map.class_of(id);
                    class.is_some_and(|class| {
                        fields.iter().any(|&f| {
                            map.own(id, f).or_else(|| default(class, f)).is_some_and(|v| wanted(f, v))
                        })
                    })
                })
                .collect();
            assert_eq!(found, read, "{rect:?}");
            found.len()
        };
        let whole = Rect { z: 1, x: 1, y: 1, w: 33, h: 20 };
        let inner = Rect { z: 1, x: 3, y: 2, w: 20, h: 17 };
        assert_eq!(check(whole), 0);
        // A class that has it, in one tile and over a whole chunk.
        map.install(tile_id(33, 20, 1), Proto { class: 2, area: 7 });
        for y in 1..=16 {
            for x in 1..=16 {
                map.install(tile_id(x, y, 1), Proto { class: 2, area: 7 });
            }
        }
        assert_eq!(check(whole), 257);
        assert_eq!(check(inner), 14 * 15);
        // A stored value turns it off there, and on elsewhere. Another variable does neither.
        map.set_own(tile_id(5, 5, 1), 21, Val::null());
        map.set_own(tile_id(20, 5, 1), 22, Val::num(3.));
        map.set_own(tile_id(21, 5, 1), 24, Val::num(3.));
        map.set_own(tile_id(22, 5, 1), 23, Val::num(12.));
        map.set_own(tile_id(23, 5, 1), 23, Val::num(7.));
        assert_eq!(check(whole), 258);
        assert_eq!(check(inner), 14 * 15 + 1);
        // An image that has it, a tile that hides it, and an erased tile.
        let image = map.define_image(1, vec![(22, Val::num(7.))], HashMap::new()).unwrap();
        let cells = vec![Cell { image, ..Default::default() }; 12];
        let key = LookKey { class: 1, image, junction: 0, variant: 0 };
        map.replace_rect(
            Rect { z: 1, x: 18, y: 10, w: 4, h: 3 },
            Proto { class: 1, area: 7 },
            Some((&cells, &[1], &[7], &[key])),
        );
        map.set_own(tile_id(19, 11, 1), 22, Val::num(0.));
        assert_eq!(check(whole), 258 + 11);
        map.erase(tile_id(33, 20, 1));
        assert_eq!(check(whole), 257 + 11);
        // More rows than tiles in the rectangle takes the other lookup.
        for x in 1..=33 {
            map.set_own(tile_id(x, 19, 1), 24, Val::num(1.));
        }
        map.set_own(tile_id(30, 19, 1), 21, Val::num(1.));
        assert_eq!(check(Rect { z: 1, x: 25, y: 18, w: 9, h: 2 }), 1);
        assert_eq!(check(Rect { z: 2, ..whole }), 0);
    }
    #[test]
    fn rectangle_releases_only_its_own_edges_and_compacts_the_plane() {
        let map = map();
        let rect = Rect {
            z: 1,
            x: 15,
            y: 14,
            w: 6,
            h: 5,
        };
        let inside = tile_id(16, 16, 1);
        let outside = tile_id(14, 16, 1);
        let stamp = map.created_seq(outside);
        for id in [inside, outside] {
            map.set_own(id, 11, Val::object(19));
        }
        let image = map
            .define_image(
                2,
                vec![(12, Val::num(7.))],
                HashMap::from([(15, 12)]),
            )
            .unwrap();
        let cells = vec![
            Cell {
                image,
                ..Default::default()
            };
            30
        ];
        let key = LookKey {
            class: 2,
            image,
            junction: 0,
            variant: 0,
        };
        map.replace_rect(
            rect,
            Proto { class: 1, area: 7 },
            Some((&cells, &[2], &[42], &[key])),
        );
        assert_eq!(map.counts.borrow().object(19), 1);
        assert_eq!(map.own(inside, 12), Some(Val::num(7.)));
        assert_eq!(map.look(inside), Some(key));
        assert_eq!(map.created_seq(outside), stamp);
        assert_eq!(map.area_tile_count(42, 1), 30);
        assert_eq!(map.area_tile_count(7, 1), 630);
        map.set_own(inside, 15, Val::null());
        assert_eq!(map.own(inside, 12), Some(Val::null()));
        map.invalidate_look(inside);
        assert_eq!(map.look(inside), None);
        map.unset(inside, 12);
        assert_eq!(map.own(inside, 12), Some(Val::num(7.)));
        let full = Rect {
            z: 1,
            x: 1,
            y: 1,
            w: 33,
            h: 20,
        };
        assert!(map.replace_rect(full, Proto { class: 1, area: 7 }, None) > 0);
        assert_eq!(map.levels.borrow()[0].chunks.len(), 0);
        assert_eq!(map.counts.borrow().object(19), 0);
        assert_eq!(map.own(inside, 12), None);
        assert_eq!(map.area_tile_count(7, 1), 660);
    }
    #[test]
    fn creation_stamps_distinguish_replacements_and_recycled_coordinates() {
        let map = map();
        let kept = tile_id(1, 1, 1);
        let stamp = map.created_seq(kept);
        assert_ne!(stamp, 0);
        let edge = tile_id(33, 1, 1);
        let before = map.created_seq(edge);
        for y in 1..=20 {
            for z in 1..=2 {
                map.erase(tile_id(33, y, z));
            }
        }
        map.resize_xy(32, 20);
        assert_eq!(map.created_seq(edge), 0);
        map.resize_xy(33, 20);
        map.install(edge, Proto { class: 2, area: 7 });
        assert!(map.created_seq(edge) > before);
        let before = map.created_seq(edge);
        map.set_class(edge, 2);
        assert!(map.created_seq(edge) > before);
        let upper = tile_id(1, 1, 2);
        let before = map.created_seq(upper);
        map.truncate_z(1);
        map.grow_z(2, Proto { class: 1, area: 7 });
        assert!(map.created_seq(upper) > before);
        assert_eq!(map.created_seq(kept), stamp);
    }

    #[test]
    fn tile_handles_never_allocate_collector_slots() {
        let mut counts = RefCounts::default();
        for id in [TILE_BASE, u32::MAX] {
            counts.add(Val::object(id));
            counts.remove(Val::object(id));
            assert_eq!(counts.object(id), 0);
        }
        let counts = RefCell::new(counts);
        counted::candidate(&counts, Val::object(u32::MAX));
        assert_eq!(counts.borrow().candidate_seq(), 0);
        assert_eq!(counts.borrow().memory_stats()["object_slots"], 0);
    }

    #[test]
    fn changing_membership_preserves_arrival_order_and_recomputes_first_tile() {
        let map = map();
        let a = tile_id(1, 1, 1);
        let b = tile_id(2, 1, 1);
        map.set_area(b, 42);
        assert_eq!(map.first_in_area(42), Some(b));
        map.set_area(a, 42);
        assert_eq!(map.area_members(42), vec![b, a]);
        assert_eq!(map.first_in_area(42), Some(a));
        map.set_area(a, 7);
        assert_eq!(map.first_in_area(42), Some(b));
        map.move_member(b, true);
        map.move_member(b, true);
        map.move_member(b, false);
        assert_eq!(map.movables_in(1, 1, 1, 16, 16), 1);
        map.erase(b);
        assert_eq!(map.movables_in(1, 1, 1, 16, 16), 0);
        assert_eq!(map.class_of(b), None);
        assert_eq!(map.first_in_area(42), None);
        map.resize_xy(34, 20);
        assert_eq!(map.area_tile_count(7, 1), 679);
        assert_eq!(map.class_of(tile_id(34, 20, 1)), Some(1));
        // A later strip joins after pre-existing members, including reparented ones.
        let members = map.area_members(7);
        let position = |needle| members.iter().position(|&id| id == needle).unwrap();
        assert!(position(a) < position(tile_id(34, 1, 1)));
    }

    #[test]
    fn uniform_growth_promotes_only_the_edited_chunk() {
        let map = map();
        let id = tile_id(17, 17, 2);
        assert_eq!(map.levels.borrow()[1].chunks.len(), 0);
        map.set_area(id, 42);
        assert_eq!(map.area_tile_count(7, 2), 659);
        assert_eq!(map.area_tile_count(42, 2), 1);
        let mut members = vec![0];
        map.area_tiles(42, 2, &mut members);
        assert_eq!(members, [id]);
        assert_eq!(map.levels.borrow()[1].chunks.len(), 1);
        assert_eq!(map.area_of(tile_id(18, 17, 2)), Some(7));
        assert_eq!(map.class_of(tile_id(34, 1, 1)), None);
        map.set_area(id, 7);
        map.compact_chunks();
        assert_eq!(map.levels.borrow()[1].chunks.len(), 0);
    }

    #[test]
    fn live_xy_growth_fills_only_new_strips_across_different_level_defaults() {
        let map = map();
        let space = Proto { class: 1, area: 7 };
        map.grow_z(3, EMPTY);
        let kept = tile_id(33, 20, 3);
        map.install(kept, Proto { class: 2, area: 11 });
        let kept_stamp = map.created_seq(kept);
        map.resize_xy_with_default(65, 37, Some(space));
        assert_eq!(map.created_seq(kept), kept_stamp);
        assert_eq!(map.area_of(kept), Some(11));
        assert_eq!(map.area_tile_count(11, 3), 1);
        assert_eq!(map.area_tile_count(7, 3), 65 * 37 - 33 * 20);
        assert_eq!(map.area_tile_count(7, 2), 65 * 37);
        assert_eq!(map.class_of(tile_id(32, 20, 3)), None);
        assert_eq!(map.levels.borrow()[1].chunks.len(), 0);
        let edge = tile_id(65, 35, 3);
        let stamp = map.created_seq(edge);
        assert!(stamp > kept_stamp);
        for z in 1..=3 {
            for y in 1..=37 {
                map.erase(tile_id(65, y, z));
            }
        }
        map.resize_xy(64, 37);
        map.resize_xy_with_default(65, 37, Some(space));
        assert!(map.created_seq(edge) > stamp);
        assert_eq!(map.class_of(edge), Some(1));
        assert_eq!(map.area_of(edge), Some(7));
        assert_eq!(map.area_tile_count(7, 3), 65 * 37 - 33 * 20);
        assert_eq!(map.class_of(kept), Some(2));
    }
    #[test]
    fn tile_fields_balance_edges_and_reset_on_replacement() {
        let map = map();
        let id = tile_id(16, 16, 1);
        let obj = Val::object(12);
        assert_eq!(map.own(id, 5), None);
        assert!(!map.has_own(id));
        assert_eq!(map.set_own(id, 5, obj), None);
        assert_eq!(map.counts.borrow().object(12), 1);
        assert_eq!(map.set_own(id, 5, Val::null()), Some(obj));
        assert_eq!(map.counts.borrow().object(12), 0);
        assert_eq!(map.own(id, 5), Some(Val::null()));
        map.set_own(id, 3, Val::num(0.0));
        assert_eq!(map.levels.borrow()[0].cell(id).flags, F_OWN);
        map.set_movables(id, 3);
        let mut scratch = vec![];
        map.touched_in(1, 15, 15, 2, 2, &mut scratch);
        assert_eq!(scratch, [id]);
        assert_eq!(map.movables_in(1, 1, 1, 16, 16), 3);
        assert_eq!(map.movables_in(1, 15, 15, 1, 1), 0);
        map.set_class(id, 2);
        assert_eq!(map.levels.borrow()[0].cell(id).flags, F_CONTENTS | F_OPAQUE);
        assert_eq!(map.area_of(id), Some(7));
        assert!(!map.has_own(id));
        map.touched_in(1, 1, 1, 33, 20, &mut scratch);
        assert!(scratch.is_empty());
    }

    #[test]
    fn new_turf_retires_only_earlier_owned_edges_before_its_area() {
        let map = map();
        let id = tile_id(2, 2, 1);
        let early = Val::object(10);
        let late = Val::object(11);
        let held_list = Val { tag: 0x28, data: 12 };
        for (field, value) in [(25, late), (19, held_list), (10, early), (11, Val::num(4.))] {
            map.set_own(id, field, value);
        }
        assert_eq!(map.replacement_prefix(id, 20), Some(vec![10, 19]));
        assert!(map.retire_before_area(id, 20));
        assert_eq!(map.counts.borrow().object(10), 0);
        assert_eq!(map.counts.borrow().list(12), 0);
        assert_eq!(map.counts.borrow().object(11), 1);
        let area = map.area_of(id);
        map.set_class(id, 2);
        assert_eq!(map.counts.borrow().object(11), 0);
        assert_eq!(map.area_of(id), area);
        assert!(!map.has_own(id));
    }

    #[test]
    fn find_field_holders_and_clear_area_scrub_tile_references() {
        let map = map();
        let t1 = tile_id(2, 2, 1);
        let t2 = tile_id(3, 2, 1);
        let target = Val::object(42);
        let keep = Val::object(43);
        map.set_own(t1, 15, target);
        map.set_own(t2, 15, keep);

        let mut holders = Vec::new();
        map.find_field_holders(&[target], &mut holders);
        assert_eq!(holders, vec![(t1, 15)]);
        for (tile, field) in holders {
            map.set_own(tile, field, Val::null());
        }
        assert_eq!(map.own(t1, 15), Some(Val::null()));
        assert_eq!(map.own(t2, 15), Some(keep));
        assert_eq!(map.counts.borrow().object(42), 0);

        assert_eq!(map.area_of(t1), Some(7));
        map.clear_area(7);
        assert_eq!(map.area_of(t1), None);
        assert_eq!(map.area_tile_count(7, 1), 0);
    }

    #[test]
    fn live_tile_count_tracks_all_mutations() {
        let map = map();
        let check = |map: &TileMap| {
            let scanned = map.ids().filter(|&id| map.class_of(id).is_some()).count();
            assert_eq!(map.live_tile_count(), scanned);
        };
        check(&map);
        map.erase(tile_id(2, 2, 1));
        map.erase(tile_id(33, 20, 2));
        check(&map);
        map.set_class(tile_id(2, 2, 1), 2);
        check(&map);
        map.erase(tile_id(3, 3, 1));
        map.install(tile_id(3, 3, 1), Proto { class: 1, area: 7 });
        check(&map);
        map.grow_z(3, EMPTY);
        check(&map);
        map.grow_z(4, Proto { class: 1, area: 7 });
        check(&map);
        map.resize_xy_with_default(35, 22, Some(Proto { class: 1, area: 7 }));
        check(&map);
        map.resize_xy(30, 18);
        check(&map);
        map.resize_xy(35, 22);
        check(&map);
        let look = LookKey { class: 1, image: 0, junction: 0, variant: 0 };
        let sub = Rect { z: 1, x: 2, y: 2, w: 4, h: 3 };
        let cells = vec![Cell { class: 0, area: 0, ..Cell::default() }; 12];
        map.replace_rect(sub, Proto { class: 1, area: 7 }, Some((&cells, &[DELETED_CLASS], &[7], &[look])));
        check(&map);
        map.replace_rect(sub, Proto { class: 1, area: 7 }, None);
        check(&map);
        let full = Rect { z: 3, x: 1, y: 1, w: 35, h: 22 };
        let full_cells: Vec<_> = (0..35 * 22)
            .map(|i| Cell { class: (i % 2) as u16, area: 0, ..Cell::default() })
            .collect();
        map.replace_rect(full, Proto { class: 1, area: 7 }, Some((&full_cells, &[1, DELETED_CLASS], &[7], &[look])));
        check(&map);
        map.compact_released_plane(full, Proto { class: 1, area: 7 }, 1);
        check(&map);
        map.truncate_z(2);
        check(&map);
    }

    #[test]
    fn tile_image_rows_index_and_overflow_scrub_correctly() {
        let map = map();
        let target = Val::object(50);
        let other = Val::object(51);

        // Exact Holder::TileImage path (define_image + specialize_image).
        let img1 = map.define_image(1, vec![(20, target)], HashMap::new()).unwrap();
        let img2 = map.specialize_image(img1, &[(21, other)]).unwrap();
        assert_eq!(map.counts.borrow().object(target.data), 2);
        let set = map.counts.borrow().holders_for(&[target]);
        assert!(set.overflow.is_empty());
        assert_eq!(set.images.len(), 2);
        map.scrub_image_rows_at(&set.images, &[target]);
        assert_eq!(map.counts.borrow().object(target.data), 0);
        assert_eq!(map.counts.borrow().object(other.data), 1);

        // Overflow path (>128 holders + TileImage sets overflow_tiles = true).
        let popular = Val::object(52);
        for h in 0..130u32 {
            map.counts.borrow_mut().add_in(crate::runtime::refcount::Holder::Object(h + 100), popular);
        }
        let _img3 = map.define_image(1, vec![(20, popular)], HashMap::new()).unwrap();
        let set = map.counts.borrow().holders_for(&[popular]);
        assert_eq!(set.overflow.as_slice(), &[popular]);
        assert!(set.overflow_tiles, "TileImage holder must set OVERFLOW_TILE on overflow");
        map.scrub_image_rows(&[popular]);
        assert_eq!(map.counts.borrow().object(popular.data), 130);
        let _ = img2;
    }

    #[test]
    fn replace_rect_and_compact_released_plane_release_and_reindex_reused_coords() {
        let map = map();
        let coord = tile_id(2, 2, 1);
        let old_d = Val::object(70);
        let new_d = Val::object(71);

        map.set_own(coord, 15, old_d);
        assert_eq!(map.counts.borrow().object(old_d.data), 1);
        let rect = Rect { z: 1, x: 1, y: 1, w: 4, h: 4 };
        map.replace_rect(rect, Proto { class: 1, area: 7 }, None);
        assert_eq!(map.counts.borrow().object(old_d.data), 0);
        assert_eq!(map.own(coord, 15), None);

        // Compact released plane and reuse the exact coordinate with a new datum.
        map.compact_released_plane(rect, Proto { class: 1, area: 7 }, 1);
        map.set_own(coord, 15, new_d);
        let set = map.counts.borrow().holders_for(&[new_d]);
        assert!(set.overflow.is_empty());
        assert_eq!(set.objects, vec![coord]);
        map.set_own(coord, 15, Val::null());
        assert_eq!(map.counts.borrow().object(new_d.data), 0);
    }

    #[test]
    fn reset_rect_tracks_live_tiles_across_aligned_and_partial_chunks() {
        let map = map();
        let jobs = crate::engine::jobs::JobSystem::new(1);
        let check = |map: &TileMap| {
            let scanned = map.ids().filter(|&id| map.class_of(id).is_some()).count();
            assert_eq!(map.live_tile_count(), scanned);
        };
        let aligned = Rect { z: 1, x: 1, y: 1, w: 16, h: 16 };
        let look = LookKey { class: 1, image: 0, junction: 0, variant: 0 };
        let mixed: Vec<_> = (0..256)
            .map(|i| Cell { class: (i % 3 == 0) as u16, area: 0, ..Cell::default() })
            .collect();
        map.replace_band_defer(
            aligned,
            Proto { class: 1, area: 7 },
            Some((&mixed, &[1, DELETED_CLASS], &[7], &[look])),
            &jobs,
        );
        check(&map);
        // Resetting aligned 16x16 dense chunk back to live proto restores live_tiles.
        map.replace_band_defer(aligned, Proto { class: 1, area: 7 }, None, &jobs);
        check(&map);
        // Resetting aligned 16x16 chunk to DELETED_CLASS subtracts 256 live tiles.
        map.replace_band_defer(aligned, Proto { class: DELETED_CLASS, area: 7 }, None, &jobs);
        check(&map);
        // Partial chunk transition back to live adds exact partial area.
        let partial = Rect { z: 1, x: 3, y: 4, w: 10, h: 9 };
        map.replace_band_defer(partial, Proto { class: 1, area: 7 }, None, &jobs);
        check(&map);
        // Aligned reset over mixed uniform+partial chunk back to live.
        map.replace_band_defer(aligned, Proto { class: 1, area: 7 }, None, &jobs);
        check(&map);
    }
}
