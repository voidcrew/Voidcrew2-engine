//! Decode DM paths on the VM thread. The worker and its result own no DM references.
use super::*;
use crate::engine::jobs::{GenCx, JobOutput};
use std::cell::Cell;

pub(super) const OPTIONS: &[&str] = &[
    "ore",
    "rivers",
    "tile_classes",
    "bands",
    "dock_strip_rows",
    "smooth_areas",
];
pub(super) const BIOME_OPTIONS: &[&str] = &[
    "flora",
    "features",
    "mobs",
    "dangerous",
    "megafauna",
    "flora_chance",
    "feature_chance",
    "mob_chance",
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

fn weighted<T>(
    cx: &BridgeCx,
    value: Val,
    mut decode: impl FnMut(Val) -> Result<T, String>,
) -> Result<Weighted<T>, String> {
    api::assoc_items(cx, value)?
        .into_iter()
        .map(|(k, v)| Ok((decode(k)?, uint(v, "weight", 1, u32::MAX)?)))
        .collect()
}

/// Includes the class itself. Use compiled parent_type links, since DM permits reparenting.
fn ancestry(cx: &BridgeCx, id: TypeId) -> Vec<TypeId> {
    std::iter::successors(Some(id), |&c| {
        cx.vm
            .class_parents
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

fn spawn(
    cx: &BridgeCx,
    value: Val,
    parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
) -> Result<Spawn, String> {
    if value.tag == 0x06 && cx.vm.string_of(value.data) == "megafauna" {
        return Ok(Spawn::Megafauna);
    }
    let id = movable(cx, value)?;
    let chain = parents.entry(id).or_insert_with(|| ancestry(cx, id));
    Ok(chain
        .iter()
        .find_map(
            |&parent| match cx.vm.class_paths[parent as usize].as_str() {
                "/obj/structure/ladder" => Some(Spawn::Ladder(id)),
                "/obj/structure/spawner" => Some(Spawn::Spawner(id)),
                "/obj/structure" => Some(Spawn::Structure(id)),
                _ => None,
            },
        )
        .unwrap_or(Spawn::Type(id)))
}

pub(super) fn population(
    cx: &BridgeCx,
    options: Fields,
    parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
) -> Result<BiomePopulation, String> {
    let mut p = BiomePopulation::default();
    for (key, value) in options {
        let mut spawns = |v| weighted(cx, v, |k| spawn(cx, k, parents));
        match key.as_str() {
            "flora" => p.flora = spawns(value)?,
            "features" => p.features = spawns(value)?,
            "mobs" => p.mobs = spawns(value)?,
            "dangerous" => p.dangerous = spawns(value)?,
            "megafauna" => p.megafauna = weighted(cx, value, |k| class(cx, k, 0x08, "mob"))?,
            "flora_chance" => p.flora_chance = number(value, &key)?,
            "feature_chance" => p.feature_chance = number(value, &key)?,
            "mob_chance" => p.mob_chance = number(value, &key)?,
            _ => unreachable!("biome options validated"),
        }
    }
    Ok(p)
}

fn ore(cx: &BridgeCx, value: Val) -> Result<OreSpec, String> {
    let mut ore = OreSpec::default();
    let [walls, minerals] = record(cx, value, ["walls", "minerals"])?;
    for (k, v) in api::assoc_items(cx, minerals)? {
        let id = class(cx, k, 0x09, "ore object")?;
        let [chance, state] = record(cx, v, ["spread_chance", "scan_state"])?;
        ore.minerals.insert(
            id,
            Mineral {
                spread_chance: byte(chance, "spread_chance")?,
                scan_state: text(cx, state, "scan_state")?,
            },
        );
    }
    for (k, v) in api::assoc_items(cx, walls)? {
        let id = class(cx, k, 0x0a, "rock turf")?;
        let mut profiles = std::array::from_fn(|_| OreProfile::default());
        for (p, row) in profiles
            .iter_mut()
            .zip(array::<3>(cx, v, "ore wall profiles")?)
        {
            let [chance, choices] = record(cx, row, ["chance", "choices"])?;
            p.chance = byte(chance, "ore chance")?;
            p.choices = weighted(cx, choices, |k| {
                if k.tag == 0x0a {
                    class(cx, k, 0x0a, "special turf").map(OrePick::SpecialTurf)
                } else {
                    class(cx, k, 0x09, "ore object").map(OrePick::Mineral)
                }
            })?;
        }
        ore.walls.insert(id, profiles);
    }
    Ok(ore)
}

fn rivers(cx: &BridgeCx, value: Val) -> Result<RiverSpec, String> {
    let ([turf, nodes, chance, loss, detour], options) = record_with_options(
        cx,
        value,
        [
            "turf_type",
            "node_count",
            "spread_chance",
            "spread_loss",
            "detour_chance",
        ],
        &["biomes"],
    )?;
    let biomes = match options.get("biomes") {
        Some(&v) if v.tag != 0 => Some(
            api::list_items(cx, v)?
                .into_iter()
                .map(|k| class(cx, k, 0x20, "biome"))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        _ => None,
    };
    Ok(RiverSpec {
        turf_type: class(cx, turf, 0x0a, "river turf")?,
        node_count: byte(nodes, "node_count")?,
        spread_chance: number(chance, "spread_chance")?,
        spread_loss: number(loss, "spread_loss")?,
        detour_chance: number(detour, "detour_chance")?,
        biomes,
    })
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

fn tile_class(cx: &BridgeCx, id: TypeId, value: Val) -> Result<TileClass, String> {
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
    crate::engine::level::bridge::resolve_planet_images(cx.vm, id, &mut tile)?;
    Ok(tile)
}

fn band(cx: &BridgeCx, band: &mut ZoneBand, value: Val) -> Result<(), String> {
    for (key, v) in api::spec_fields(
        cx,
        value,
        &[
            "mob_chance_mult",
            "mob_upgrade_prob",
            "spawner_budget",
            "anomaly_budget",
            "megafauna_allowed",
            "anomalies",
        ],
    )? {
        match key.as_str() {
            "mob_chance_mult" => band.mob_chance_mult = number(v, &key)?,
            "mob_upgrade_prob" => band.mob_upgrade_prob = number(v, &key)?,
            "spawner_budget" => band.spawner_budget = word(v, &key)?,
            "anomaly_budget" => band.anomaly_budget = word(v, &key)?,
            "megafauna_allowed" => band.megafauna_allowed = boolean(v, &key)?,
            "anomalies" => {
                band.anomalies = weighted(cx, v, |k| class(cx, k, 0x09, "anomaly object"))?
            }
            _ => unreachable!("band options validated"),
        }
    }
    Ok(())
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
    for (key, v) in options {
        match key.as_str() {
            "ore" => spec.ore = ore(cx, v)?,
            "rivers" if v.tag != 0 => spec.rivers = Some(rivers(cx, v)?),
            "rivers" => (),
            "tile_classes" => {
                for (path, properties) in api::assoc_items(cx, v)? {
                    let id = class(cx, path, 0x0a, "turf")?;
                    spec.tile_classes
                        .insert(id, tile_class(cx, id, properties)?);
                }
            }
            "bands" => {
                for (b, row) in spec.bands.iter_mut().zip(array::<3>(cx, v, "bands")?) {
                    band(cx, b, row)?;
                }
            }
            "dock_strip_rows" => spec.dock_strip_rows = word(v, &key)?,
            "smooth_areas" => {
                for (areas, row) in
                    spec.smooth_areas
                        .iter_mut()
                        .zip(array::<2>(cx, v, "smooth_areas")?)
                {
                    if row.tag != 0 {
                        *areas = Some(
                            api::list_items(cx, row)?
                                .into_iter()
                                .map(|a| uint(a, "area key", 0, 1).map(|i| i as u8))
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                    }
                }
            }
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

const PLAN_KINDS: [&str; 9] = [
    "eager",
    "objects",
    "mobs",
    "spawners",
    "megafauna",
    "anomalies",
    "bleed",
    "links",
    "ruins",
];

enum Plan<'a> {
    Typed(&'a [(u32, TypeId)]),
    Committed(std::cell::Ref<'a, Vec<(u32, TypeId)>>),
    Cells(&'a [u32]),
}

impl Plan<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Typed(entries) => entries.len(),
            Self::Committed(entries) => entries.len(),
            Self::Cells(entries) => entries.len(),
        }
    }

    fn entry(&self, index: usize) -> (u32, Option<TypeId>) {
        match self {
            Self::Typed(entries) => (entries[index].0, Some(entries[index].1)),
            Self::Committed(entries) => (entries[index].0, Some(entries[index].1)),
            Self::Cells(entries) => (entries[index], None),
        }
    }
}

pub(super) struct Output {
    level: emit::GeneratedLevel,
    pub(super) hash: u64,
    gen_micros: u64,
    turfs: BTreeMap<TypeId, usize>,
    ore: BTreeMap<TypeId, usize>,
    special_ore: BTreeSet<TypeId>,
    river: usize,
    caves: usize,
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
    let [level]: [_; 1] = result
        .levels
        .try_into()
        .map_err(|_| "expected one generated planet level")?;
    let mut turfs = BTreeMap::new();
    let mut caves = 0;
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
    let mut ore = BTreeMap::new();
    for pair in column("mineralType")?.chunks_exact(2) {
        let index = usize::from(u16::from_le_bytes([pair[0], pair[1]]));
        if index != 0 {
            *ore.entry(level.mineral_types[index - 1]).or_default() += 1;
        }
    }
    let special_ore = spec
        .ore
        .walls
        .values()
        .flat_map(|profiles| &profiles[usize::from(p.band)].choices)
        .filter_map(|&(pick, _)| match pick {
            OrePick::SpecialTurf(id) => Some(id),
            _ => None,
        })
        .collect();
    let river = column("planet_river")?
        .iter()
        .map(|byte| byte.count_ones() as usize)
        .sum();
    Ok(Box::new(Output {
        level,
        hash: result.hash,
        gen_micros: result.gen_micros,
        turfs,
        ore,
        special_ore,
        river,
        caves,
        committed_eager: RefCell::default(),
        offsets: Cell::default(),
        terrain_offset: Cell::new(0),
    }))
}

impl Output {
    fn publish_eager(&self, installed: &[(u32, TypeId)]) {
        let mut published = self.committed_eager.borrow_mut();
        let previous = published.as_deref().unwrap_or(&self.level.plans.eager);
        if previous == installed {
            return;
        }
        let consumed = &previous[..self.offsets.get()[0]];
        if consumed.is_empty() {
            *published = Some(installed.to_vec());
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
            "objects" => Plan::Typed(&plans.objects),
            "mobs" => Plan::Typed(&plans.mobs),
            "spawners" => Plan::Typed(&plans.spawners),
            "megafauna" => Plan::Typed(&plans.megafauna),
            "anomalies" => Plan::Typed(&plans.anomalies),
            "bleed" => Plan::Cells(&plans.bleed),
            // These planners are supplied by WP-41 and WP-44.
            "ruins" | "links" => Plan::Cells(&[]),
            _ => unreachable!("known plan kind"),
        }
    }

    // Transitional materialization for DM runtimes without level commit. This cursor
    // is independent of all nine placement plans and never changes the replay hash.
    fn take_terrain(&self, cx: &BridgeCx, max: usize) -> BridgeResult {
        let level = &self.level;
        let data = &level.data;
        let column = |name| {
            data.columns
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.bytes.as_slice())
                .ok_or_else(|| format!("missing planet column {name}"))
        };
        let biome = column("generating_biome")?;
        let river = column("planet_river")?;
        let ore = column("mineralType")?;
        let amount = column("mineralAmt")?;
        let floor = column("turf_type")?;
        let path = |id: u32| Val {
            tag: cx.frame.class_tags[id as usize],
            data: id,
        };
        let optional = |bytes: &[u8], i: usize, palette: &[u32]| {
            let index = u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]);
            index
                .checked_sub(1)
                .map_or_else(Val::null, |k| path(palette[usize::from(k)]))
        };
        let start = self.terrain_offset.get();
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
                    path(level.biome_keys[usize::from(biome[i])]),
                    Val::num(f32::from(
                        data.area_keys[usize::from(cell.area)] == AREA_CAVE,
                    )),
                    Val::num(f32::from(river[i / 8] & (1 << (i % 8)) != 0)),
                    optional(ore, i, &level.mineral_types),
                    Val::num(f32::from(amount[i])),
                    optional(floor, i, &level.mineral_floors),
                ],
            ));
        }
        let batch = api::make_list(cx, &rows);
        self.terrain_offset.set(end);
        Ok(BridgeOut::Value(batch))
    }

    pub(super) fn info(&self, cx: &BridgeCx) -> BridgeOut {
        let data = &self.level.data;
        let paths = |tag, ids: &[TypeId]| {
            api::make_list(
                cx,
                &ids.iter()
                    .map(|&data| Val { tag, data })
                    .collect::<Vec<_>>(),
            )
        };
        let gas = self
            .level
            .gas_strings
            .iter()
            .map(|v| api::make_text(cx, v))
            .collect::<Vec<_>>();
        let mut fields = vec![
            ("width", Val::num(f32::from(data.width))),
            ("height", Val::num(f32::from(data.height))),
            ("levels", Val::num(1.)),
            ("tiles", Val::num(data.cells.len() as f32)),
            ("terrain", Val::num(data.cells.len() as f32)),
            ("cave_tiles", Val::num(self.caves as f32)),
            ("turf_types", paths(0x0a, &data.classes)),
            ("biomes", paths(0x20, &self.level.biome_keys)),
            ("gas_strings", api::make_list(cx, &gas)),
            ("hash", api::make_text(cx, &format!("{:016x}", self.hash))),
            ("gen_ms", api::make_num(self.gen_micros as f64 / 1000.)),
        ];
        for (i, name) in PLAN_KINDS.iter().enumerate() {
            fields.push((name, Val::num(self.plan(i).len() as f32)));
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
            rows.push(format!("plan\t{name}\t{}", self.plan(i).len()));
        }
        rows.sort_unstable();
        BridgeOut::Value(api::make_text(cx, &rows.join("\n")))
    }
}

pub(crate) fn commit_level(
    cx: &BridgeCx,
    job: JobHandle,
    index: usize,
    z: u16,
    x: u16,
    y: u16,
    areas: &[(u8, u32)],
) -> BridgeResult {
    use crate::engine::level::{self, Rect};
    cx.vm.engine.jobs.with_output(job, |out: &Output| {
        if index != 0 {
            return Err("missing planet job level".into());
        }
        let start = std::time::Instant::now();
        let data = super::super::commit::convert(cx, &out.level)?;
        let convert_ms = start.elapsed().as_secs_f64() * 1000.;
        let rect = Rect {
            z,
            x,
            y,
            w: data.width,
            h: data.height,
        };
        let stats = level::install(cx.vm, z, x, y, data, areas)?;
        // A failed install changes neither the exposed plan nor any cursor.
        out.publish_eager(&stats.eager);
        cx.vm.engine.jobs.record_commit(cx.vm.now.get(), job)?;
        let receipt = level::bridge::receipt(cx, rect, stats);
        if let BridgeOut::Value(list) = receipt {
            cx.vm.lists().set(
                list.data,
                api::make_text(cx, "convert_ms"),
                api::make_num(convert_ms),
            );
        }
        Ok(receipt)
    })?
}

pub(super) fn take(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = job(cx, args[0])?;
    let name = api::arg_text(cx, args, 1)?;
    let max = uint(args[2], "max", 0, u32::MAX)? as usize;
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
        let plan = out.plan(kind);
        let mut offsets = out.offsets.get();
        let start = offsets[kind];
        let end = start.saturating_add(max).min(plan.len());
        let mut rows = Vec::with_capacity(end - start);
        let w = u32::from(out.level.data.width);
        for i in start..end {
            let (cell, path) = plan.entry(i);
            rows.push(api::make_list(
                cx,
                &[
                    Val::num((cell % w) as f32),
                    Val::num((cell / w) as f32),
                    Val::num(1.),
                    path.map_or_else(Val::null, |data| Val {
                        tag: cx.frame.class_tags[data as usize],
                        data,
                    }),
                ],
            ));
        }
        let result = api::make_list(cx, &rows);
        offsets[kind] = end;
        out.offsets.set(offsets);
        BridgeOut::Value(result)
    })
}

/// Probe-only independent readback of the immutable, pre-install worker rows.
/// The DM probe compares actual turf vars/areas and classes at every coordinate.
pub(crate) const WORKER_ROWS: BridgeEntry = entry("rd_test_planet_rows", 3, worker_rows);
fn worker_rows(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let job = job(cx, args[0])?;
    let start = uint(args[1], "offset", 0, u32::MAX)? as usize;
    let count = uint(args[2], "count", 0, 512)? as usize;
    cx.vm.engine.jobs.with_output(job, |out: &Output| {
        let level = &out.level;
        let d = &level.data;
        let col = |name| &d.columns.iter().find(|c| c.name == name).unwrap().bytes;
        let (biome, flags, river, ore, amt, scan, floor, junction) = (
            col("generating_biome"),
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
                tag: cx.frame.class_tags[data as usize],
                data,
            };
            rows.push(api::make_list(
                cx,
                &[
                    path(d.classes[usize::from(cell.class)]),
                    Val::num(f32::from(d.area_keys[usize::from(cell.area)])),
                    path(level.biome_keys[usize::from(biome[i])]),
                    Val::num(
                        u32::from_le_bytes(flags[4 * i..4 * i + 4].try_into().unwrap()) as f32,
                    ),
                    Val::num(f32::from((river[i / 8] >> (i % 8)) & 1)),
                    nullable(ore).map_or_else(Val::null, |j| path(level.mineral_types[j])),
                    Val::num(f32::from(amt[i])),
                    nullable(scan)
                        .map_or_else(Val::null, |j| api::make_text(cx, &level.scan_states[j])),
                    nullable(floor).map_or_else(Val::null, |j| path(level.mineral_floors[j])),
                    Val::num(f32::from(junction[i])),
                    api::make_text(cx, &level.icon_states[usize::from(cell.look)]),
                ],
            ));
        }
        BridgeOut::Value(api::make_list(cx, &rows))
    })
}
