//! Decode DM paths on the VM thread. The worker and its result own no DM references.
use super::*;
use crate::engine::jobs::{GenCx, JobOutput};
use std::cell::Cell;
#[path = "finish_air.rs"]
pub(crate) mod air;
pub(crate) use air::finish_air;

pub(super) const OPTIONS: &[&str] = &[
    "ore",
    "rivers",
    "ruins",
    "tile_classes",
    "bands",
    "dock_strip_rows",
    "wide_docks",
    "smooth_areas",
    "level_specs",
];

fn array<const N: usize>(cx: &BridgeCx, value: Val, name: &str) -> Result<[Val; N], String> {
    api::list_items(cx, value)?
        .try_into()
        .map_err(|_| format!("{name} must have {N} entries"))
}

fn text(cx: &BridgeCx, value: Val, name: &str) -> Result<String, String> {
    api::arg_text(cx, &[value], 0).map_err(|_| format!("{name} must be text"))
}

fn byte(value: Val, name: &str) -> Result<u8, String> {
    Ok(uint(value, name, 0, u8::MAX.into())? as u8)
}

fn word(value: Val, name: &str) -> Result<u16, String> {
    Ok(uint(value, name, 0, u16::MAX.into())? as u16)
}

fn boolean(value: Val, name: &str) -> Result<bool, String> {
    Ok(uint(value, name, 0, 1)? == 1)
}

/// Includes the class itself. Use compiled parent_type links, since DM permits reparenting.
pub(crate) fn ancestry(cx: &BridgeCx, id: TypeId) -> Vec<TypeId> {
    std::iter::successors(Some(id), |&c| {
        cx.vm
            .world.class_parents
            .get(c as usize)
            .copied()
            .filter(|&p| p != 0xffff && p != c && (p as usize) < cx.vm.class_paths.len())
    })
    .take(cx.vm.class_paths.len())
    .collect()
}

fn movable(cx: &BridgeCx, value: Val) -> Result<TypeId, String> {
    match value.tag {
        0x08 => class(cx, value, 0x08, "mob"),
        0x09 => class(cx, value, 0x09, "obj"),
        _ => Err("expected an obj or mob type path".into()),
    }
}

pub(crate) fn spawn_from_id(
    cx: &BridgeCx,
    id: TypeId,
    parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
) -> Spawn {
    let chain = parents.entry(id).or_insert_with(|| ancestry(cx, id));
    chain
        .iter()
        .find_map(
            |&parent| match cx.vm.class_paths[parent as usize].as_str() {
                "/obj/structure/ladder" => Some(Spawn::Ladder(id)),
                "/obj/structure/spawner" => Some(Spawn::Spawner(id)),
                "/obj/structure" => Some(Spawn::Structure(id)),
                _ => None,
            },
        )
        .unwrap_or(Spawn::Type(id))
}

fn spawn(
    cx: &BridgeCx,
    value: Val,
    parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
) -> Result<Spawn, String> {
    if value.tag == 0x06 && cx.vm.string_of(value.data) == "megafauna" {
        return Ok(Spawn::Megafauna);
    }
    let id = movable(cx, value)?;
    Ok(spawn_from_id(cx, id, parents))
}

pub(crate) struct VmSpecReader<'a, 'v, 'f>(pub(crate) &'a BridgeCx<'v, 'f>);

impl decode::SpecReader for VmSpecReader<'_, '_, '_> {
    type Value = Val;

    fn is_null(&self, v: Val) -> bool {
        v.tag == 0
    }

    fn text(&mut self, v: Val, key: &str) -> Result<String, String> {
        text(self.0, v, key)
    }

    fn number(&mut self, v: Val, key: &str) -> Result<f32, String> {
        number(v, key)
    }

    fn uint(&mut self, v: Val, key: &str, min: u32, max: u32) -> Result<u32, String> {
        uint(v, key, min, max)
    }

    fn flag(&mut self, v: Val, key: &str) -> Result<bool, String> {
        boolean(v, key)
    }

    fn list(&mut self, v: Val, _key: &str) -> Result<Vec<Val>, String> {
        api::list_items(self.0, v)
    }

    fn fields(
        &mut self,
        v: Val,
        required: &[&str],
        optional: &[&str],
    ) -> Result<BTreeMap<String, Val>, String> {
        let allowed = [required, optional].concat();
        let fields: BTreeMap<String, Val> = api::spec_fields(self.0, v, &allowed)?
            .into_iter()
            .collect();
        for &name in required {
            if !fields.contains_key(name) {
                return Err(format!("missing key '{name}'"));
            }
        }
        Ok(fields)
    }

    fn entries(&mut self, v: Val, _key: &str) -> Result<Vec<(Val, Val)>, String> {
        api::assoc_items(self.0, v)
    }

    fn class(&mut self, v: Val, tag: u8, what: &str) -> Result<TypeId, String> {
        class(self.0, v, tag, what)
    }

    fn spawn(
        &mut self,
        v: Val,
        parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
    ) -> Result<Spawn, String> {
        spawn(self.0, v, parents)
    }

    fn ore_pick(&mut self, v: Val) -> Result<OrePick, String> {
        if v.tag == 0x0a {
            class(self.0, v, 0x0a, "special turf").map(OrePick::SpecialTurf)
        } else {
            class(self.0, v, 0x09, "ore object").map(OrePick::Mineral)
        }
    }
}

pub(super) fn population(
    cx: &BridgeCx,
    options: Fields,
    parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
) -> Result<BiomePopulation, String> {
    decode::decode_population(&mut VmSpecReader(cx), options, parents)
}

fn groups(cx: &BridgeCx, value: Val) -> Result<Vec<i32>, String> {
    api::list_items(cx, value)?
        .into_iter()
        .map(|v| {
            i32::try_from(api::arg_int(cx, &[v], 0)?)
                .map_err(|_| "smoothing group exceeds i32".into())
        })
        .collect()
}

pub(crate) fn tile_class(cx: &BridgeCx, id: TypeId, value: Val) -> Result<TileClass, String> {
    let mut tile = TileClass {
        ancestors: ancestry(cx, id),
        ..TileClass::default()
    };
    for (key, v) in api::spec_fields(
        cx,
        value,
        &[
            "dense",
            "opaque",
            "gas",
            "turf_flags",
            "mineral_floor",
            "mineral_amount",
            "scan_state",
            "indestructible_floor",
            "smoothing_flags",
            "smoothing_groups",
            "can_smooth_with",
            "base_icon_state",
            "image",
            "icon_variants",
        ],
    )? {
        match key.as_str() {
            "dense" => tile.dense = boolean(v, &key)?,
            "opaque" => tile.opaque = boolean(v, &key)?,
            "gas" if v.tag != 0 => tile.gas = Some(text(cx, v, &key)?),
            "turf_flags" => tile.turf_flags = uint(v, &key, 0, u32::MAX)?,
            "mineral_floor" if v.tag != 0 => {
                tile.mineral_floor = Some(class(cx, v, 0x0a, "mined floor")?)
            }
            "mineral_amount" => tile.mineral_amount = byte(v, &key)?,
            "scan_state" if v.tag != 0 => tile.scan_state = Some(text(cx, v, &key)?),
            "indestructible_floor" => tile.indestructible_floor = boolean(v, &key)?,
            "smoothing_flags" => tile.smoothing_flags = byte(v, &key)?,
            "smoothing_groups" => tile.smoothing_groups = groups(cx, v)?,
            "can_smooth_with" => tile.can_smooth_with = groups(cx, v)?,
            "base_icon_state" => tile.base_icon_state = text(cx, v, &key)?,
            "image" => tile.image = word(v, &key)?,
            "icon_variants" => {
                for variant in api::list_items(cx, v)? {
                    let [image, state] = array(cx, variant, "icon variant")?;
                    tile.icon_variants.push((
                        word(image, "variant image")?,
                        text(cx, state, "variant state")?,
                    ));
                }
            }
            _ => (), // explicitly null, nullable property
        }
    }
    if tile.icon_variants.len() > usize::from(u16::MAX) {
        return Err("too many icon variants for u16".into());
    }
    crate::engine::level::bridge::resolve_planet_images(cx.vm, id, &mut tile)?;
    Ok(tile)
}

pub(super) fn parse(
    cx: &BridgeCx,
    terrain: PlanetSpec,
    options: Fields,
    population: BTreeMap<TypeId, BiomePopulation>,
    parents: BTreeMap<TypeId, Vec<TypeId>>,
) -> Result<PlanetSpecV2, String> {
    let mut spec = PlanetSpecV2::new(terrain)?;
    spec.population = population;
    spec.structure_parents = parents;
    let mut reader = VmSpecReader(cx);
    for (key, v) in options {
        match key.as_str() {
            "level_specs" => decode::decode_level_specs(&mut reader, &mut spec.level_specs, v)?,
            "ore" => spec.ore = decode::decode_ore_v2(&mut reader, v)?,
            "ruins" => spec.ruins = super::super::ruins::decode(cx, v)?,
            "rivers" if v.tag != 0 => {
                spec.rivers = Some(decode::decode_rivers(&mut reader, v, decode::RiverKeys::V2, &[])?)
            }
            "rivers" => (),
            "tile_classes" => {
                for (path, properties) in api::assoc_items(cx, v)? {
                    let id = class(cx, path, 0x0a, "turf")?;
                    spec.tile_classes
                        .insert(id, tile_class(cx, id, properties)?);
                }
            }
            "bands" => decode::decode_bands_v2(&mut reader, &mut spec.bands, v)?,
            "dock_strip_rows" => spec.dock_strip_rows = word(v, &key)?,
            "wide_docks" => spec.wide_docks = decode::decode_berths(&mut reader, v, true, 0)?,
            "smooth_areas" => spec.smooth_areas = decode::decode_smooth_areas(&mut reader, v)?,
            _ => unreachable!("planet options validated"),
        }
    }
    spec.validate()?;
    Ok(spec)
}

/// Hash nested wire records by contents, preserving weighted order and sharing-independent
/// identities. The memo also rejects cycles hidden in unused associative values of vectors.
pub(super) fn fingerprint(cx: &BridgeCx, value: Val) -> Result<u64, String> {
    fn visit(
        cx: &BridgeCx,
        v: Val,
        memo: &mut HashMap<u32, Option<u64>>,
        depth: usize,
    ) -> Result<u64, String> {
        let mut hash = DefaultHasher::new();
        v.tag.hash(&mut hash);
        match v.tag {
            0x06 => cx.vm.string_of(v.data).hash(&mut hash),
            0x28 => {
                if let Some(done) = memo.get(&v.data) {
                    return done.ok_or_else(|| "cyclic planet spec list".into());
                }
                if depth > 16 {
                    return Err("excess nesting in planet spec".into());
                }
                memo.insert(v.data, None);
                let keys = api::list_items(cx, v)?;
                keys.len().hash(&mut hash);
                for key in keys {
                    visit(cx, key, memo, depth + 1)?.hash(&mut hash);
                    let assoc = cx.frame.lists().get(v.data, key);
                    assoc
                        .map(|value| visit(cx, value, memo, depth + 1))
                        .transpose()?
                        .hash(&mut hash);
                }
                memo.insert(v.data, Some(hash.finish()));
            }
            _ => v.data.hash(&mut hash),
        }
        Ok(hash.finish())
    }
    visit(cx, value, &mut HashMap::new(), 0)
}

const PLAN_KINDS: [&str; 10] = [
    "eager",
    "objects",
    "mobs",
    "spawners",
    "megafauna",
    "anomalies",
    "bleed",
    "links",
    "ruins",
    "connectors",
];

enum Plan<'a> {
    Recipe(&'a [crate::engine::recipe_bridge::emit::Row]),
    Ruins(&'a [super::super::ruins::Placement], u32),
    Typed(&'a [(u32, TypeId)]),
    Committed(std::cell::Ref<'a, Vec<(u32, TypeId)>>),
    Cells(&'a [u32]),
    Links(&'a [(u32, Option<TypeId>)]),
}

impl Plan<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Ruins(entries, _) => entries.len(),
            Self::Typed(entries) => entries.len(),
            Self::Committed(entries) => entries.len(),
            Self::Recipe(rows) => rows.len(),
            Self::Cells(entries) => entries.len(),
            Self::Links(entries) => entries.len(),
        }
    }

    fn row(&self, cx: &BridgeCx, index: usize, depth: usize, width: u16, recipe: bool) -> Val {
        let (cell, path) = self.entry(index);
        let w = u32::from(width);
        let vars = match self {
            Self::Recipe(rows) => crate::engine::recipe_bridge::vars(cx, &rows[index].vars),
            _ => Val::null(),
        };
        let fields = [
            Val::num((cell % w) as f32),
            Val::num((cell / w) as f32),
            Val::num((depth + 1) as f32),
            path.map_or_else(Val::null, |data| Val {
                tag: cx.frame.world.class_tags[data as usize],
                data,
            }),
            vars,
        ];
        api::make_list(cx, if recipe { &fields } else { &fields[..4] })
    }

    fn entry(&self, index: usize) -> (u32, Option<TypeId>) {
        match self {
            Self::Ruins(entries, w) => {
                let p = entries[index];
                (u32::from(p.rect.y) * w + u32::from(p.rect.x), Some(p.kind))
            }
            Self::Typed(entries) => (entries[index].0, Some(entries[index].1)),
            Self::Committed(entries) => (entries[index].0, Some(entries[index].1)),
            Self::Recipe(rows) => (rows[index].cell, Some(rows[index].path)),
            Self::Cells(entries) => (entries[index], None),
            Self::Links(entries) => entries[index],
        }
    }
}

pub(crate) struct Output {
    pub(crate) recipe: Option<crate::engine::recipe_bridge::Details>,
    pub(crate) table: Option<super::super::table::TableDetails>,
    levels: Vec<LevelOutput>,
    pub(crate) hash: u64,
    pub(crate) gen_micros: u64,
    ruin_plan_micros: u64,
    turfs: BTreeMap<TypeId, usize>,
    ore: BTreeMap<TypeId, usize>,
    special_ore: BTreeSet<TypeId>,
    river: usize,
    caves: usize,
    stamped: RefCell<BTreeSet<usize>>,
}

use crate::engine::level::Rect as InstalledRect;
use crate::engine::tiles::{TileMap, tile_id, tile_xyz};

struct Installed {
    rect: InstalledRect,
    births: crate::engine::level::bands::Births,
    ordinary_air: bool,
    plane: Option<crate::engine::level::stack::Plane>,
    areas: Vec<u32>,
    lighting: Vec<u32>,
    cursor: Cell<usize>,
}

impl Installed {
    fn offset(&self, id: u32) -> Option<usize> {
        let (x,y,_) = tile_xyz(id);
        self.rect.contains(id).then(|| usize::from(y-self.rect.y) * usize::from(self.rect.w) + usize::from(x-self.rect.x))
    }

    fn current(&self, tiles: &TileMap, data: &emit::LevelData, id: u32) -> Option<usize> {
        let i = self.offset(id)?;
        let cell = &data.cells[i];
        let serial = self.births.serial(i)?;
        (serial != u32::MAX && serial == tiles.created_seq(id)
            && tiles.class_of(id) == Some(data.classes[usize::from(cell.class)])
            && tiles.area_of(id) == Some(self.areas[usize::from(cell.area)])).then_some(i)
    }
}

struct LevelOutput {
    installed: RefCell<Option<Installed>>,
    prepared: super::super::commit::Prepared,
    level: emit::GeneratedLevel,
    // Installing into a lit or stacked area can add eager cells. Retain the
    // original worker plan separately for conversion, retries and the replay hash.
    committed_eager: RefCell<Option<Vec<(u32, TypeId)>>>,
    offsets: Cell<[usize; PLAN_KINDS.len()]>,
    terrain_offset: Cell<usize>,
}

pub(super) fn generate(
    spec: &PlanetSpecV2,
    p: &GenParams,
    cx: &dyn GenCx,
) -> Result<JobOutput, String> {
    let result = emit::generate(spec, p, cx)?;
    let special_ore = spec.ore.special_turfs(p.band);
    Ok(Box::new(Output::from_generated(
        result.levels,
        result.hash,
        result.gen_micros,
        result.ruin_plan_micros,
        special_ore,
        None,
        cx,
    )?))
}

/// Drop all table and state borrows before any game callback can enter the bridge again.
pub(crate) fn placement(
    cx: &BridgeCx,
    args: &[Val],
    claim: bool,
) -> Result<super::super::ruins::Placement, String> {
    let handle = job(cx, args[0])?;
    let i = uint(args[1], "one-based ruin index", 1, 0xffffff)? as usize - 1;
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        let p = *out.levels[0]
            .level
            .plans
            .ruins
            .get(i)
            .ok_or("ruin index outside plan")?;
        if out.stamped.borrow().contains(&i) {
            return Err("ruin already stamped".into());
        }
        if claim {
            out.stamped.borrow_mut().insert(i);
        }
        Ok(p)
    })?
}

impl LevelOutput {
    fn new(level: emit::GeneratedLevel) -> Result<Self, String> {
        Ok(Self {
            prepared: super::super::commit::Prepared::new(&level)?,
            level, committed_eager: RefCell::default(), installed: RefCell::default(),
            offsets: Cell::default(), terrain_offset: Cell::new(0),
        })
    }

    fn publish_eager(&self, installed: Vec<(u32, TypeId)>) {
        let mut published = self.committed_eager.borrow_mut();
        let previous = published.as_deref().unwrap_or(&self.level.plans.eager);
        let consumed = &previous[..self.offsets.get()[0]];
        if consumed.is_empty() {
            *published = Some(installed);
            return;
        }
        // Keep rows already seen by DM. A lit area can add fallback cells on
        // either side of the old cursor, so a numeric cursor alone cannot merge.
        let seen: std::collections::HashSet<_> = consumed.iter().map(|v| v.0).collect();
        let mut next = consumed.to_vec();
        next.extend(installed.iter().filter(|v| !seen.contains(&v.0)));
        *published = Some(next);
    }

    fn plan(&self, index: usize) -> Plan<'_> {
        let plans = &self.level.plans;
        match PLAN_KINDS[index] {
            "eager" => {
                match std::cell::Ref::filter_map(self.committed_eager.borrow(), Option::as_ref) {
                    Ok(plan) => Plan::Committed(plan),
                    Err(_) => Plan::Typed(&plans.eager),
                }
            }
            "objects" => plans.recipe.as_ref().map_or(Plan::Typed(&plans.objects), |p| Plan::Recipe(&p.objects)),
            "mobs" => plans.recipe.as_ref().map_or(Plan::Typed(&plans.mobs), |p| Plan::Recipe(&p.mobs)),
            "connectors" => Plan::Recipe(plans.recipe.as_ref().map_or(&[], |p| p.connectors.as_slice())),
            "spawners" => Plan::Typed(&plans.spawners),
            "megafauna" => Plan::Typed(&plans.megafauna),
            "anomalies" => Plan::Typed(&plans.anomalies),
            "bleed" => Plan::Cells(&plans.bleed),
            "links" => Plan::Links(&plans.links),
            "ruins" => Plan::Ruins(&plans.ruins, u32::from(self.level.data.width)),
            _ => unreachable!("known plan kind"),
        }
    }
}

// Preserve the original first-use palette order, including on a one-level job.
fn palette<'a, T: Ord + 'a>(items: impl Iterator<Item = &'a T>) -> Vec<&'a T> {
    let mut seen = BTreeSet::new();
    items.filter(|v| seen.insert(*v)).collect()
}

impl Output {
    fn is_authored_recipe(&self) -> bool {
        self.levels
            .first()
            .is_some_and(|l| l.level.plans.recipe.is_some())
    }

    #[cfg(test)]
    pub(crate) fn generated_levels(&self) -> Vec<&emit::GeneratedLevel> {
        self.levels.iter().map(|l| &l.level).collect()
    }

    #[cfg(test)]
    pub(crate) fn special_ore(&self) -> &BTreeSet<TypeId> {
        &self.special_ore
    }

    #[cfg(test)]
    pub(crate) fn is_authored(&self) -> bool {
        self.is_authored_recipe()
    }

    pub(crate) fn from_generated(
        levels: Vec<emit::GeneratedLevel>,
        hash: u64,
        gen_micros: u64,
        ruin_plan_micros: u64,
        special_ore: BTreeSet<TypeId>,
        recipe: Option<crate::engine::recipe_bridge::Details>,
        cx: &dyn GenCx,
    ) -> Result<Self, String> {
        let mut turfs = BTreeMap::new();
        let mut ore = BTreeMap::new();
        let mut caves = 0;
        let mut river = 0;
        for level in &levels {
            super::super::check_cancelled(cx)?;
            for cell in &level.data.cells {
                *turfs
                    .entry(level.data.classes[usize::from(cell.class)])
                    .or_default() += 1;
                caves += usize::from(level.data.area_keys[usize::from(cell.area)] == AREA_CAVE);
            }
            let column = |name| {
                level
                    .data
                    .columns
                    .iter()
                    .find(|c| c.name == name)
                    .map(|c| &c.bytes)
                    .ok_or_else(|| format!("missing stage-2 output column {name}"))
            };
            for pair in column("mineralType")?.chunks_exact(2) {
                let index = usize::from(u16::from_le_bytes([pair[0], pair[1]]));
                if index != 0 {
                    *ore.entry(level.mineral_types[index - 1]).or_default() += 1;
                }
            }
            river += column("planet_river")?
                .iter()
                .map(|byte| byte.count_ones() as usize)
                .sum::<usize>();
        }
        Ok(Self {
            recipe,
            table: None,
            levels: levels
                .into_iter()
                .map(LevelOutput::new)
                .collect::<Result<_, String>>()?,
            hash,
            gen_micros,
            ruin_plan_micros,
            turfs,
            ore,
            special_ore,
            river,
            caves,
            stamped: RefCell::default(),
        })
    }

    pub(crate) fn from_recipe(levels: Vec<emit::GeneratedLevel>, hash: u64, gen_micros: u64,
        recipe: crate::engine::recipe_bridge::Details) -> Result<Self,String> {
        let mut turfs = BTreeMap::new();
        for level in &levels {
            for cell in &level.data.cells {
                *turfs.entry(level.data.classes[usize::from(cell.class)]).or_default() += 1;
            }
        }
        Ok(Self { levels: levels.into_iter().map(LevelOutput::new).collect::<Result<_,_>>()?,
            recipe:Some(recipe), table:None, hash, gen_micros, ruin_plan_micros:0, turfs, ore:BTreeMap::new(),
            special_ore:BTreeSet::new(), river:0,caves:0, stamped:RefCell::default() })
    }

    pub(crate) fn from_table(
        levels: Vec<emit::GeneratedLevel>,
        hash: u64,
        gen_micros: u64,
        table: super::super::table::TableDetails,
        special_ore: BTreeSet<TypeId>,
    ) -> Result<Self, String> {
        let mut turfs = BTreeMap::new();
        let mut ore = BTreeMap::new();
        for level in &levels {
            for cell in &level.data.cells {
                *turfs
                    .entry(level.data.classes[usize::from(cell.class)])
                    .or_default() += 1;
            }
            if let Some(col) = level.data.columns.iter().find(|c| c.name == "mineralType") {
                for pair in col.bytes.chunks_exact(2) {
                    let index = usize::from(u16::from_le_bytes([pair[0], pair[1]]));
                    if index != 0 {
                        *ore.entry(level.mineral_types[index - 1]).or_default() += 1;
                    }
                }
            }
        }
        Ok(Self {
            levels: levels
                .into_iter()
                .map(LevelOutput::new)
                .collect::<Result<_, _>>()?,
            recipe: None,
            table: Some(table),
            hash,
            gen_micros,
            ruin_plan_micros: 0,
            turfs,
            ore,
            special_ore,
            river: 0,
            caves: 0,
            stamped: RefCell::default(),
        })
    }

    fn count(&self, kind: usize) -> usize {
        self.levels.iter().map(|l| l.plan(kind).len()).sum()
    }

    // Transitional materialization for DM runtimes without level commit. This cursor
    // is independent of the placement plans and never changes the replay hash.
    fn take_terrain(&self, cx: &BridgeCx, max: usize) -> BridgeResult {
        // The transitional reader covers the surface level only.
        let surface = &self.levels[0];
        let level = &surface.level;
        let data = &level.data;
        let column = |name| {
            data.columns
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.bytes.as_slice())
                .ok_or_else(|| format!("missing planet column {name}"))
        };
        let biome = data
            .columns
            .iter()
            .find(|c| c.name == "generating_biome")
            .map(|c| c.bytes.as_slice());
        let river = column("planet_river")?;
        let ore = column("mineralType")?;
        let amount = column("mineralAmt")?;
        let floor = column("turf_type")?;
        let path = |id: u32| Val {
            tag: cx.frame.world.class_tags[id as usize],
            data: id,
        };
        let optional = |bytes: &[u8], i: usize, palette: &[u32]| {
            let index = u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]);
            index
                .checked_sub(1)
                .map_or_else(Val::null, |k| path(palette[usize::from(k)]))
        };
        let start = surface.terrain_offset.get();
        let end = start.saturating_add(max).min(data.cells.len());
        let w = usize::from(data.width);
        let mut rows = Vec::with_capacity(end - start);
        for i in start..end {
            let cell = &data.cells[i];
            rows.push(api::make_list(
                cx,
                &[
                    Val::num((i % w) as f32),
                    Val::num((i / w) as f32),
                    Val::num(1.),
                    path(data.classes[usize::from(cell.class)]),
                    biome.map_or_else(Val::null, |b| path(level.biome_keys[usize::from(b[i])])),
                    Val::num(f32::from(data.area_keys[usize::from(cell.area)])),
                    Val::num(f32::from(river[i / 8] & (1 << (i % 8)) != 0)),
                    optional(ore, i, &level.mineral_types),
                    Val::num(f32::from(amount[i])),
                    optional(floor, i, &level.mineral_floors),
                ],
            ));
        }
        let batch = api::make_list(cx, &rows);
        surface.terrain_offset.set(end);
        Ok(BridgeOut::Value(batch))
    }

    pub(super) fn info(&self, cx: &BridgeCx) -> BridgeOut {
        let data = &self.levels[0].level.data;
        let paths = |tag, ids: Vec<&TypeId>| {
            api::make_list(
                cx,
                &ids.into_iter()
                    .map(|&data| Val { tag, data })
                    .collect::<Vec<_>>(),
            )
        };
        let classes = palette(self.levels.iter().flat_map(|l| &l.level.data.classes));
        let biomes = palette(self.levels.iter().flat_map(|l| &l.level.biome_keys));
        let gas = palette(self.levels.iter().flat_map(|l| &l.level.gas_strings))
            .into_iter()
            .map(|v| api::make_text(cx, v))
            .collect::<Vec<_>>();
        let mut fields = vec![
            ("width", Val::num(f32::from(data.width))),
            ("height", Val::num(f32::from(data.height))),
            ("levels", Val::num(self.levels.len() as f32)),
            (
                "tiles",
                Val::num((data.cells.len() * self.levels.len()) as f32),
            ),
            ("terrain", Val::num(data.cells.len() as f32)),
            ("lighting", Val::num(self.levels.iter().filter_map(|l| l.installed.borrow().as_ref().map(|c| c.lighting.len())).sum::<usize>() as f32)),
            ("lighting_remaining", Val::num(self.levels.iter().filter_map(|l| l.installed.borrow().as_ref().map(|c| c.lighting.len() - c.cursor.get())).sum::<usize>() as f32)),
            ("cave_tiles", Val::num(self.caves as f32)),
            ("turf_types", paths(0x0a, classes)),
            ("biomes", paths(0x20, biomes)),
            ("gas_strings", api::make_list(cx, &gas)),
            ("hash", api::make_text(cx, &format!("{:016x}", self.hash))),
            ("gen_ms", api::make_num(self.gen_micros as f64 / 1000.)),
            ("ruin_plan_ms", api::make_num(self.ruin_plan_micros as f64 / 1000.)),
        ];
        if self.is_authored_recipe() {
            if let Some(recipe) = &self.recipe {
                fields.push(("areas", recipe.areas(cx)));
            } else if let Some(table) = &self.table {
                fields.push(("areas", table.areas(cx)));
                fields.push(("worker_ore", Val::num(if table.worker_ore { 1. } else { 0. })));
            }
        }
        for (i, name) in PLAN_KINDS.iter().enumerate() {
            if *name == "connectors" && !self.is_authored_recipe() {continue;}
            fields.push((name, Val::num(self.count(i) as f32)));
        }
        BridgeOut::Value(api::make_assoc(cx, &fields))
    }

    pub(super) fn dump(&self, cx: &BridgeCx) -> BridgeOut {
        let mut rows = vec![
            format!("hash\t{:016x}", self.hash),
            format!("river\t{}", self.river),
        ];
        for (&id, &count) in &self.turfs {
            let path = &cx.vm.class_paths[id as usize];
            rows.push(format!("turf\t{path}\t{count}"));
            if self.special_ore.contains(&id) {
                rows.push(format!("special_ore\t{path}\t{count}"));
            }
        }
        for (&id, &count) in &self.ore {
            rows.push(format!("ore\t{}\t{count}", cx.vm.class_paths[id as usize]));
        }
        for (i, name) in PLAN_KINDS.iter().enumerate() {
            if *name == "connectors" && !self.is_authored_recipe() {continue;}
            rows.push(format!("plan\t{name}\t{}", self.count(i)));
        }
        rows.sort_unstable();
        BridgeOut::Value(api::make_text(cx, &rows.join("\n")))
    }
}

pub(crate) fn prepare_level(cx: &BridgeCx, job: JobHandle, index: usize, z: u16, x: u16, y: u16,
    areas: &[(u8,u32)], options: Option<Val>, edge_smooth: bool) -> Result<(InstalledRect,crate::engine::level::bands::Install,f64),String> {
    use crate::engine::level::bands::Install;
    cx.vm.engine.jobs.with_output(job, |out: &Output| {
        let selected = out.levels.get(index).ok_or("missing planet job level")?;
        let start = std::time::Instant::now();
        let (perimeter, ordinary_air) = options.map(|opts| {
            if out.is_authored_recipe() && let Some(details) = out.recipe.as_ref() {
                details.commit_options(cx, index, &selected.level.data, opts)
            } else if let Some(table) = out.table.as_ref() {
                table.commit_options(cx, index, &selected.level.data, opts)
            } else {
                Err("authored commit options require a recipe job".into())
            }
        }).transpose()?.unwrap_or((None, false));
        let rect = InstalledRect {
            z,
            x,
            y,
            w: selected.level.data.width,
            h: selected.level.data.height,
        };
        let (data, columns) = selected.prepared.resolve(cx, &selected.level, perimeter.as_ref(), rect, edge_smooth)?;
        let convert_ms = start.elapsed().as_secs_f64()*1000.;
        let mut plan = Install::begin(
            cx.vm, rect, data, areas, selected.prepared.layout.clone(), columns,
            perimeter.is_some_and(|p| p.image_multiz),
        )?;
        if ordinary_air {
            plan.defer_horizontal_air();
        }
        Ok((rect,plan,convert_ms))
    })?
}

pub(crate) fn publish_level(cx: &BridgeCx, job: JobHandle, index: usize, rect: InstalledRect,
    plan: crate::engine::level::bands::Install, births: crate::engine::level::bands::Births) -> Result<(),String> {
    cx.vm.engine.jobs.with_output(job, |out: &Output| {
        let selected = &out.levels[index];
        selected.installed.replace(Some(Installed {
            ordinary_air: plan.stats.ordinary_air,
            rect,births,plane:plan.plane,areas:plan.areas,lighting:plan.stats.lighting,cursor:Cell::new(0),
        }));
        selected.publish_eager(plan.stats.eager);
    })
}

/// Peek up to `max` live lighting candidate tile IDs starting from the current cursor
/// for `depth_index` without advancing the cursor. Returns `(next_cursor, reached_end)`.
pub(crate) fn peek_lighting_batch(
    cx: &BridgeCx,
    handle: JobHandle,
    depth_index: usize,
    max: usize,
    out_ids: &mut Vec<u32>,
) -> Result<(usize, usize, bool), String> {
    out_ids.clear();
    let tiles = cx
        .vm
        .world
        .tiles
        .as_deref()
        .ok_or("lighting requires tiles")?;
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        let Some(level) = out.levels.get(depth_index) else {
            return Err("missing planet job level".into());
        };
        let guard = level.installed.borrow();
        let Some(c) = guard.as_ref() else {
            return Ok((0, 0, true));
        };
        let start = c.cursor.get();
        let total = c.lighting.len();
        let end = start.saturating_add(max).min(total);
        out_ids.reserve(end - start);
        for &id in &c.lighting[start..end] {
            if c.current(tiles, &level.level.data, id).is_some() {
                out_ids.push(id);
            }
        }
        Ok((end - start, end, end >= total))
    })?
}

/// Commit cursor progress for `depth_index` after a lighting batch has been installed.
pub(crate) fn advance_lighting_cursor(
    cx: &BridgeCx,
    handle: JobHandle,
    depth_index: usize,
    next_cursor: usize,
) -> Result<(), String> {
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        if let Some(level) = out.levels.get(depth_index)
            && let Some(c) = level.installed.borrow().as_ref()
        {
            c.cursor.set(next_cursor.min(c.lighting.len()));
        }
    })
}

const OBJECTS_KIND: usize = 1;

/// Return distinct `/obj` class paths scheduled in `plans.objects` for a classic
/// planet job, so DM can certify candidate classes once before native population.
pub(crate) fn object_types(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = job(cx, args[0])?;
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        if out.is_authored_recipe() {
            return BridgeOut::Value(api::make_list(cx, &[]));
        }
        let mut seen = BTreeSet::new();
        for level in &out.levels {
            for &(_, class) in &level.level.plans.objects {
                seen.insert(class);
            }
        }
        let vals: Vec<Val> = seen
            .into_iter()
            .map(|data| Val {
                tag: cx.frame.world.class_tags[data as usize],
                data,
            })
            .collect();
        BridgeOut::Value(api::make_list(cx, &vals))
    })
}

/// Peek up to `max` unconsumed `plans.objects` rows from a classic planet job without
/// advancing cursors. Returns `Ok(None)` for authored recipes (handled by DM).
/// Each output row is `(depth_0, cell_index, class_id, level_width)`.
/// Also returns `(per_depth_next_offsets, reached_end)`.
pub(crate) fn peek_objects_batch(
    cx: &BridgeCx,
    handle: JobHandle,
    max: usize,
    out_rows: &mut Vec<(usize, u32, TypeId, u16)>,
) -> Result<Option<(Vec<(usize, usize)>, bool)>, String> {
    out_rows.clear();
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        if out.is_authored_recipe() {
            return None;
        }
        let mut next_offsets = Vec::new();
        let mut remaining = max;
        for (depth, level) in out.levels.iter().enumerate() {
            let objects = &level.level.plans.objects;
            let start = level.offsets.get()[OBJECTS_KIND];
            if start >= objects.len() {
                continue;
            }
            if remaining == 0 {
                return Some((next_offsets, false));
            }
            let take = remaining.min(objects.len() - start);
            let end = start + take;
            let width = level.level.data.width;
            out_rows.reserve(take);
            for &(cell, class) in &objects[start..end] {
                out_rows.push((depth, cell, class, width));
            }
            next_offsets.push((depth, end));
            remaining -= take;
            if end < objects.len() {
                return Some((next_offsets, false));
            }
        }
        Some((next_offsets, true))
    })
}

/// Commit `plans.objects` cursor progress returned by `peek_objects_batch`.
pub(crate) fn advance_objects_cursor(
    cx: &BridgeCx,
    handle: JobHandle,
    next_offsets: &[(usize, usize)],
) -> Result<(), String> {
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        for &(depth, next) in next_offsets {
            if let Some(level) = out.levels.get(depth) {
                let mut offsets = level.offsets.get();
                offsets[OBJECTS_KIND] = next.min(level.level.plans.objects.len());
                level.offsets.set(offsets);
            }
        }
    })
}

/// Turf references keep their coordinates across ChangeTurf, including same-type replacements.
pub(super) fn image_current(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = job(cx, args[0])?;
    let depth = (uint(args[1], "depth", 1, u16::MAX.into())? - 1) as usize;
    let turf = args[2];
    let tiles = cx.vm.world.tiles.as_deref().ok_or("image lookup requires tiles")?;
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        let current = turf.tag == 0x29 && out.levels.get(depth).is_some_and(|level| {
            level.installed.borrow().as_ref().is_some_and(|c| {
                c.current(tiles, &level.level.data, turf.data).is_some()
                    && tiles.installed_image(turf.data) != 0
            })
        });
        BridgeOut::Value(Val::num(if current { 1. } else { 0. }))
    })
}

/// Publish the constructor's downward gas boundary after ordinary eager
/// initialization reaches this coordinate in the recipe's authored order.
pub(super) fn eager_vertical(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = job(cx, args[0])?;
    let depth = (uint(args[1], "depth", 1, u16::MAX.into())? - 1) as usize;
    let turf = args[2];
    let tiles = cx.vm.world.tiles.as_deref().ok_or("eager vertical publication requires tiles")?;
    let current = cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        turf.tag == 0x29 && out.is_authored_recipe() && out.levels.get(depth).is_some_and(|level| {
            level.installed.borrow().as_ref().is_some_and(|c| {
                c.ordinary_air && c.current(tiles, &level.level.data, turf.data).is_some()
                    && tiles.installed_image(turf.data) == 0
            })
        })
    })?;
    let replayed = current && cx.vm.field_by_name(turf, "flags_1").is_some_and(|v| v.as_f32() as u32 & 32 != 0)
        && crate::engine::level::vertical::eager_down(cx.vm, tiles, turf.data);
    Ok(BridgeOut::Value(Val::num(if replayed { 1. } else { 0. })))
}

pub(super) fn take(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = job(cx, args[0])?;
    let name = api::arg_text(cx, args, 1)?;
    let max = uint(args[2], "max", 0, u32::MAX)? as usize;
    if name == "lighting" || name == "lighting_unregistered" {
        let tiles = cx.vm.world.tiles.as_deref().ok_or("lighting requires tiles")?;
        let holder = cx.vm.alloc_string(crate::engine::lighting::names::HOLDER.into());
        let registry = (name == "lighting_unregistered")
            .then(|| cx.vm.world.lighting.get().map(|r| r.borrow()))
            .flatten();
        return cx.vm.engine.jobs.with_output(handle, |out: &Output| {
            let mut budget = max;
            let mut rows = Vec::new();
            for level in &out.levels {
                if budget == 0 { break }
                let guard = level.installed.borrow();
                let Some(c) = guard.as_ref() else { continue };
                let start = c.cursor.get();
                let end = start.saturating_add(budget).min(c.lighting.len());
                for &id in &c.lighting[start..end] {
                    if c.current(tiles, &level.level.data, id).is_some()
                        && !cx.vm.heap().get(id, holder).is_some_and(|v| v.truthy())
                        && !registry.as_ref().is_some_and(|lights| lights.receiver_at(id)) {
                        rows.push(Val::object(id));
                    }
                }
                c.cursor.set(end);
                budget -= end - start;
            }
            BridgeOut::Value(api::make_list(cx, &rows))
        });
    }
    if name == "terrain" {
        return cx
            .vm
            .engine
            .jobs
            .with_output(handle, |out: &Output| out.take_terrain(cx, max))?;
    }
    let kind = PLAN_KINDS
        .iter()
        .position(|&k| k == name)
        .ok_or_else(|| format!("unknown planet plan kind '{name}'"))?;
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        let mut rows = Vec::new();
        let authored = out.is_authored_recipe();
        if name == "connectors" && !authored {
            return Err("unknown planet plan kind 'connectors'".into());
        }
        if name == "objects" && authored && let Some(recipe) = &out.recipe {
            let start = recipe.object_cursor.get();
            let end = start.saturating_add(max).min(recipe.object_order.len());
            for &(depth, i) in &recipe.object_order[start..end] {
                let level = &out.levels[depth];
                rows.push(level.plan(kind).row(cx, i, depth, level.level.data.width, true));
            }
            recipe.object_cursor.set(end);
            return Ok(BridgeOut::Value(api::make_list(cx, &rows)));
        }
        for (depth, level) in out.levels.iter().enumerate() {
            if rows.len() == max {
                break;
            }
            let plan = level.plan(kind);
            let mut offsets = level.offsets.get();
            let start = offsets[kind];
            let end = start.saturating_add(max - rows.len()).min(plan.len());
            for i in start..end {
                rows.push(plan.row(cx, i, depth, level.level.data.width, authored));
            }
            offsets[kind] = end;
            level.offsets.set(offsets);
        }
        Ok(BridgeOut::Value(api::make_list(cx, &rows)))
    })?
}

/// Probe-only independent readback of the immutable, pre-install worker rows.
/// The DM probe compares actual turf vars/areas and classes at every coordinate.
pub(crate) const WORKER_ROWS: BridgeEntry = BridgeEntry {
    max_args:4, ..entry("rd_test_planet_rows", 3, worker_rows)
};
/// Compact readback for independently flooding every encoded depth in a probe.
pub(crate) const PASSABILITY: BridgeEntry = entry("rd_test_planet_passability", 2, |cx, args| {
    let handle = job(cx, args[0])?;
    let depth = uint(args[1], "depth", 1, 3)? as usize - 1;
    cx.vm.engine.jobs.with_output(handle, |out: &Output| {
        let data = &out.levels.get(depth).ok_or("missing depth")?.level.data;
        let wet = &data
            .columns
            .iter()
            .find(|col| col.name == "planet_river")
            .unwrap()
            .bytes;
        let cells: String = data
            .cells
            .iter()
            .enumerate()
            .map(|(i, c)| char::from(b'0' + (c.flags & 1) + 2 * ((wet[i / 8] >> (i % 8)) & 1)))
            .collect();
        Ok(BridgeOut::Value(api::make_text(cx, &cells)))
    })?
});
fn worker_rows(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let job = job(cx, args[0])?;
    let start = uint(args[1], "offset", 0, u32::MAX)? as usize;
    let count = uint(args[2], "count", 0, 512)? as usize;
    let depth = args.get(3).map_or(Ok(1), |&v| uint(v,"depth",1,256))? as usize - 1;
    cx.vm.engine.jobs.with_output(job, |out: &Output| {
        let level = &out.levels.get(depth).ok_or("missing worker depth")?.level;
        let d = &level.data;
        let col = |name| &d.columns.iter().find(|c| c.name == name).unwrap().bytes;
        let (biome, flags, river, ore, amt, scan, floor, junction) = (
            d.columns.iter().find(|c|c.name=="generating_biome").map(|c| &c.bytes),
            col("turf_flags"),
            col("planet_river"),
            col("mineralType"),
            col("mineralAmt"),
            col("scan_state"),
            col("turf_type"),
            col("smoothing_junction"),
        );
        let mut rows = vec![];
        for i in start..start.saturating_add(count).min(d.cells.len()) {
            let cell = d.cells[i];
            let nullable =
                |b: &[u8]| usize::from(u16::from_le_bytes([b[i * 2], b[i * 2 + 1]])).checked_sub(1);
            let path = |data| Val {
                tag: cx.frame.world.class_tags[data as usize],
                data,
            };
            rows.push(api::make_list(
                cx,
                &[
                    path(d.classes[usize::from(cell.class)]),
                    Val::num(f32::from(d.area_keys[usize::from(cell.area)])),
                    biome.and_then(|b| b.get(i))
                        .and_then(|&key| level.biome_keys.get(usize::from(key)).copied())
                        .map_or_else(Val::null, path),
                    Val::num(
                        u32::from_le_bytes(flags[4 * i..4 * i + 4].try_into().unwrap()) as f32,
                    ),
                    Val::num(f32::from((river[i / 8] >> (i % 8)) & 1)),
                    nullable(ore).map_or_else(Val::null, |j| path(level.mineral_types[j])),
                    Val::num(f32::from(amt[i])),
                    nullable(scan)
                        .map_or_else(Val::null, |j| api::make_text(cx, &level.scan_states[j])),
                    nullable(floor).map_or_else(Val::null, |j| path(level.mineral_floors[j])),
                    if level.junction_classes.as_ref().is_some_and(|a| !a[usize::from(cell.class)]) {
                        crate::engine::level::bridge::class_field(cx.vm, d.classes[usize::from(cell.class)], "smoothing_junction").unwrap_or_else(Val::null)
                    } else {
                        Val::num(f32::from(junction[i]))
                    },
                    api::make_text(cx, &level.icon_states[usize::from(cell.look)]),
                ],
            ));
        }
        Ok(BridgeOut::Value(api::make_list(cx, &rows)))
    })?
}
