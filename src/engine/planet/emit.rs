//! Pure job output. LevelData, Cell, LookKey and ColumnData mirror WP-30/35
//! until those packages supply their types. Palettes requiring VM resolution
//! travel beside LevelData so the worker never builds a DM value.
use super::super::{GenCx, check_cancelled, noise, r#gen};
use super::*;
use std::collections::btree_map::Entry;
use std::ops::Range;
use std::time::Instant;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub class: u16,
    pub area: u16,
    pub image: u16,
    pub look: u16,
    pub flags: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LookKey {
    pub class: u32,
    pub image: u16,
    pub junction: u8,
    pub variant: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ColumnData {
    pub name: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LevelData {
    pub width: u16,
    pub height: u16,
    pub classes: Vec<u32>,
    pub area_keys: Vec<u8>,
    pub looks: Vec<LookKey>,
    pub cells: Vec<Cell>,
    pub columns: Vec<ColumnData>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plans {
    pub objects: Vec<(u32, TypeId)>,
    pub mobs: Vec<(u32, TypeId)>,
    pub spawners: Vec<(u32, TypeId)>,
    pub megafauna: Vec<(u32, TypeId)>,
    pub anomalies: Vec<(u32, TypeId)>,
    pub eager: Vec<(u32, TypeId)>,
    pub bleed: Vec<u32>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GeneratedLevel {
    pub data: LevelData,
    pub plans: Plans,
    /// generating_biome indexes biome_keys directly. The nullable palettes
    /// (air, mineralType, scan_state, turf_type) reserve index zero for null.
    pub biome_keys: Vec<TypeId>,
    pub gas_strings: Vec<String>,
    pub mineral_types: Vec<TypeId>,
    pub scan_states: Vec<String>,
    pub mineral_floors: Vec<TypeId>,
    /// Final icon state for each look, in look-palette order.
    pub icon_states: Vec<String>,
}

pub(crate) struct PlanetResultV2 {
    pub levels: Vec<GeneratedLevel>,
    pub hash: u64,
    pub gen_micros: u64,
}

/// Optional occupied ruin rectangles, zero-based, extent in cells.
pub(crate) struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

pub(super) struct Grid {
    pub level: LevelResult,
    classes: BTreeMap<TypeId, TileClass>,
    pub ruins: Vec<bool>,
    pub river: Vec<bool>,
    pub flags: Vec<u32>,
    pub mineral: Vec<Option<TypeId>>,
    pub amount: Vec<u8>,
    pub floor: Vec<Option<TypeId>>,
}

impl Grid {
    fn new(level: LevelResult, spec: &PlanetSpecV2) -> Self {
        let mut classes = spec.tile_classes.clone();
        for biome in &spec.terrain.biomes {
            for &(id, _) in &biome.closed {
                classes.entry(id).or_insert_with(|| TileClass {
                    dense: true, opaque: true, ..TileClass::default()
                });
            }
        }
        for profiles in spec.ore.walls.values() {
            for (choice, _) in profiles.iter().flat_map(|p| &p.choices) {
                if let OrePick::SpecialTurf(id) = choice {
                    classes.entry(*id).or_insert_with(|| TileClass {
                        dense: true, opaque: true, ..TileClass::default()
                    });
                }
            }
        }
        for &id in &level.turf {
            classes.entry(id).or_default();
        }
        if let Some(river) = &spec.rivers {
            classes.entry(river.turf_type).or_default();
        }
        let floors: Vec<_> = classes.values().filter_map(|t| t.mineral_floor).collect();
        for floor in floors {
            classes.entry(floor).or_default();
        }
        let len = level.turf.len();
        Self {
            flags: level.turf.iter().map(|id| classes[id].turf_flags).collect(),
            amount: level.turf.iter().map(|id| classes[id].mineral_amount).collect(),
            floor: level.turf.iter().map(|id| classes[id].mineral_floor).collect(),
            level, classes, ruins: vec![false; len], river: vec![false; len],
            mineral: vec![None; len],
        }
    }

    pub fn class(&self, cell: usize) -> &TileClass { &self.classes[&self.level.turf[cell]] }

    pub fn step(&self, cell: usize, (dx, dy): (i32, i32)) -> Option<usize> {
        let w = usize::from(self.level.width);
        let x = (cell % w).checked_add_signed(dx as isize)?;
        let y = (cell / w).checked_add_signed(dy as isize)?;
        (x < w && y < usize::from(self.level.height)).then(|| y * w + x)
    }

    pub fn replace(&mut self, c: usize, turf: TypeId) {
        let to = &self.classes[&turf];
        self.level.turf[c] = turf;
        self.mineral[c] = None;
        self.amount[c] = to.mineral_amount;
        self.floor[c] = to.mineral_floor;
        self.flags[c] = to.turf_flags | (self.flags[c] & NO_RUINS);
    }

    fn reserve(&mut self, rows: u16, ruins: &[Rect]) -> Result<(), String> {
        let w = usize::from(self.level.width);
        let rows = rows.min(self.level.height);
        for flags in &mut self.flags[..w * usize::from(rows)] { *flags |= NO_RUINS; }
        for r in ruins {
            let right = usize::from(r.x) + usize::from(r.width);
            let top = usize::from(r.y) + usize::from(r.height);
            if r.width == 0 || r.height == 0 || right > w || top > usize::from(self.level.height) {
                return Err("ruin rectangle outside planet footprint or empty".into());
            }
            for y in usize::from(r.y)..top {
                let row = y * w + usize::from(r.x)..y * w + right;
                self.ruins[row.clone()].fill(true);
                for flags in &mut self.flags[row] { *flags |= NO_RUINS; }
            }
        }
        Ok(())
    }
}

pub(super) const CARDINAL: [(i32, i32); 4] = [(0, 1), (0, -1), (1, 0), (-1, 0)];
pub(super) const DIAGONAL: [(i32, i32); 4] = [(1, 1), (1, -1), (-1, -1), (-1, 1)];

/// Each ordered pass uses a distinct WP-03 SplitMix stream. All serial choices
/// happen in fixed traversal order; workers never contend for a random draw.
pub(super) struct Random { seed: u64, counter: u64 }
impl Random {
    pub fn new(seed: u64, domain: u64) -> Self {
        Self { seed: noise::stream(seed, domain), counter: 0 }
    }
    pub fn below(&mut self, bound: u64) -> u64 {
        let n = noise::draw(self.seed, self.counter, bound);
        self.counter += 1;
        n
    }
    pub fn chance(&mut self, pct: f32) -> bool {
        // Keep fractional chances (eg. the DM feature default of 0.1%).
        (self.below(1 << 32) as f64) < f64::from(pct) * (4294967296. / 100.)
    }
    pub fn pick<T: Copy>(&mut self, table: &Weighted<T>) -> Option<T> {
        if table.is_empty() { return None; }
        let mut ticket = self.below(table.iter().map(|e| u64::from(e.1)).sum());
        for &(entry, weight) in table {
            if ticket < u64::from(weight) { return Some(entry); }
            ticket -= u64::from(weight);
        }
        unreachable!("positive weighted table");
    }
    pub fn take<T>(&mut self, pool: &mut Vec<T>) -> T {
        let index = self.below(pool.len() as u64) as usize;
        pool.swap_remove(index)
    }
}

struct TerrainProgress<'a>(&'a dyn GenCx);
impl GenCx for TerrainProgress<'_> {
    fn seed(&self) -> u64 { self.0.seed() }
    fn cancelled(&self) -> bool { self.0.cancelled() }
    fn set_progress(&self, p: u8) { self.0.set_progress(p / 2); }
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
        self.0.par_for(len, chunk, body)
    }
}

pub(crate) fn generate(spec: &PlanetSpecV2, params: &GenParams, cx: &dyn GenCx) -> Result<PlanetResultV2, String> {
    generate_with_ruins(spec, params, cx, &[])
}

pub(crate) fn generate_with_ruins(spec: &PlanetSpecV2, params: &GenParams, cx: &dyn GenCx, ruins: &[Rect]) -> Result<PlanetResultV2, String> {
    let start = Instant::now();
    check_cancelled(cx)?;
    spec.validate()?;
    let terrain = r#gen::generate(&spec.terrain, params, &TerrainProgress(cx))?;
    let mut grid = Grid::new(terrain.levels.into_iter().next().unwrap(), spec);
    ore::place(&mut grid, &spec.ore, params, cx)?;
    grid.reserve(spec.dock_strip_rows, ruins)?;
    cx.set_progress(60);
    if let Some(r) = &spec.rivers { rivers::carve(&mut grid, spec, r, params.seed, cx)?; }
    cx.set_progress(72);
    let plans = populate::plan(&grid, spec, params, cx)?;
    cx.set_progress(85);
    let level = encode(&grid, spec, params.seed, plans, cx)?;
    let hash = hash_level(&level);
    check_cancelled(cx)?;
    cx.set_progress(100);
    Ok(PlanetResultV2 {levels: vec![level], hash, gen_micros: start.elapsed().as_micros() as u64})
}
