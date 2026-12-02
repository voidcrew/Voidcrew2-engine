use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::engine::jobs::{JobHandle, JobSpec};

const fn entry(name: &'static str, count: u8, call: api::BridgeFn) -> BridgeEntry {
    BridgeEntry {
        name,
        system: "level",
        min_args: count,
        max_args: count,
        call,
    }
}
pub(crate) fn entries() -> &'static [BridgeEntry] {
    const CALLS: &[BridgeEntry] = &[
        entry("rd_level_commit", 6, commit),
        entry("rd_level_release", 7, release_rect),
        entry("rd_region_contents", 5, contents),
        BridgeEntry { max_args: 6, ..entry("rd_region_touched", 5, touched) },
        entry("rd_area_turfs", 2, area_members),
        entry("rd_area_turf_count", 2, area_count),
        entry("rd_image_define", 2, define),
        entry("rd_world_hash", 5, hash),
    ];
    CALLS
}
fn word(cx: &BridgeCx, args: &[Val], i: usize) -> Result<u16, String> {
    api::arg_int(cx, args, i)?
        .try_into()
        .map_err(|_| format!("argument {} exceeds u16", i + 1))
}
fn rect(cx: &BridgeCx, a: &[Val]) -> Result<Rect, String> {
    let r = Rect {
        z: word(cx, a, 0)?,
        x: word(cx, a, 1)?,
        y: word(cx, a, 2)?,
        w: word(cx, a, 3)?,
        h: word(cx, a, 4)?,
    };
    r.check(cx.vm)?;
    Ok(r)
}
fn area(cx: &BridgeCx, v: Val) -> Result<u32, String> {
    if v.tag == 0x29 && cx.vm.heap().kind_of(v.data) == 0x0b {
        Ok(v.data)
    } else {
        Err("expected live area".into())
    }
}
fn tiles<'v>(cx: &'v BridgeCx) -> Result<&'v TileMap, String> {
    cx.vm
        .world
        .tiles
        .as_deref()
        .ok_or_else(|| "level operations require RUSTYOND_TILES=all".into())
}
fn ids(cx: &BridgeCx, ids: Vec<u32>) -> BridgeResult {
    Ok(BridgeOut::Value(object_list(cx, ids)))
}
fn object_list(cx: &BridgeCx, ids: Vec<u32>) -> Val {
    api::make_list(cx, &ids.into_iter().map(Val::object).collect::<Vec<_>>())
}
fn hash(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    Ok(BridgeOut::Value(api::make_text(
        cx,
        &format!("{:016x}", world_hash(cx.vm, r.z, r.x, r.y, r.w, r.h)),
    )))
}
fn contents(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    let mut tiles: Vec<_> = cx
        .vm
        .contents
        .borrow()
        .members_iter()
        .filter(|(id, _)| r.contains(**id))
        .map(|(&id, m)| (id, m.clone()))
        .collect();
    tiles.sort_unstable_by_key(|v| v.0);
    ids(
        cx,
        tiles.into_iter().flat_map(|(_, members)| members).collect(),
    )
}
fn touched(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    let mut out = vec![];
    if a.get(5).is_some_and(|v| v.truthy()) {
        tiles(cx)?.unbound_fields_in(r, &mut out);
    } else {
        tiles(cx)?.touched_in(r.z, r.x, r.y, r.w, r.h, &mut out);
    }
    ids(cx, out)
}
fn area_members(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let mut out = vec![];
    tiles(cx)?.area_tiles(area(cx, a[0])?, word(cx, a, 1)?, &mut out);
    ids(cx, out)
}
fn area_count(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let count = tiles(cx)?.area_tile_count(area(cx, a[0])?, word(cx, a, 1)?);
    Ok(BridgeOut::Value(Val::num(count as f32)))
}
fn release_rect(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    let stats = release(
        cx.vm,
        r.z,
        r.x,
        r.y,
        r.w,
        r.h,
        Proto {
            class: api::arg_class(cx, a, 5)?,
            area: area(cx, a[6])?,
        },
    )?;
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("tiles", Val::num(stats.tiles as f32)),
            ("freed_bytes", Val::num(stats.freed_bytes as f32)),
            ("previous_areas", object_list(cx, stats.previous_areas)),
            ("ms", api::make_num(stats.ms)),
        ],
    )))
}

pub(crate) fn receipt(cx: &BridgeCx, r: Rect, stats: InstallStats) -> BridgeOut {
    let areas = api::make_list(cx, &[]);
    for (id, n) in stats.area_tiles {
        cx.vm
            .lists()
            .set(areas.data, Val::object(id), Val::num(n as f32));
    }
    let eager = stats
        .eager
        .iter()
        .map(|&(i, _)| {
            Val::object(tile_id(
                r.x + (i % u32::from(r.w)) as u16,
                r.y + (i / u32::from(r.w)) as u16,
                r.z,
            ))
        })
        .collect::<Vec<_>>();
    BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("tiles", Val::num(stats.tiles as f32)),
            ("objects", Val::num(stats.objects as f32)),
            ("eager", Val::num(eager.len() as f32)),
            ("eager_tiles", api::make_list(cx, &eager)),
            ("previous_areas", object_list(cx, stats.previous_areas)),
            ("ms", api::make_num(stats.ms)),
            ("area_tiles", areas),
        ],
    ))
}
fn commit(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let job = JobHandle(u32::try_from(api::arg_int(cx, a, 0)?).map_err(|_| "invalid job")?);
    let index = usize::from(
        word(cx, a, 1)?
            .checked_sub(1)
            .ok_or("levels start at one")?,
    );
    let (z, x, y) = (word(cx, a, 2)?, word(cx, a, 3)?, word(cx, a, 4)?);
    let areas = api::list_items(cx, a[5])?
        .into_iter()
        .enumerate()
        .map(|(i, v)| Ok((u8::try_from(i).map_err(|_| "too many areas")?, area(cx, v)?)))
        .collect::<Result<Vec<_>, String>>()?;
    // The level fixture is the only other producer. Keep its existing receipt.
    let Ok(data) = cx
        .vm
        .engine
        .jobs
        .with_output(job, |levels: &Vec<LevelData>| levels.get(index).cloned())
    else {
        return crate::engine::planet::bridge::commit_level(cx, job, index, z, x, y, &areas);
    };
    let data = data.ok_or("missing job level")?;
    let r = Rect {
        z,
        x,
        y,
        w: data.width,
        h: data.height,
    };
    let stats = install(cx.vm, z, x, y, data, &areas)?;
    cx.vm.engine.jobs.record_commit(cx.vm.now.get(), job)?;
    Ok(receipt(cx, r, stats))
}

const REVIEWED: &[&str] = &[
    "/turf/open/floor/plating/mossy_stone",
    "/turf/open/floor/plating/rubble",
    "/turf/open/floor/plating/tunnel",
    "/turf/open/misc/asteroid/planetary_basalt/lava_land_surface",
    "/turf/open/misc/asteroid/sand/beach",
    "/turf/open/misc/asteroid/sand/beach/dense",
    "/turf/open/misc/asteroid/snow/breathable",
    "/turf/open/misc/dirt/dry",
    "/turf/open/misc/dirt/jungle",
    "/turf/open/misc/dirt/jungle/dark",
    "/turf/open/misc/dirt/jungle/wasteland",
    "/turf/open/misc/dirt/snow",
    "/turf/open/misc/dust",
    "/turf/open/misc/wasteland",
];

fn global(vm: &Vm, name: &str) -> Option<Val> {
    vm.string_ids(name).iter().find_map(|id| {
        let entries = &vm.global_vars.entries;
        let i = entries.binary_search_by_key(id, |e| e.0).ok()?;
        vm.globals.borrow().get(entries[i].1).copied()
    })
}
pub(crate) fn table(vm: &Vm, owner: &str, name: &str, key: Val) -> Option<Val> {
    // Voidcrew declares the GLOB caches as /var/global on its controller.
    // Those names resolve through the compiled global table. Smaller worlds
    // often store the same tables as normal controller instance fields.
    let list = vm.field_by_name(global(vm, owner)?, name)
        .filter(|v| v.tag == 0x28)
        .or_else(|| (owner == "GLOB").then(|| global(vm, name)).flatten())?;
    (list.tag == 0x28)
        .then(|| vm.lists().get(list.data, key))
        .flatten()
}

pub(super) fn stacked(vm: &Vm, z: u16) -> bool {
    let Some(mapping) = global(vm, "SSmapping") else {
        return false;
    };
    let index = Val::num(f32::from(z));
    let level = |name| {
        vm.field_by_name(mapping, name)
            .filter(|v| v.tag == 0x28)
            .map(|v| vm.lists().index_get(v.data, index))
    };
    level("z_level_to_plane_offset").is_some_and(|v| v.truthy())
        || level("z_level_to_stack").is_some_and(|v| v.tag == 0x28 && vm.lists().len(v.data) > 1)
}

pub(crate) fn class_field(vm: &Vm, class: u32, name: &str) -> Option<Val> {
    vm.string_ids(name)
        .into_iter()
        .find_map(|f| class_default_value(&vm.class_defaults, &vm.class_tags_rc, class, f))
}

// The exporter supplies the weighted roll. At definition time verify its result
// is in the reviewed domain; installing the chosen image performs no second roll.
fn reviewed_state(path: &str, state: &str) -> bool {
    let numbered = |prefix: &str, first: u8, last: u8| {
        state
            .strip_prefix(prefix)
            .is_some_and(|suffix| (first..=last).any(|n| n.to_string() == suffix))
    };
    match path {
        "/turf/open/floor/plating/rubble" => matches!(
            state,
            "rubblefull" | "rubbleslab" | "rubbleplate" | "rubblepillar"
        ),
        "/turf/open/floor/plating/tunnel" => matches!(
            state,
            "tunnelintact"
                | "tunneldirty"
                | "tunnelrusty"
                | "tunnelchess"
                | "tunnelchess2"
                | "tunnelhole"
                | "tunnelwastelandfull"
                | "tunnelwastelandfullvar"
                | "tunnelwasteland"
        ),
        "/turf/open/misc/asteroid/planetary_basalt/lava_land_surface" => {
            state == "basalt" || numbered("basalt", 0, 12)
        }
        "/turf/open/misc/asteroid/snow/breathable" => state == "snow" || numbered("snow", 0, 12),
        "/turf/open/misc/dirt/jungle/wasteland" => {
            state == "wasteland" || numbered("wasteland", 0, 12)
        }
        "/turf/open/misc/wasteland" => numbered("wasteland", 1, 33),
        "/turf/open/misc/dust" => numbered("dust", 1, 2),
        _ => true,
    }
}

/// Match the registered image in this world's gas context. A class can have
/// more than one row per state (e.g. different baseturfs). In that case the
/// caller must identify its row explicitly or leave those cells eager.
pub(crate) fn resolve_planet_images(
    vm: &Vm,
    class: u32,
    tile: &mut crate::engine::planet::spec::TileClass,
) -> Result<(), String> {
    let path = &vm.class_paths[class as usize];
    if !REVIEWED.contains(&path.as_str()) {
        tile.image = 0;
        for (image, _) in &mut tile.icon_variants {
            *image = 0;
        }
        return Ok(());
    }
    let mut by_state = BTreeMap::<String, Vec<u16>>::new();
    if let Some(tiles) = vm.world.tiles.as_deref() {
        for image in tiles.class_images(class) {
            let effective = |name| {
                vm.string_ids(name)
                    .into_iter()
                    .find_map(|field| tiles.image_value(image, field))
                    .or_else(|| class_field(vm, class, name))
            };
            let gas = effective("initial_gas_mix");
            if tile.gas.as_ref().is_some_and(|want| {
                !gas.is_some_and(|v| v.tag == 0x06 && vm.string_of(v.data) == *want)
            }) {
                continue;
            }
            let state = effective("icon_state")
                .filter(|v| v.tag == 0x06)
                .map(|v| vm.string_of(v.data))
                .unwrap_or_default();
            by_state.entry(state).or_default().push(image);
        }
    }
    let resolve = |id: &mut u16, state: &str| -> Result<(), String> {
        let matches = by_state.get(state).map(Vec::as_slice).unwrap_or_default();
        if *id != 0 && !matches.contains(id) {
            return Err(format!(
                "planet image {} does not match {path} state '{state}' and gas",
                *id
            ));
        }
        if *id == 0
            && let [only] = matches
        {
            *id = *only;
        }
        Ok(())
    };
    if tile.icon_variants.is_empty() {
        resolve(&mut tile.image, &tile.base_icon_state)?;
    }
    // Each exported ticket keeps its place. Repeated states encode the no-roll
    // probability independently of the conditional uniform suffix selection.
    for (id, state) in &mut tile.icon_variants {
        resolve(id, state)?;
    }
    Ok(())
}

fn class_path<'a>(vm: &'a Vm, value: Val) -> Option<&'a str> {
    if value.tag != 0x29 {
        return None;
    }
    vm.class_paths
        .get(vm.heap().class_of(value.data)? as usize)
        .map(String::as_str)
}

fn shared_air(vm: &Vm, gas: Val, air: Val) -> bool {
    gas.tag == 0x06
        && class_path(vm, air) == Some("/datum/gas_mixture/immutable/planetary/shared_turf")
        && table(vm, "GLOB", "planetary_shared_turf_air", gas) == Some(air)
        && table(vm, "SSair", "planetary", gas).and_then(|v| class_path(vm, v))
            == Some("/datum/gas_mixture/immutable/planetary")
}

pub(super) fn current_air(vm: &Vm, tiles: &TileMap, key: LookKey) -> bool {
    let from_row = |name| {
        vm.string_ids(name)
            .into_iter()
            .find_map(|f| tiles.image_value(key.image, f))
    };
    let Some(gas) =
        from_row("initial_gas_mix").or_else(|| class_field(vm, key.class, "initial_gas_mix"))
    else {
        return false;
    };
    from_row("air").is_some_and(|air| shared_air(vm, gas, air))
}
fn define(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let class = api::arg_class(cx, a, 0)?;
    if !REVIEWED.contains(&vm.class_paths[class as usize].as_str()) {
        return Err("class is not a reviewed direct turf".into());
    }
    let mut row = BTreeMap::new();
    for (k, v) in api::assoc_items(cx, a[1])? {
        if k.tag != 0x06 {
            return Err("image keys must be var names".into());
        }
        let name = vm.string_of(k.data);
        if name == "vis_contents" && v.tag == 0x28 && vm.lists().len(v.data) == 0 {
            continue;
        }
        if !matches!(
            name.as_str(),
            "flags_1"
                | "air"
                | "initial_gas_mix"
                | "baseturfs"
                | "name"
                | "icon_state"
                | "smoothing_groups"
                | "canSmoothWith"
        ) {
            return Err(format!("unsupported image var {name}"));
        }
        row.insert(name, v);
    }
    if !row
        .get("flags_1")
        .is_some_and(|v| v.tag == 0x2a && v.as_f32() as u32 & 32 != 0)
    {
        return Err("image has no INITIALIZED_1".into());
    }
    if let Some(state) = row
        .get("icon_state")
        .copied()
        .or_else(|| class_field(vm, class, "icon_state"))
    {
        if state.tag != 0
            && (state.tag != 0x06
                || !reviewed_state(&vm.class_paths[class as usize], &vm.string_of(state.data)))
        {
            return Err("icon_state outside the reviewed image domain".into());
        }
    }
    for name in ["smoothing_groups", "canSmoothWith"] {
        if let Some(signature) = class_field(vm, class, name).filter(|v| v.truthy()) {
            let cached = table(vm, "GLOB", "bitflag_lists", signature);
            if cached.is_none() || row.get(name).copied() != cached {
                return Err(format!("image {name} must use the interned bitflag list"));
            }
        }
    }
    let gas = row
        .get("initial_gas_mix")
        .copied()
        .or_else(|| {
            vm.string_ids("initial_gas_mix")
                .into_iter()
                .find_map(|f| class_default_value(&vm.class_defaults, &vm.class_tags_rc, class, f))
        })
        .ok_or("image has no gas string")?;
    let air = *row.get("air").ok_or("image has no shared air")?;
    if !shared_air(vm, gas, air) {
        return Err("shared turf air and the separate atmosphere above must be registered for the gas string".into());
    }
    match row.get("baseturfs").copied() {
        Some(v) if v.tag == 0x0a && vm.class_tags_rc.get(v.data as usize) == Some(&0x0a) => (),
        Some(v) if v.tag == 0x28 => {
            let list = vm.lists().items(v.data);
            let names = list
                .into_iter()
                .map(|p| {
                    vm.class_paths
                        .get(p.data as usize)
                        .filter(|_| p.tag == 0x0a)
                        .map(String::as_str)
                        .ok_or("bad baseturf path")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if names.is_empty()
                || table(
                    vm,
                    "GLOB",
                    "string_lists",
                    api::make_text(cx, &names.join("-")),
                ) != Some(v)
            {
                return Err("baseturf stack is not interned".into());
            }
        }
        _ => return Err("missing baseturfs path or interned stack".into()),
    }
    let mut fields = vec![];
    let mut aliases = std::collections::HashMap::new();
    for (name, v) in row {
        let ids = vm.string_ids(&name);
        if ids.is_empty() {
            return Err(format!("unknown image var {name}"));
        }
        let field = ids
            .iter()
            .copied()
            .find(|&f| {
                class_default_value(&vm.class_defaults, &vm.class_tags_rc, class, f).is_some()
            })
            .unwrap_or(ids[0]);
        fields.push((field, v));
        aliases.extend(
            ids.into_iter()
                .filter(|&alias| alias != field)
                .map(|alias| (alias, field)),
        );
    }
    fields.sort_unstable_by_key(|v| v.0);
    Ok(BridgeOut::Value(Val::num(f32::from(
        tiles(cx)?.define_image(class, fields, aliases, |row| {
            // Native rows survive even with no installed cells. A pinned list
            // supplies both counted edges and roots for cycle collection.
            let roots = row
                .iter()
                .map(|&(_, v)| v)
                .filter(|v| matches!(v.tag, 0x28 | 0x29))
                .collect();
            vm.lists().create_pinned(roots, false);
        })?,
    ))))
}

// Builds a synthetic worker result behind RUSTYOND_BRIDGE_TEST. The usual bridge
// commit, validation, appearance and release paths are shared with other producers.
pub(crate) const FIXTURE: BridgeEntry = BridgeEntry {
    max_args: 7,
    ..entry("rd_test_level", 6, fixture)
};
fn fixture(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let (w, h) = (word(cx, a, 0)?, word(cx, a, 1)?);
    if w == 0 || h == 0 || w > 1024 || h > 1024 {
        return Err("invalid fixture dimensions".into());
    }
    let class = api::arg_class(cx, a, 2)?;
    let image = word(cx, a, 3)?;
    let other = api::arg_class(cx, a, 4)?;
    let mode = word(cx, a, 5)?;
    let other_image = if mode == 3 { word(cx, a, 6)? } else { 0 };
    let n = usize::from(w) * usize::from(h);
    let spec = JobSpec {
        system: "level",
        seed: 0,
        latency_ticks: None,
        deadline_tick: None,
        bytes_hint: n * size_of::<Cell>(),
        run: Box::new(move |_| {
            let mixed = mode == 2 || mode == 3;
            let looks = vec![
                LookKey {
                    class,
                    image,
                    junction: 0,
                    variant: 0,
                },
                LookKey {
                    class: other,
                    image: other_image,
                    junction: 0,
                    variant: 0,
                },
            ];
            let cells = (0..n)
                .map(|i| {
                    let e = mixed && i % 2 == 1;
                    Cell {
                        class: u16::from(e),
                        area: u16::from(e),
                        look: u16::from(e),
                        image: if e { other_image } else { image },
                        flags: 0,
                    }
                })
                .collect();
            let columns = if mode == 1 {
                vec![ColumnData {
                    name: "smoothing_junction",
                    bytes: (0..n).map(|i| (i % 11) as u8).collect(),
                }]
            } else {
                vec![]
            };
            Ok(Box::new(vec![LevelData {
                width: w,
                height: h,
                classes: vec![class, other],
                area_keys: if mixed { vec![0, 1] } else { vec![0] },
                looks,
                cells,
                columns,
            }]))
        }),
    };
    let h = cx
        .vm
        .engine
        .jobs
        .submit(cx.vm.now.get(), spec)
        .ok_or("job queue full")?;
    Ok(BridgeOut::Value(Val::num(h.0 as f32)))
}
