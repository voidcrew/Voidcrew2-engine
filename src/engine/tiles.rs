//! Coordinate handles for mapped turfs. The VM owns the map and every mutation is synchronous.
use crate::runtime::{
    DELETED_CLASS, Fields, Val,
    refcount::{RefCounts, counted},
};
use std::cell::{Cell as Counter, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use crate::engine::vars::{Bindings, Member};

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

fn slot(id: u32) -> (u16, usize) {
    let x = id & 1023;
    let y = (id >> 10) & 1023;
    (
        ((y / 16) * 64 + x / 16) as u16,
        ((y % 16) * 16 + x % 16) as usize,
    )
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
    uniform: Cell,
    chunks: HashMap<u16, Chunk>,
    classes: Palette,
    areas: Palette,
    area_counts: HashMap<u32, u32>,
    first: RefCell<HashMap<u32, u32>>,
    fields: HashMap<u32, Fields>,
    creation: HashMap<u32, u32>,
    births: Vec<BirthRange>,
    // Only tiles reparented after creation need an insertion-order override.
    arrivals: HashMap<u32, u64>,
    movable_counts: HashMap<u32, u32>,
    chunk_movables: HashMap<u16, u32>,
}

impl Level {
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
            chunks: HashMap::new(),
            creation: HashMap::new(),
            births: Vec::new(),
            classes,
            areas,
            area_counts,
            first: RefCell::default(),
            fields: HashMap::new(),
            arrivals: HashMap::new(),
            movable_counts: HashMap::new(),
            chunk_movables: HashMap::new(),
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
    fn cell(&self, id: u32) -> Cell {
        let (chunk, index) = slot(id);
        self.chunks
            .get(&chunk)
            .map_or(self.uniform, |chunk| chunk.read(index))
    }
    fn write(&mut self, id: u32, cell: Cell) {
        let (chunk, index) = slot(id);
        if cell != self.uniform || self.chunks.contains_key(&chunk) {
            self.chunks
                .entry(chunk)
                .or_insert(Chunk::Uniform(self.uniform))
                .write(index, cell);
        }
    }
    fn area(&self, id: u32) -> u32 {
        self.areas.decode(id, self.cell(id).area)
    }
    fn class(&self, id: u32) -> u32 {
        self.classes.decode(id, self.cell(id).class)
    }
    fn change_area(&mut self, id: u32, area: u32, arrival: Option<u64>) {
        let old = self.area(id);
        if old == area {
            return;
        }
        let first = self.first.get_mut();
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

pub(crate) struct TileMap {
    pub(crate) bindings: Rc<Bindings>,
    borrowed: std::cell::OnceCell<Box<[CoordLevel]>>,
    width: Counter<u16>,
    height: Counter<u16>,
    levels: RefCell<Vec<Level>>,
    sequence: Counter<u64>,
    counts: Rc<RefCell<RefCounts>>,
    next_creation: Rc<Counter<u32>>,
    pub(crate) type_field: u32,
    density: u32,
    opacity: u32,
    class_flags: Vec<u8>,
}

impl TileMap {
    pub(crate) fn new(
        type_field: u32,
        density: u32,
        opacity: u32,
        class_flags: Vec<u8>,
        counts: Rc<RefCell<RefCounts>>,
        next_creation: Rc<Counter<u32>>,
    ) -> Self {
        Self {
            borrowed: Default::default(),
            bindings: Rc::default(),
            width: Counter::new(0),
            height: Counter::new(0),
            levels: RefCell::default(),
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
    }
    // Callers unlink removed cells (and their counted edges and movables) first.
    pub(crate) fn truncate_z(&self, depth: u16) {
        self.levels.borrow_mut().truncate(depth as usize);
    }

    pub(crate) fn resize_xy(&self, w: u16, h: u16) {
        assert!(w <= 1024 && h <= 1024);
        let (old_w, old_h) = (self.width.replace(w), self.height.replace(h));
        for (zi, level) in self.levels.borrow_mut().iter_mut().enumerate() {
            level.first.get_mut().clear();
            level.births.retain_mut(|range| {
                range.right = range.right.min(w);
                range.top = range.top.min(h);
                range.left <= range.right && range.bottom <= range.top
            });
            level.reserve_births(old_w + 1, 1, w, h.min(old_h), self);
            level.reserve_births(1, old_h + 1, w, h, self);
            // Outside the previous bounds an implicit cell still has the level prototype.
            // Account for those cells before the caller installs the new strip.
            for y in 1..=h {
                let start = if y > old_h { 1 } else { old_w + 1 };
                for x in start..=w {
                    let id = tile_id(x, y, zi as u16 + 1);
                    let area = level.area(id);
                    if area != NONE {
                        *level.area_counts.entry(area).or_default() += 1;
                    }
                }
            }
        }
    }
    pub(crate) fn compact_chunks(&self) {
        for level in self.levels.borrow_mut().iter_mut() {
            level.chunks.retain(|_, chunk| {
                if let Chunk::Dense(cells) = chunk {
                    let first = cells[0];
                    if cells.iter().all(|cell| *cell == first) {
                        *chunk = Chunk::Uniform(first);
                    }
                }
                !matches!(chunk, Chunk::Uniform(cell) if *cell == level.uniform)
            });
        }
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
        let Some(zi) = self.level(id) else { return };
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(zi) else {
            return;
        };
        self.counts.borrow_mut().clear_vars_memo(id);
        let old = level.cell(id);
        if old.flags & F_OWN != 0 {
            self.bindings.clear(id, level.class(id), |v| counted::track_remove(&self.counts, v));
        }
        if let Some(fields) = level.fields.remove(&id) {
            for (_, v) in fields.entries() {
                counted::track_remove(&self.counts, v);
            }
        }
        let cell = Cell {
            area: old.area,
            class: level.classes.encode(id, class),
            flags: (old.flags & F_CONTENTS) | self.flags(class),
            ..Cell::default()
        };
        level.write(id, cell);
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
                    .find_map(|range| range.offset(x, y).map(|n| range.first.saturating_add(n)))
            })
            .unwrap_or(0)
    }
    pub(crate) fn erase(&self, id: u32) {
        self.set_movables(id, 0);
        self.set_area(id, NONE);
        self.reset_class(id, DELETED_CLASS);
        if let Some(zi) = self.level(id)
            && let Some(level) = self.levels.borrow_mut().get_mut(zi)
        {
            level.creation.remove(&id);
        }
    }
    pub(crate) fn set_area(&self, id: u32, area: u32) {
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
        if !self.bindings.active() { return self.raw_own(id, field); }
        let levels = self.levels.borrow();
        let level = levels.get(self.level(id)?)?;
        if let Some(m) = self.bindings.member(level.class(id), field) {
            return self.bindings.own(id, m).or_else(|| level.fields.get(&id)?.get(&m.field).copied());
        }
        level.fields.get(&id)?.get(&field).copied()
    }
    pub(crate) fn raw_own(&self, id: u32, field: u32) -> Option<Val> {
        self.levels
            .borrow()
            .get(self.level(id)?)?
            .fields
            .get(&id)?
            .get(&field)
            .copied()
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
        let zi = self.level(id)?;
        let mut levels = self.levels.borrow_mut();
        let level = levels.get_mut(zi)?;
        let class = level.class(id);
        if class == DELETED_CLASS {
            return None;
        }
        if let Some(m) = self.bindings.member(class, field) {
            return self.write_bound(level, id, m, v, true).unwrap();
        }
        let old = level.fields.entry(id).or_default().insert_detached(field, v);
        counted::track_replace(&self.counts, old, Some(v));
        self.note_write(level, id, field, v);
        old
    }
    pub(crate) fn set_bound(&self, id: u32, m: Member, v: Val, accept_override: bool) -> Result<Option<Val>, ()> {
        let mut levels = self.levels.borrow_mut();
        let level = levels.get_mut(self.level(id).ok_or(())?).ok_or(())?;
        self.write_bound(level, id, m, v, accept_override)
    }
    fn write_bound(&self, level: &mut Level, id: u32, m: Member, v: Val, accept_override: bool) -> Result<Option<Val>, ()> {
        let old = match self.bindings.store(id, m, v) {
            Ok(packed) => {
                let raw = level.fields.get_mut(&id).and_then(|f| f.remove_detached(m.field));
                if raw.is_some() && level.fields[&id].len() == 0 { level.fields.remove(&id); }
                packed.or(raw)
            }
            Err(()) if accept_override => {
                let packed = self.bindings.take(id, m);
                let raw = level.fields.entry(id).or_default().insert_detached(m.field, v);
                packed.or(raw)
            }
            Err(()) => return Err(()),
        };
        counted::track_replace(&self.counts, old, Some(v));
        self.note_write(level, id, m.field, v);
        Ok(old)
    }
    fn note_write(&self, level: &mut Level, id: u32, field: u32, v: Val) {
        let flag = self.field_flag(field);
        let mut cell = level.cell(id);
        cell.flags = (cell.flags & !flag) | F_OWN | if v.truthy() { flag } else { 0 };
        level.write(id, cell);
    }
    pub(crate) fn unset(&self, id: u32, field: u32) -> Option<Val> {
        let zi = self.level(id)?;
        let mut levels = self.levels.borrow_mut();
        let level = levels.get_mut(zi)?;
        let m = self.bindings.member(level.class(id), field);
        let field = m.map_or(field, |m| m.field);
        let old = m.and_then(|m| self.bindings.take(id, m))
            .or_else(|| level.fields.get_mut(&id)?.remove_detached(field))?;
        counted::track_remove(&self.counts, old);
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
    pub(crate) fn own_fields(&self, id: u32, out: &mut Vec<(u32, Val)>) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = self.level(id).and_then(|zi| levels.get(zi)) {
            if let Some(fields) = level.fields.get(&id) { out.extend(fields.entries()); }
            self.bindings.entries(id, level.class(id), |m, v| out.push((m.field, v)));
            if self.bindings.class_has(level.class(id)) { out.sort_unstable_by_key(|p| p.0); }
        }
    }
    pub(crate) fn migrate_bindings(&self, id: u32, class: u32, scratch: &mut Vec<(u32, Val)>) {
        let mut levels = self.levels.borrow_mut();
        let level = &mut levels[usize::from(tile_xyz(id).2 - 1)];
        if let Some(fields) = level.fields.get_mut(&id) {
            fields.extract_bound(&self.bindings, class, scratch);
            for &(field, value) in scratch.iter() {
                counted::track_remove(&self.counts, value);
                let m = self.bindings.member(class, field).unwrap();
                self.write_bound(level, id, m, value, true).unwrap();
            }
            if level.fields.get(&id).is_some_and(|f| f.len() == 0) { level.fields.remove(&id); }
        }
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
    pub(crate) fn area_tiles(&self, area: u32, z: u16, out: &mut Vec<u32>) {
        out.clear();
        let levels = self.levels.borrow();
        let Some(level) = z.checked_sub(1).and_then(|i| levels.get(i as usize)) else {
            return;
        };
        if !level.area_counts.contains_key(&area) {
            return;
        }
        for y in 1..=self.height.get() {
            for x in 1..=self.width.get() {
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
    pub(crate) fn first_in_area(&self, area: u32) -> Option<u32> {
        for (zi, level) in self.levels.borrow().iter().enumerate() {
            if !level.area_counts.contains_key(&area) {
                continue;
            }
            if let Some(&id) = level.first.borrow().get(&area) {
                return Some(id);
            }
            for y in 1..=self.height.get() {
                for x in 1..=self.width.get() {
                    let id = tile_id(x, y, zi as u16 + 1);
                    if level.area(id) == area {
                        level.first.borrow_mut().insert(area, id);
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
                let (x, y, _) = tile_xyz(id);
                let sequence = level.arrivals.get(&id).copied().unwrap_or_else(|| {
                    level
                        .births
                        .iter()
                        .find_map(|r| r.offset(x, y).map(|n| r.arrival + u64::from(n)))
                        .expect("live mapped member has a creation range")
                });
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
        let Some(zi) = self.level(id) else { return };
        let mut levels = self.levels.borrow_mut();
        let Some(level) = levels.get_mut(zi) else {
            return;
        };
        let chunk = slot(id).0;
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
        level.write(id, cell);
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
    pub(crate) fn touched_in(&self, z: u16, x: u16, y: u16, w: u16, h: u16, out: &mut Vec<u32>) {
        out.clear();
        let levels = self.levels.borrow();
        if let Some(level) = z.checked_sub(1).and_then(|i| levels.get(i as usize)) {
            if self.bindings.active() {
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
        assert!(map.levels.borrow()[1].chunks.is_empty());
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
        assert!(map.levels.borrow()[1].chunks.is_empty());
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
}
