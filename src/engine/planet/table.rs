//! General terrain-table submission for DM-authored multi-z generators.
//! Decodes flat turf/area tables on the VM thread and runs ore, smoothing, and
//! level encoding on the worker thread through the same banded commit pipeline
//! used by recipe planets.
use super::bridge::{self as planet, v2};
use super::spec::{
    GenParams, LevelResult, NO_RUINS, OrePick, OreSpec, TileClass, TypeId, decode,
    emit::{self, Cell, ColumnData, GeneratedLevel, Grid, LevelData, LookKey, Palette, Plans},
    ore, smooth,
};
use crate::engine::{
    bridge::{self as api, BridgeCx, BridgeOut, BridgeResult},
    jobs::{GenCx, JobOutput, JobSpec},
    level::vertical::Vertical,
    random,
    recipe_bridge::{
        emit::Placements,
        perimeter::{self, Perimeter},
        smooth_images,
    },
};
use crate::runtime::Val;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

const MAX_TABLE_LEVELS: usize = 16;
const MAX_TABLE_CELLS: usize = 4_000_000;

pub(crate) struct TableDetails {
    pub(crate) classes: Vec<BTreeMap<TypeId, TileClass>>,
    pub(crate) extra_areas: Vec<Vec<TypeId>>,
    pub(crate) worker_ore: bool,
}

impl TableDetails {
    /// Slot 1 in DM is numeric zero (the layer's default area). Extra area type
    /// paths follow in first-use commit order.
    pub(crate) fn areas(&self, cx: &BridgeCx) -> Val {
        let levels = self
            .extra_areas
            .iter()
            .map(|areas| {
                let mut row = Vec::with_capacity(areas.len() + 1);
                row.push(Val::num(0.));
                row.extend(areas.iter().map(|&id| Val {
                    tag: cx.frame.world.class_tags[id as usize],
                    data: id,
                }));
                api::make_list(cx, &row)
            })
            .collect::<Vec<_>>();
        api::make_list(cx, &levels)
    }

    pub(crate) fn commit_options(
        &self,
        cx: &BridgeCx,
        depth: usize,
        data: &LevelData,
        options: Val,
    ) -> Result<(Option<Perimeter<'_>>, bool), String> {
        let interior = self
            .classes
            .get(depth)
            .ok_or("missing terrain table level")?;
        perimeter::parse_commit_options(cx, interior, data, options)
    }
}

struct LevelInput {
    turfs: Vec<TypeId>,
    areas: Vec<u8>,
    extra_areas: Vec<TypeId>,
    no_ruin: Vec<bool>,
    classes: BTreeMap<TypeId, TileClass>,
    smoothed_classes: BTreeSet<TypeId>,
    junction_images: BTreeMap<TypeId, BTreeMap<String, u16>>,
    vertical_eager: BTreeSet<TypeId>,
    smooth_areas: Vec<Option<Vec<u8>>>,
}

struct TableRequest {
    width: u16,
    height: u16,
    band: u8,
    seed: u64,
    levels: Vec<LevelInput>,
    ore: Option<OreSpec>,
}

fn value(cx: &BridgeCx, result: Result<Val, String>) -> BridgeResult {
    Ok(BridgeOut::Value(
        result.unwrap_or_else(|e| api::make_text(cx, &e)),
    ))
}

fn is_random_mineral(path: &str) -> bool {
    path == "/turf/closed/mineral/random" || path.starts_with("/turf/closed/mineral/random/")
}

fn positional_items(cx: &BridgeCx, v: Val, what: &str) -> Result<Vec<Val>, String> {
    let lists = cx.frame.lists();
    if v.tag != 0x28 || !lists.is_live(v.data) || lists.has_associations(v.data) {
        return Err(format!("{what} must be a positional list"));
    }
    Ok(lists.items(v.data))
}

fn compute_smooth_areas(
    cx: &BridgeCx,
    default_area: Option<TypeId>,
    extra_areas: &[TypeId],
) -> Vec<Option<Vec<u8>>> {
    let mut area_ids = Vec::with_capacity(extra_areas.len() + 1);
    area_ids.push(default_area);
    area_ids.extend(extra_areas.iter().copied().map(Some));
    let mut masks: Vec<Option<Vec<u8>>> = vec![None; area_ids.len()];
    let mut any_limited = false;
    for (idx, area_opt) in area_ids.iter().enumerate() {
        if let Some(area_id) = *area_opt
            && let Some(filter) = crate::engine::level::bridge::class_field(
                cx.vm,
                area_id,
                "area_limited_icon_smoothing",
            )
            && filter.tag == 0x0b
        {
            let mut matches = Vec::new();
            for (neighbor_idx, neighbor_opt) in area_ids.iter().enumerate() {
                if let Some(nid) = *neighbor_opt
                    && v2::ancestry(cx, nid).contains(&filter.data)
                {
                    matches.push(neighbor_idx as u8);
                }
            }
            masks[idx] = Some(matches);
            any_limited = true;
        }
    }
    if any_limited { masks } else { Vec::new() }
}

fn decode_request(cx: &BridgeCx, arg: Val) -> Result<(TableRequest, Option<u64>, u64), String> {
    let ([width, height, seed, band, deadline, levels_val], extra) = planet::record_with_options(
        cx,
        arg,
        ["width", "height", "seed", "band", "deadline", "levels"],
        &["ore"],
    )?;
    let w = planet::uint(width, "width", 1, 65535)? as u16;
    let h = planet::uint(height, "height", 1, 65535)? as u16;
    let seed = u64::from(planet::uint(seed, "seed", 1, 0xffffff)?);
    let band = planet::uint(band, "band", 0, 2)? as u8;
    let now = cx.vm.now.get();
    let deadline_tick = if deadline.tag == 0 {
        None
    } else {
        if deadline.tag != 0x2a || !deadline.as_f32().is_finite() {
            return Err("deadline must be finite or null".into());
        }
        let remaining = f64::from(deadline.as_f32()) - cx.vm.world.time.get();
        Some(now.saturating_add(
            (remaining / f64::from(cx.vm.world.tick_lag.get())).ceil() as u64,
        ))
    };
    let level_vals = positional_items(cx, levels_val, "levels")?;
    if level_vals.is_empty() || level_vals.len() > MAX_TABLE_LEVELS {
        return Err(format!("levels must have 1..={MAX_TABLE_LEVELS} entries"));
    }
    let cell_count = usize::from(w)
        .checked_mul(usize::from(h))
        .ok_or("table dimensions overflow")?;
    if cell_count.saturating_mul(level_vals.len()) > MAX_TABLE_CELLS {
        return Err(format!("terrain table exceeds {MAX_TABLE_CELLS} cells"));
    }
    let ore_spec = match extra.get("ore") {
        None | Some(Val { tag: 0, .. }) => None,
        Some(&v) => {
            let decoded = decode::decode_ore_v2(&mut v2::VmSpecReader(cx), v)?;
            if decoded.walls.is_empty() {
                None
            } else {
                Some(decoded)
            }
        }
    };

    let mut levels = Vec::with_capacity(level_vals.len());
    let mut hash = DefaultHasher::new();
    (w, h, seed, band, level_vals.len(), ore_spec.is_some()).hash(&mut hash);

    for (depth, level_val) in level_vals.into_iter().enumerate() {
        let ([turfs_val, classes_val], opt) = planet::record_with_options(
            cx,
            level_val,
            ["turfs", "classes"],
            &["areas", "default_area", "no_ruin"],
        )?;
        let default_area = match opt.get("default_area") {
            None | Some(Val { tag: 0, .. }) => None,
            Some(&v) => Some(planet::class(cx, v, 0x0b, "default_area")?),
        };
        let mut classes = BTreeMap::new();
        for (k, v) in api::assoc_items(cx, classes_val)? {
            let id = planet::class(cx, k, 0x0a, "turf")?;
            let mut tile = v2::tile_class(cx, id, v).map_err(|e| {
                format!(
                    "levels[{}].classes.{}: {e}",
                    depth + 1,
                    cx.vm.class_paths[id as usize]
                )
            })?;
            // Without worker-rolled ore, /turf/closed/mineral/random classes must run
            // DM Initialize() so they still roll veins and special mineral turfs.
            if ore_spec.is_none() && is_random_mineral(&cx.vm.class_paths[id as usize]) {
                tile.image = 0;
                for (img, _) in &mut tile.icon_variants {
                    *img = 0;
                }
            }
            classes.insert(id, tile);
        }
        if let Some(ore) = &ore_spec {
            for (&wall_id, profiles) in &ore.walls {
                if !classes.contains_key(&wall_id) {
                    continue;
                }
                for (pick, _) in profiles.iter().flat_map(|p| &p.choices) {
                    if let OrePick::SpecialTurf(special_id) = pick
                        && !classes.contains_key(special_id)
                    {
                        return Err(format!(
                            "levels[{}].classes: missing special ore turf {}",
                            depth + 1,
                            cx.vm.class_paths[*special_id as usize]
                        ));
                    }
                }
            }
        }
        let mut smoothed_classes = BTreeSet::new();
        let mut junction_images = BTreeMap::new();
        let mut vertical_eager = BTreeSet::new();
        let tiles_ref = cx.vm.world.tiles.as_deref();
        for (&id, class) in &classes {
            let path = &cx.vm.class_paths[id as usize];
            if tiles_ref.is_some_and(|tiles| tiles.certified.is_smoothed(path)) {
                smoothed_classes.insert(id);
            } else if class.smoothing_flags & 3 != 0 && !crate::engine::level::bridge::mineral(path)
            {
                junction_images.insert(id, smooth_images(cx, id, class)?);
            }
            let non_solid = tiles_ref
                .and_then(|tiles| tiles.vertical.get(id))
                .map_or_else(
                    || path.starts_with("/turf/open/openspace"),
                    |v| v != Vertical::Solid,
                );
            if non_solid && !tiles_ref.is_some_and(|tiles| tiles.see_through.is_class(id)) {
                vertical_eager.insert(id);
            }
        }

        let turf_items = positional_items(cx, turfs_val, "turfs")?;
        if turf_items.len() != cell_count {
            return Err(format!(
                "levels[{}].turfs: expected {cell_count} entries, got {}",
                depth + 1,
                turf_items.len()
            ));
        }
        let mut turfs = Vec::with_capacity(cell_count);
        for (i, v) in turf_items.into_iter().enumerate() {
            let id = planet::class(cx, v, 0x0a, "turf")
                .map_err(|e| format!("levels[{}].turfs[{}]: {e}", depth + 1, i + 1))?;
            if !classes.contains_key(&id) {
                return Err(format!(
                    "levels[{}].turfs[{}]: undeclared turf {}",
                    depth + 1,
                    i + 1,
                    cx.vm.class_paths[id as usize]
                ));
            }
            turfs.push(id);
        }

        let mut extra_areas: Vec<TypeId> = Vec::new();
        let mut area_slots: HashMap<TypeId, u8> = HashMap::new();
        let mut areas = vec![0u8; cell_count];
        if let Some(&areas_val) = opt.get("areas")
            && areas_val.tag != 0
        {
            let area_items = positional_items(cx, areas_val, "areas")?;
            if area_items.len() != cell_count {
                return Err(format!(
                    "levels[{}].areas: expected {cell_count} entries, got {}",
                    depth + 1,
                    area_items.len()
                ));
            }
            for (i, v) in area_items.into_iter().enumerate() {
                if v.tag == 0 || (v.tag == 0x2a && v.as_f32() == 0.) {
                    continue;
                }
                let id = planet::class(cx, v, 0x0b, "area")
                    .map_err(|e| format!("levels[{}].areas[{}]: {e}", depth + 1, i + 1))?;
                if Some(id) == default_area {
                    continue;
                }
                let slot = if let Some(&existing) = area_slots.get(&id) {
                    existing
                } else {
                    let next = u8::try_from(extra_areas.len() + 1).map_err(|_| {
                        format!("levels[{}].areas: more than 255 extra areas", depth + 1)
                    })?;
                    extra_areas.push(id);
                    area_slots.insert(id, next);
                    next
                };
                areas[i] = slot;
            }
        }

        let mut no_ruin = vec![false; cell_count];
        if let Some(&mask_val) = opt.get("no_ruin")
            && mask_val.tag != 0
        {
            let mask_items = positional_items(cx, mask_val, "no_ruin")?;
            if mask_items.len() != cell_count {
                return Err(format!(
                    "levels[{}].no_ruin: expected {cell_count} entries, got {}",
                    depth + 1,
                    mask_items.len()
                ));
            }
            for (i, v) in mask_items.into_iter().enumerate() {
                no_ruin[i] = v.truthy();
            }
        }

        let smooth_areas = compute_smooth_areas(cx, default_area, &extra_areas);
        turfs.hash(&mut hash);
        areas.hash(&mut hash);
        extra_areas.hash(&mut hash);
        no_ruin.hash(&mut hash);
        levels.push(LevelInput {
            turfs,
            areas,
            extra_areas,
            no_ruin,
            classes,
            smoothed_classes,
            junction_images,
            vertical_eager,
            smooth_areas,
        });
    }

    Ok((
        TableRequest {
            width: w,
            height: h,
            band,
            seed,
            levels,
            ore: ore_spec,
        },
        deadline_tick,
        hash.finish(),
    ))
}

fn build_level(
    req: &TableRequest,
    depth: usize,
    spec: &LevelInput,
    cx: &dyn GenCx,
) -> Result<GeneratedLevel, String> {
    let width = req.width;
    let height = req.height;
    let n = spec.turfs.len();
    let level_seed = random::stream(req.seed, depth as u64);
    let terrain = LevelResult {
        width,
        height,
        turf: spec.turfs.clone(),
        area: spec.areas.clone(),
        biome: Vec::new(),
    };
    let mut grid = Grid::from_table(terrain, spec.classes.clone(), &spec.no_ruin);
    if let Some(ore_spec) = &req.ore {
        let params = GenParams {
            seed: level_seed,
            width,
            height,
            band: req.band,
            levels: 1,
        };
        ore::place(&mut grid, ore_spec, &params, cx)?;
    }
    let visuals = smooth::bake(
        &smooth::Surface {
            level: &grid.level,
            classes: &spec.classes,
        },
        &spec.smooth_areas,
        false,
        level_seed,
        cx,
    )?;

    let (mut classes, mut looks) = (Palette::new(), Palette::new());
    let (mut gas, mut minerals, mut scans, mut floors) = (
        Palette::new(),
        Palette::new(),
        Palette::new(),
        Palette::new(),
    );
    let mut cells = Vec::with_capacity(n);
    let mut states = Vec::new();
    let mut flags = Vec::with_capacity(n * 4);
    let mut air = Vec::with_capacity(n * 2);
    let mut ore_col = Vec::with_capacity(n * 2);
    let mut scan_col = Vec::with_capacity(n * 2);
    let mut floor_col = Vec::with_capacity(n * 2);
    let mut junctions = Vec::with_capacity(n);
    let mut adjacent = Vec::with_capacity(n);
    let mut plans = Plans {
        recipe: Some(Placements::default()),
        ..Plans::default()
    };

    for (i, v) in visuals.into_iter().enumerate() {
        if i % usize::from(width) == 0 && cx.cancelled() {
            return Err("terrain table build cancelled".into());
        }
        let id = grid.level.turf[i];
        let class = &spec.classes[&id];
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
        if usize::from(look) == states.len() {
            let state = smooth::icon_state(class, v);
            if let Some(images) = spec.junction_images.get(&id) {
                looks.values[usize::from(look)].image = images.get(&state).copied().unwrap_or(0);
            }
            states.push(state);
        }
        let image = looks.values[usize::from(look)].image;
        if image == 0
            || v.deferred
            || smooth::corner(class, v.junction)
            || spec.vertical_eager.contains(&id)
        {
            plans.eager.push((i as u32, id));
        }
        cells.push(Cell {
            class: classes.index(id)?,
            image,
            area: u16::from(grid.level.area[i]),
            look,
            flags: u8::from(class.dense) | (u8::from(class.opaque) << 1),
        });
        let turf_flags = grid.flags[i] | if spec.no_ruin[i] { NO_RUINS } else { 0 };
        flags.extend(turf_flags.to_le_bytes());
        gas.write_optional(class.gas.as_deref(), &mut air)?;
        minerals.write_optional(grid.mineral[i], &mut ore_col)?;
        let scan_state = grid.mineral[i]
            .and_then(|ore_id| req.ore.as_ref().map(|o| o.minerals[&ore_id].scan_state.as_str()))
            .or(class.scan_state.as_deref());
        scans.write_optional(scan_state, &mut scan_col)?;
        floors.write_optional(grid.floor[i], &mut floor_col)?;
        junctions.push(v.junction);
        adjacent.push(v.adjacent);
    }

    let columns = [
        ("turf_flags", flags),
        ("planet_river", vec![0; n.div_ceil(8)]),
        ("mineralType", ore_col),
        ("mineralAmt", grid.amount),
        ("scan_state", scan_col),
        ("turf_type", floor_col),
        ("smoothing_junction", junctions),
        ("air", air),
        ("atmos_adjacent_turfs", adjacent),
    ]
    .into_iter()
    .map(|(name, bytes)| ColumnData { name, bytes })
    .collect();

    let junction_classes = classes
        .values
        .iter()
        .map(|id| spec.classes[id].smoothing_flags & 3 != 0 && !spec.smoothed_classes.contains(id))
        .collect();

    let data = LevelData {
        width,
        height,
        classes: classes.values,
        area_keys: (0..=spec.extra_areas.len() as u8).collect(),
        looks: looks.values,
        cells,
        columns,
    };

    Ok(GeneratedLevel {
        data,
        plans,
        image_candidates: vec![false; n],
        biome_keys: Vec::new(),
        gas_strings: gas.values.into_iter().map(str::to_owned).collect(),
        mineral_types: minerals.values,
        scan_states: scans.values.into_iter().map(str::to_owned).collect(),
        mineral_floors: floors.values,
        icon_states: states,
        junction_classes: Some(junction_classes),
    })
}

fn build(req: TableRequest, cx: &dyn GenCx) -> Result<JobOutput, String> {
    let start = Instant::now();
    let mut generated = Vec::with_capacity(req.levels.len());
    for (depth, spec) in req.levels.iter().enumerate() {
        generated.push(build_level(&req, depth, spec, cx)?);
    }
    let mut hash = 0x7461_626c_655f_7631u64;
    for (level, spec) in generated.iter().zip(&req.levels) {
        hash = random::stream(hash, emit::hash_level(level));
        for &area_id in &spec.extra_areas {
            hash = random::stream(hash, u64::from(area_id));
        }
    }
    let special_ore = req
        .ore
        .as_ref()
        .map(|o| o.special_turfs(req.band))
        .unwrap_or_default();
    let details = TableDetails {
        classes: req.levels.iter().map(|l| l.classes.clone()).collect(),
        extra_areas: req.levels.iter().map(|l| l.extra_areas.clone()).collect(),
        worker_ore: req.ore.is_some(),
    };
    let gen_micros = start.elapsed().as_micros() as u64;
    let output = v2::Output::from_table(generated, hash, gen_micros, details, special_ore)?;
    Ok(Box::new(output))
}

pub(crate) fn submit(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    value(
        cx,
        (|| {
            let (request, deadline_tick, fingerprint) = decode_request(cx, args[0])?;
            let now = cx.vm.now.get();
            let bytes_hint = usize::from(request.width)
                .saturating_mul(usize::from(request.height))
                .saturating_mul(request.levels.len())
                .saturating_mul(114);
            let spec = JobSpec {
                system: "planet",
                seed: request.seed,
                deadline_tick,
                latency_ticks: None,
                bytes_hint,
                run: Box::new(move |cx| build(request, cx)),
            };
            let handle = cx.vm.engine.jobs.submit_traced(now, spec, fingerprint, |a| {
                a.downcast_ref::<v2::Output>().map(|o| o.hash)
            });
            Ok(Val::num(handle.map_or(0, |h| h.0) as f32))
        })(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::planet::spec::{Mineral, OreProfile};
    use std::ops::Range;

    struct TestCx(u64);
    impl GenCx for TestCx {
        fn seed(&self) -> u64 {
            self.0
        }
        fn cancelled(&self) -> bool {
            false
        }
        fn set_progress(&self, _: u8) {}
        fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
            for (i, start) in (0..len).step_by(chunk).enumerate() {
                body(i, start..(start + chunk).min(len));
            }
        }
    }

    fn floor_class(image: u16, gas: &str) -> TileClass {
        TileClass {
            gas: Some(gas.into()),
            base_icon_state: "sand".into(),
            image,
            ..Default::default()
        }
    }

    fn wall_class(image: u16, floor: TypeId) -> TileClass {
        TileClass {
            dense: true,
            opaque: true,
            mineral_floor: Some(floor),
            mineral_amount: 0,
            smoothing_flags: 9,
            smoothing_groups: vec![1],
            can_smooth_with: vec![1],
            base_icon_state: "smoothrocks".into(),
            image,
            ..Default::default()
        }
    }

    #[test]
    fn table_build_encodes_smoothing_areas_and_no_ruin() {
        let floor = 10;
        let wall = 11;
        let water = 12;
        let classes: BTreeMap<TypeId, TileClass> = [
            (floor, floor_class(5, "o2=21")),
            (wall, wall_class(6, floor)),
            (water, floor_class(0, "n2=103")),
        ]
        .into();
        let req = TableRequest {
            width: 3,
            height: 3,
            band: 1,
            seed: 42,
            levels: vec![LevelInput {
                turfs: vec![
                    wall, wall, wall, //
                    wall, floor, water, //
                    wall, wall, wall,
                ],
                areas: vec![0, 0, 0, 0, 0, 1, 0, 0, 0],
                extra_areas: vec![99],
                no_ruin: vec![true, false, false, false, false, false, false, false, false],
                classes,
                smoothed_classes: BTreeSet::new(),
                junction_images: BTreeMap::new(),
                vertical_eager: [water].into(),
                smooth_areas: Vec::new(),
            }],
            ore: None,
        };
        let out = build(req, &TestCx(42)).unwrap();
        let out = out.downcast_ref::<v2::Output>().unwrap();
        let levels = out.generated_levels();
        assert_eq!(levels.len(), 1);
        let lv = levels[0];
        assert!(out.is_authored());
        assert_eq!(lv.data.area_keys, vec![0, 1]);
        // Only water (image=0 + vertical_eager) is in plans.eager.
        assert_eq!(lv.plans.eager, vec![(5, water)]);
        // Cell 0 has NO_RUINS bit (0x20 == NO_RUINS? check constant).
        let flags_col = &lv
            .data
            .columns
            .iter()
            .find(|c| c.name == "turf_flags")
            .unwrap()
            .bytes;
        let f0 = u32::from_le_bytes(flags_col[0..4].try_into().unwrap());
        let f4 = u32::from_le_bytes(flags_col[16..20].try_into().unwrap());
        assert_eq!(f0 & NO_RUINS, NO_RUINS);
        assert_eq!(f4 & NO_RUINS, 0);
        // Wall cells get smoothed icon_states ("smoothrocks-<junction>").
        let wall_cell = lv.data.cells[0];
        assert!(lv.icon_states[usize::from(wall_cell.look)].starts_with("smoothrocks-"));
        assert_eq!(lv.data.cells[5].area, 1);
    }

    #[test]
    fn table_build_rolls_ore_when_ore_spec_present() {
        let floor = 10;
        let rand_wall = 20;
        let ore_item = 30;
        let classes: BTreeMap<TypeId, TileClass> = [
            (floor, floor_class(5, "o2=21")),
            (rand_wall, wall_class(7, floor)),
        ]
        .into();
        let profile = OreProfile {
            chance: 100,
            choices: vec![(OrePick::Mineral(ore_item), 1)],
        };
        let ore = OreSpec {
            walls: [(rand_wall, [profile.clone(), profile.clone(), profile])].into(),
            minerals: [(
                ore_item,
                Mineral {
                    spread_chance: 0,
                    scan_state: "rock_Iron".into(),
                },
            )]
            .into(),
        };
        let req = TableRequest {
            width: 2,
            height: 2,
            band: 1,
            seed: 77,
            levels: vec![LevelInput {
                turfs: vec![rand_wall, rand_wall, floor, floor],
                areas: vec![0; 4],
                extra_areas: vec![],
                no_ruin: vec![false; 4],
                classes,
                smoothed_classes: BTreeSet::new(),
                junction_images: BTreeMap::new(),
                vertical_eager: BTreeSet::new(),
                smooth_areas: Vec::new(),
            }],
            ore: Some(ore),
        };
        let out = build(req, &TestCx(77)).unwrap();
        let out = out.downcast_ref::<v2::Output>().unwrap();
        let lv = out.generated_levels()[0];
        assert_eq!(lv.mineral_types, vec![ore_item]);
        assert_eq!(lv.scan_states, vec!["rock_Iron".to_string()]);
        let amt = &lv
            .data
            .columns
            .iter()
            .find(|c| c.name == "mineralAmt")
            .unwrap()
            .bytes;
        assert!(amt[0] >= 1 && amt[0] <= 3);
        assert!(amt[1] >= 1 && amt[1] <= 3);
        assert_eq!(amt[2], 0);
        assert!(out.table.as_ref().unwrap().worker_ore);
    }

    #[test]
    fn table_build_is_deterministic_for_same_input() {
        let floor = 10;
        let wall = 11;
        let make = || TableRequest {
            width: 4,
            height: 4,
            band: 0,
            seed: 12345,
            levels: vec![LevelInput {
                turfs: vec![
                    wall, wall, wall, wall, //
                    wall, floor, floor, wall, //
                    wall, floor, wall, wall, //
                    wall, wall, wall, wall,
                ],
                areas: vec![0; 16],
                extra_areas: vec![],
                no_ruin: vec![false; 16],
                classes: [
                    (floor, floor_class(5, "o2=21")),
                    (wall, wall_class(6, floor)),
                ]
                .into(),
                smoothed_classes: BTreeSet::new(),
                junction_images: BTreeMap::new(),
                vertical_eager: BTreeSet::new(),
                smooth_areas: Vec::new(),
            }],
            ore: None,
        };
        let a = build(make(), &TestCx(12345)).unwrap();
        let b = build(make(), &TestCx(12345)).unwrap();
        let a = a.downcast_ref::<v2::Output>().unwrap();
        let b = b.downcast_ref::<v2::Output>().unwrap();
        assert_eq!(a.hash, b.hash);
    }
}
