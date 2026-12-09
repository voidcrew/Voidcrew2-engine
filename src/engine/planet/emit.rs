//! Pure job output. LevelData, Cell, LookKey and ColumnData mirror WP-30/35
//! until those packages supply their types. Palettes requiring VM resolution
//! travel beside LevelData so the worker never builds a DM value.
use super::super::{GenCx, check_cancelled, r#gen, ruins};
use super::*;
use std::collections::btree_map::Entry;
use std::ops::Range;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Plans {
    /// Recipe placements carry constructor arguments and per-instance fields.
    pub recipe: Option<crate::engine::recipe_bridge::emit::Placements>,
    pub ruins: Vec<ruins::Placement>,
    pub objects: Vec<(u32, TypeId)>,
    pub mobs: Vec<(u32, TypeId)>,
    pub spawners: Vec<(u32, TypeId)>,
    pub megafauna: Vec<(u32, TypeId)>,
    pub anomalies: Vec<(u32, TypeId)>,
    pub eager: Vec<(u32, TypeId)>,
    pub bleed: Vec<u32>,
    /// A site connects this level to the next deeper one at the same cell.
    pub links: Vec<(u32, Option<TypeId>)>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct GeneratedLevel {
    pub data: LevelData,
    pub plans: Plans,
    /// Legacy eager sites whose only reason was cave lighting or a landing.
    pub image_candidates: Vec<bool>,
    /// generating_biome indexes biome_keys directly. The nullable palettes
    /// (air, mineralType, scan_state, turf_type) reserve index zero for null.
    pub biome_keys: Vec<TypeId>,
    pub gas_strings: Vec<String>,
    pub mineral_types: Vec<TypeId>,
    pub scan_states: Vec<String>,
    pub mineral_floors: Vec<TypeId>,
    /// Final icon state for each look, in look-palette order.
    pub icon_states: Vec<String>,
    /// Classes which actually smooth. Other recipe classes keep their own junction default.
    /// Classic output has an explicit junction at every cell.
    pub junction_classes: Option<std::sync::Arc<[bool]>>,
}

pub(crate) struct PlanetResultV2 {
    pub levels: Vec<GeneratedLevel>,
    pub hash: u64,
    pub gen_micros: u64,
    pub ruin_plan_micros: u64,
}

/// Optional occupied ruin rectangles, zero-based, extent in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Debug)]
pub(crate) struct Grid {
    pub level: LevelResult,
    classes: BTreeMap<TypeId, TileClass>,
    pub ruins: Vec<bool>,
    pub river: Vec<bool>,
    pub berth: Vec<bool>,
    pub landings: Vec<bool>,
    pub flags: Vec<u32>,
    pub mineral: Vec<Option<TypeId>>,
    pub amount: Vec<u8>,
    pub floor: Vec<Option<TypeId>>,
}

impl Grid {
    pub(crate) fn new<'a>(level: LevelResult, spec: impl Into<ClassicView<'a>>) -> Self {
        let spec = spec.into();
        let mut classes = spec.tile_classes.clone();
        for biome in spec.biomes {
            for &(id, _) in &biome.closed {
                classes.entry(id).or_insert_with(|| TileClass {
                    dense: true,
                    opaque: true,
                    ..TileClass::default()
                });
            }
        }
        for profiles in spec.ore.walls.values() {
            for (choice, _) in profiles.iter().flat_map(|p| &p.choices) {
                if let OrePick::SpecialTurf(id) = choice {
                    classes.entry(*id).or_insert_with(|| TileClass {
                        dense: true,
                        opaque: true,
                        ..TileClass::default()
                    });
                }
            }
        }
        for &id in &level.turf {
            classes.entry(id).or_default();
        }
        if let Some(river) = spec.rivers {
            classes.entry(river.turf_type).or_default();
        }
        let floors: Vec<_> = classes.values().filter_map(|t| t.mineral_floor).collect();
        for floor in floors {
            classes.entry(floor).or_default();
        }
        let len = level.turf.len();
        Self {
            flags: level.turf.iter().map(|id| classes[id].turf_flags).collect(),
            amount: level
                .turf
                .iter()
                .map(|id| classes[id].mineral_amount)
                .collect(),
            floor: level
                .turf
                .iter()
                .map(|id| classes[id].mineral_floor)
                .collect(),
            level,
            classes,
            ruins: vec![false; len],
            river: vec![false; len],
            berth: Vec::new(),
            landings: vec![],
            mineral: vec![None; len],
        }
    }

    pub(crate) fn from_table(
        level: LevelResult,
        classes: BTreeMap<TypeId, TileClass>,
        no_ruin: &[bool],
    ) -> Self {
        let len = level.turf.len();
        Self {
            flags: level
                .turf
                .iter()
                .enumerate()
                .map(|(i, id)| classes[id].turf_flags | if no_ruin.get(i) == Some(&true) { NO_RUINS } else { 0 })
                .collect(),
            amount: level
                .turf
                .iter()
                .map(|id| classes[id].mineral_amount)
                .collect(),
            floor: level
                .turf
                .iter()
                .map(|id| classes[id].mineral_floor)
                .collect(),
            level,
            classes,
            ruins: vec![false; len],
            river: vec![false; len],
            berth: Vec::new(),
            landings: vec![],
            mineral: vec![None; len],
        }
    }

    /// A wall-only roll can still need a biome floor to excavate a landing.
    pub(crate) fn prepare_landings<'a>(&mut self, spec: impl Into<ClassicView<'a>>) {
        let spec = spec.into();
        self.landings.resize(self.level.turf.len(), false);
        for biome in spec.biomes {
            for &(id, _) in &biome.open {
                self.classes.entry(id).or_default();
            }
        }
    }

    pub(super) fn dense_type(&self, id: TypeId) -> bool {
        self.classes[&id].dense
    }

    pub fn class(&self, cell: usize) -> &TileClass {
        &self.classes[&self.level.turf[cell]]
    }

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

    pub(crate) fn prepare_wide_berths<'a>(
        &mut self,
        spec: impl Into<ClassicView<'a>>,
        berths: &[Rect],
        is_stack: bool,
    ) -> Result<bool, String> {
        if is_stack || berths.is_empty() || self.level.turf.len() <= CLASSIC_SURFACE_AREA {
            return Ok(false);
        }
        self.prepare_berths_rects(spec, berths)?;
        Ok(true)
    }

    pub(crate) fn prepare_berths_rects<'a>(
        &mut self,
        spec: impl Into<ClassicView<'a>>,
        berths: &[Rect],
    ) -> Result<(), String> {
        let spec = spec.into();
        if berths.is_empty() {
            return Ok(());
        }
        self.berth.resize(self.level.turf.len(), false);
        let w = usize::from(self.level.width);
        let river = spec.rivers.map(|r| r.turf_type);
        for dock in berths {
            let right = usize::from(dock.x) + usize::from(dock.width);
            let top = usize::from(dock.y) + usize::from(dock.height);
            if dock.width == 0 || dock.height == 0 || right > w || top > usize::from(self.level.height)
            {
                return Err("empty wide berth or berth outside the surface".into());
            }
            for y in usize::from(dock.y)..top {
                for c in y * w + usize::from(dock.x)..y * w + right {
                    if self.class(c).dense || Some(self.level.turf[c]) == river {
                        let biome = &spec.biomes[usize::from(self.level.biome[c])];
                        let floor = biome.open.iter().map(|p| p.0)
                            .find(|id| Some(*id) != river && self.classes.get(id).is_none_or(|t| !t.dense))
                            .ok_or("wide berth requires walkable biome ground")?;
                        self.classes.entry(floor).or_default();
                        self.replace(c, floor);
                    }
                    self.flags[c] |= NO_RUINS | NO_LAVA_GEN;
                    self.berth[c] = true;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn reserve(
        &mut self,
        rows: u16,
        ruins: &[Rect],
    ) -> Result<(), String> {
        let w = usize::from(self.level.width);
        let rows = rows.min(self.level.height);
        for flags in &mut self.flags[..w * usize::from(rows)] {
            *flags |= NO_RUINS;
        }
        for r in ruins {
            let right = usize::from(r.x) + usize::from(r.width);
            let top = usize::from(r.y) + usize::from(r.height);
            if r.width == 0 || r.height == 0 || right > w || top > usize::from(self.level.height) {
                return Err("ruin rectangle outside planet footprint or empty".into());
            }
            for y in usize::from(r.y)..top {
                let row = y * w + usize::from(r.x)..y * w + right;
                self.ruins[row.clone()].fill(true);
                for flags in &mut self.flags[row] {
                    *flags |= NO_RUINS;
                }
            }
        }
        Ok(())
    }
}

pub(in super::super) const CARDINAL: [(i32, i32); 4] = [(0, 1), (0, -1), (1, 0), (-1, 0)];
pub(super) const DIAGONAL: [(i32, i32); 4] = [(1, 1), (1, -1), (-1, -1), (-1, 1)];

pub(in super::super) use crate::engine::random::Random;

impl Random {
    pub fn chance(&mut self, pct: f32) -> bool {
        // Keep fractional chances (eg. the DM feature default of 0.1%).
        (self.below(1 << 32) as f64) < f64::from(pct) * (4294967296. / 100.)
    }
    pub fn pick<T: Copy>(&mut self, table: &Weighted<T>) -> Option<T> {
        if table.is_empty() {
            return None;
        }
        let mut ticket = self.below(table.iter().map(|e| u64::from(e.1)).sum());
        for &(entry, weight) in table {
            if ticket < u64::from(weight) {
                return Some(entry);
            }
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
    fn seed(&self) -> u64 {
        self.0.seed()
    }
    fn cancelled(&self) -> bool {
        self.0.cancelled()
    }
    fn set_progress(&self, p: u8) {
        self.0.set_progress(p / 2);
    }
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
        self.0.par_for(len, chunk, body)
    }
}

pub(crate) fn generate(
    spec: &PlanetSpecV2,
    params: &GenParams,
    cx: &dyn GenCx,
) -> Result<PlanetResultV2, String> {
    generate_with_ruins(spec, params, cx, &[])
}

pub(crate) fn generate_with_ruins(
    spec: &PlanetSpecV2,
    params: &GenParams,
    cx: &dyn GenCx,
    ruins: &[Rect],
) -> Result<PlanetResultV2, String> {
    let start = Instant::now();
    check_cancelled(cx)?;
    spec.validate()?;
    if params.band > 2 {
        return Err("band must be in 0..=2".into());
    }
    if params.levels != 1 {
        return levels::generate_stack(spec, params, cx, ruins, start);
    }
    let terrain = r#gen::TerrainConfig::from_spec(&spec.terrain);
    let PreparedGrid {
        grid,
        placements,
        ruin_plan_micros,
    } = prepare_grid(
        spec,
        &terrain,
        params,
        cx,
        spec.dock_strip_rows,
        Some(ruins),
        true,
        false,
    )?;
    cx.set_progress(72);
    let population_started = Instant::now();
    let mut plans = populate::plan(&grid, spec, params, cx)?;
    cx.record_stage("population", population_started.elapsed());
    plans.ruins = placements;
    cx.set_progress(85);
    let level = encode(&grid, spec, params.seed, plans, cx)?;
    let hash = hash_level(&level);
    check_cancelled(cx)?;
    cx.set_progress(100);
    Ok(PlanetResultV2 {
        levels: vec![level],
        hash,
        gen_micros: start.elapsed().as_micros() as u64,
        ruin_plan_micros,
    })
}

pub(super) struct PreparedGrid {
    pub grid: Grid,
    pub placements: Vec<ruins::Placement>,
    pub ruin_plan_micros: u64,
}

// Only the surface receives the planet's ruin pool and external reservations.
pub(super) fn prepare_grid(
    spec: &PlanetSpecV2,
    terrain: &r#gen::TerrainConfig<'_>,
    params: &GenParams,
    cx: &dyn GenCx,
    dock_rows: u16,
    surface_reservations: Option<&[Rect]>,
    allow_rivers: bool,
    stack: bool,
) -> Result<PreparedGrid, String> {
    let terrain_started = Instant::now();
    let level = r#gen::build_level(
        terrain,
        params.width,
        params.height,
        params.seed,
        &TerrainProgress(cx),
    )?;
    cx.record_stage("terrain", terrain_started.elapsed());
    let ore_started = Instant::now();
    let mut grid = Grid::new(level, spec);
    ore::place(&mut grid, &spec.ore, params, cx)?;
    grid.reserve(dock_rows, surface_reservations.unwrap_or_default())?;
    grid.prepare_wide_berths(spec, &spec.wide_docks, stack)?;
    cx.record_stage("ore_and_reservations", ore_started.elapsed());
    let (placements, ruin_plan_micros) = if let Some(fixed) = surface_reservations {
        ruins::plan_with_repair(&spec.ruins, &mut grid, fixed, params.seed, stack, cx)?
    } else {
        (Vec::new(), 0)
    };
    cx.set_progress(60);
    cx.record_stage("ruins", std::time::Duration::from_micros(ruin_plan_micros));
    let rivers_started = Instant::now();
    if allow_rivers && let Some(r) = &spec.rivers {
        rivers::carve(&mut grid, spec, r, params.seed, cx)?;
    }
    cx.record_stage("rivers", rivers_started.elapsed());
    Ok(PreparedGrid {
        grid,
        placements,
        ruin_plan_micros,
    })
}

/// Assign indices on first row-major use, independent of map iteration order.
pub(crate) struct Palette<T> {
    indices: BTreeMap<T, u16>,
    pub(crate) values: Vec<T>,
}
impl<T: Ord + Copy> Palette<T> {
    pub(crate) fn new() -> Self {
        Self {
            indices: BTreeMap::new(),
            values: vec![],
        }
    }
    pub(crate) fn index(&mut self, value: T) -> Result<u16, String> {
        Ok(match self.indices.entry(value) {
            Entry::Occupied(e) => *e.get(),
            Entry::Vacant(e) => {
                let i =
                    u16::try_from(self.values.len()).map_err(|_| "level palette exceeds u16")?;
                self.values.push(value);
                *e.insert(i)
            }
        })
    }
    pub(crate) fn write_optional(&mut self, value: Option<T>, bytes: &mut Vec<u8>) -> Result<(), String> {
        let index = match value {
            None => 0,
            Some(v) => self
                .index(v)?
                .checked_add(1)
                .ok_or("nullable level palette exceeds u16")?,
        };
        bytes.extend(index.to_le_bytes());
        Ok(())
    }
}

pub(crate) fn encode<'a>(
    grid: &Grid,
    spec: impl Into<ClassicView<'a>>,
    seed: u64,
    mut plans: Plans,
    cx: &dyn GenCx,
) -> Result<GeneratedLevel, String> {
    let spec = spec.into();
    let smoothing_started = Instant::now();
    let visuals = smooth::bake(
        &smooth::Surface { level: &grid.level, classes: &grid.classes },
        spec.smooth_areas, true, seed, cx,
    )?;
    cx.record_stage("smoothing", smoothing_started.elapsed());
    let encoding_started = Instant::now();
    let (mut classes, mut areas, mut looks) = (Palette::new(), Palette::new(), Palette::new());
    let (mut biomes, mut gas, mut minerals, mut scans, mut floors) = (
        Palette::new(),
        Palette::new(),
        Palette::new(),
        Palette::new(),
        Palette::new(),
    );
    let n = grid.level.turf.len();
    let mut cells = Vec::with_capacity(n);
    let mut image_candidates = Vec::with_capacity(n);
    let mut icon_states = Vec::new();
    let mut flags = Vec::with_capacity(n * 4);
    let mut biome = Vec::with_capacity(n);
    let mut air = Vec::with_capacity(n * 2);
    let mut ore = Vec::with_capacity(n * 2);
    let mut scan = Vec::with_capacity(n * 2);
    let mut floor = Vec::with_capacity(n * 2);
    let mut junctions = Vec::with_capacity(n);
    let mut adjacency = Vec::with_capacity(n);
    let mut rivers = vec![0; n.div_ceil(8)];
    for (c, v) in visuals.into_iter().enumerate() {
        if c % 1024 == 0 {
            check_cancelled(cx)?;
        }
        let id = grid.level.turf[c];
        let class = grid.class(c);
        let image = if v.variant == 0 {
            class.image
        } else {
            class.icon_variants[usize::from(v.variant) - 1].0
        };
        let look = looks.index(LookKey {
            class: id,
            image,
            junction: v.junction,
            variant: v.variant,
        })?;
        if usize::from(look) == icon_states.len() {
            icon_states.push(smooth::icon_state(class, v));
        }
        let area = grid.level.area[c];
        cells.push(Cell {
            class: classes.index(id)?,
            area: areas.index(area)?,
            look,
            image,
            flags: u8::from(class.dense) | (u8::from(class.opaque) << 1),
        });
        let needs_init = image == 0 || v.deferred || smooth::corner(class, v.junction);
        let legacy_eager = area == AREA_CAVE || grid.landings.get(c) == Some(&true);
        image_candidates.push(!needs_init && legacy_eager);
        if needs_init || legacy_eager {
            plans.eager.push((c as u32, id));
        }
        if v.bleed {
            plans.bleed.push(c as u32);
        }
        let key = spec.biomes[usize::from(grid.level.biome[c])].key;
        biome.push(
            u8::try_from(biomes.index(key)?).map_err(|_| "generating_biome palette exceeds u8")?,
        );
        flags.extend(grid.flags[c].to_le_bytes());
        if grid.river[c] {
            rivers[c / 8] |= 1 << (c % 8);
        }
        gas.write_optional(class.gas.as_deref(), &mut air)?;
        minerals.write_optional(grid.mineral[c], &mut ore)?;
        let state = grid.mineral[c]
            .map(|id| spec.ore.minerals[&id].scan_state.as_str())
            .or(class.scan_state.as_deref());
        scans.write_optional(state, &mut scan)?;
        floors.write_optional(grid.floor[c], &mut floor)?;
        junctions.push(v.junction);
        adjacency.push(v.adjacent);
    }
    let columns = [
        ("generating_biome", biome),
        ("turf_flags", flags),
        ("planet_river", rivers),
        ("mineralType", ore),
        ("mineralAmt", grid.amount.clone()),
        ("scan_state", scan),
        ("turf_type", floor),
        ("smoothing_junction", junctions),
        ("air", air),
        ("atmos_adjacent_turfs", adjacency),
    ]
    .into_iter()
    .map(|(name, bytes)| ColumnData { name, bytes })
    .collect();
    cx.record_stage("encoding", encoding_started.elapsed());
    Ok(GeneratedLevel {
        data: LevelData {
            width: grid.level.width,
            height: grid.level.height,
            classes: classes.values,
            area_keys: areas.values,
            looks: looks.values,
            cells,
            columns,
        },
        plans,
        image_candidates,
        biome_keys: biomes.values,
        mineral_types: minerals.values,
        mineral_floors: floors.values,
        gas_strings: gas.values.into_iter().map(str::to_owned).collect(),
        scan_states: scans.values.into_iter().map(str::to_owned).collect(),
        icon_states,
        junction_classes: None,
    })
}

/// FNV-1a-64 with a version prefix. Integers are little endian; every vector
/// and UTF-8 string has a u64 element/byte count. Timings are excluded.
pub(crate) fn hash_level(level: &GeneratedLevel) -> u64 {
    struct Hash(u64);
    impl Hash {
        fn bytes(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
        }
        fn list<T>(&mut self, slice: &[T], mut write: impl FnMut(&mut Self, &T)) {
            self.bytes(&(slice.len() as u64).to_le_bytes());
            for item in slice {
                write(self, item);
            }
        }
        fn blob(&mut self, bytes: &[u8]) {
            self.bytes(&(bytes.len() as u64).to_le_bytes());
            self.bytes(bytes);
        }
        fn ids(&mut self, ids: &[u32]) {
            self.list(ids, |h, id| h.bytes(&id.to_le_bytes()));
        }
        fn strings(&mut self, strings: &[String]) {
            self.list(strings, |h, s| h.blob(s.as_bytes()));
        }
    }
    let mut h = Hash(0xcbf2_9ce4_8422_2325);
    let d = &level.data;
    h.bytes(b"planet-v2");
    h.bytes(&d.width.to_le_bytes());
    h.bytes(&d.height.to_le_bytes());
    h.ids(&d.classes);
    h.blob(&d.area_keys);
    h.list(&d.looks, |h, l| {
        h.bytes(&l.class.to_le_bytes());
        h.bytes(&l.image.to_le_bytes());
        h.bytes(&[l.junction]);
        h.bytes(&l.variant.to_le_bytes());
    });
    h.list(&d.cells, |h, c| {
        for index in [c.class, c.area, c.image, c.look] {
            h.bytes(&index.to_le_bytes());
        }
        h.bytes(&[c.flags]);
    });
    h.list(&d.columns, |h, c| {
        h.blob(c.name.as_bytes());
        h.blob(&c.bytes);
    });
    h.ids(&level.biome_keys);
    h.strings(&level.gas_strings);
    h.ids(&level.mineral_types);
    h.strings(&level.scan_states);
    h.ids(&level.mineral_floors);
    h.strings(&level.icon_states);
    if let Some(applies) = &level.junction_classes {
        h.bytes(b"junction-classes");
        h.list(applies, |h, enabled| h.bytes(&[u8::from(*enabled)]));
    }
    let p = &level.plans;
    for plan in [
        &p.objects,
        &p.mobs,
        &p.spawners,
        &p.megafauna,
        &p.anomalies,
        &p.eager,
    ] {
        h.list(plan, |h, (cell, id)| {
            h.bytes(&cell.to_le_bytes());
            h.bytes(&id.to_le_bytes());
        });
    }
    h.ids(&p.bleed);
    if !p.ruins.is_empty() {
        h.bytes(b"ruins");
        h.list(&p.ruins, |h, p| {
            h.bytes(&p.kind.to_le_bytes());
            for n in [p.rect.x, p.rect.y, p.rect.width, p.rect.height] {
                h.bytes(&n.to_le_bytes());
            }
        });
    }
    if !p.links.is_empty() {
        h.bytes(b"links");
        h.list(&p.links, |h, (cell, kind)| {
            h.bytes(&cell.to_le_bytes());
            h.bytes(&[u8::from(kind.is_some())]);
            if let Some(id) = kind {
                h.bytes(&id.to_le_bytes());
            }
        });
    }
    h.0
}

/// Path-canonical FNV-1a-64 digest of a `GeneratedLevel`: identical field coverage to
/// `hash_level`, except every `TypeId` is hashed by its DM path string so stored golden
/// values stay completely independent of `PreviewPaths` or VM class-id interning order.
#[cfg(test)]
pub(crate) fn hash_level_by_path<'a>(
    level: &GeneratedLevel,
    path_of: &(dyn Fn(TypeId) -> &'a str + 'a),
) -> u64 {
    struct Hash(u64);
    impl Hash {
        fn bytes(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
            }
        }
        fn list<T>(&mut self, slice: &[T], mut write: impl FnMut(&mut Self, &T)) {
            self.bytes(&(slice.len() as u64).to_le_bytes());
            for item in slice {
                write(self, item);
            }
        }
        fn blob(&mut self, bytes: &[u8]) {
            self.bytes(&(bytes.len() as u64).to_le_bytes());
            self.bytes(bytes);
        }
        fn ids(&mut self, ids: &[u32]) {
            self.list(ids, |h, id| h.bytes(&id.to_le_bytes()));
        }
        fn paths<'a>(&mut self, ids: &[TypeId], path_of: &(dyn Fn(TypeId) -> &'a str + 'a)) {
            self.list(ids, |h, &id| h.blob(path_of(id).as_bytes()));
        }
        fn strings(&mut self, strings: &[String]) {
            self.list(strings, |h, s| h.blob(s.as_bytes()));
        }
    }
    let mut h = Hash(0xcbf2_9ce4_8422_2325);
    let d = &level.data;
    h.bytes(b"planet-v2-path");
    h.bytes(&d.width.to_le_bytes());
    h.bytes(&d.height.to_le_bytes());
    h.paths(&d.classes, path_of);
    h.blob(&d.area_keys);
    h.list(&d.looks, |h, l| {
        h.blob(path_of(l.class).as_bytes());
        h.bytes(&l.image.to_le_bytes());
        h.bytes(&[l.junction]);
        h.bytes(&l.variant.to_le_bytes());
    });
    h.list(&d.cells, |h, c| {
        for index in [c.class, c.area, c.image, c.look] {
            h.bytes(&index.to_le_bytes());
        }
        h.bytes(&[c.flags]);
    });
    h.list(&d.columns, |h, c| {
        h.blob(c.name.as_bytes());
        h.blob(&c.bytes);
    });
    h.paths(&level.biome_keys, path_of);
    h.strings(&level.gas_strings);
    h.paths(&level.mineral_types, path_of);
    h.strings(&level.scan_states);
    h.paths(&level.mineral_floors, path_of);
    h.strings(&level.icon_states);
    if let Some(applies) = &level.junction_classes {
        h.bytes(b"junction-classes");
        h.list(applies, |h, enabled| h.bytes(&[u8::from(*enabled)]));
    }
    let p = &level.plans;
    for plan in [
        &p.objects,
        &p.mobs,
        &p.spawners,
        &p.megafauna,
        &p.anomalies,
        &p.eager,
    ] {
        h.list(plan, |h, (cell, id)| {
            h.bytes(&cell.to_le_bytes());
            h.blob(path_of(*id).as_bytes());
        });
    }
    h.ids(&p.bleed);
    if !p.ruins.is_empty() {
        h.bytes(b"ruins");
        h.list(&p.ruins, |h, p| {
            h.blob(path_of(p.kind).as_bytes());
            for n in [p.rect.x, p.rect.y, p.rect.width, p.rect.height] {
                h.bytes(&n.to_le_bytes());
            }
        });
    }
    if !p.links.is_empty() {
        h.bytes(b"links");
        h.list(&p.links, |h, (cell, kind)| {
            h.bytes(&cell.to_le_bytes());
            h.bytes(&[u8::from(kind.is_some())]);
            if let Some(id) = kind {
                h.blob(path_of(*id).as_bytes());
            }
        });
    }
    h.0
}

#[cfg(test)]
#[path = "stage2_tests.rs"]
mod tests;
