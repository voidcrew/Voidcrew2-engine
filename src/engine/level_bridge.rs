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
        BridgeEntry { max_args: 10, ..entry("rd_level_commit", 6, commit) },
        entry("rd_level_release", 7, release_rect),
        BridgeEntry { max_args: 10, ..entry("rd_level_commit_begin", 6, commit_begin) },
        entry("rd_level_release_begin", 7, release_begin),
        entry("rd_level_release_checked_begin", 7, session::checked_begin),
        entry("rd_cleanup_sync", 0, cleanup::sync),
        BridgeEntry { max_args: 8, ..entry("rd_region_released", 7, cleanup::released) },
        BridgeEntry { max_args: 4, ..entry("rd_level_band", 2, band) },
        BridgeEntry { max_args: 2, ..entry("rd_level_finish", 1, finish) },
        BridgeEntry { max_args: 3, ..entry("rd_level_cancel", 1, cancel) },
        entry("rd_region_pristine", 7, pristine),
        entry("rd_preserve_turf_refs", 2, preserve_turf_refs),
        entry("rd_region_contents", 5, contents),
        entry("rd_region_all_type", 6, region_all_type),
        BridgeEntry { max_args: 7, ..entry("rd_region_obligations", 5, cleanup::query) },
        BridgeEntry { max_args: 6, ..entry("rd_region_scrub_safe_signals", 5, cleanup::scrub_safe_signals) },
        entry("rd_movable_unload_certify", 2, movable_unload::certify),
        entry("rd_movable_spawn_certify", 2, movable_populate::certify),
        entry("rd_planet_object_types", 1, crate::engine::planet::bridge::v2::object_types),
        BridgeEntry { max_args: 7, ..entry("rd_planet_populate_objects", 6, movable_populate::populate_objects) },
        entry("rd_region_movable_candidates", 5, movable_unload::candidates),
        BridgeEntry { max_args: 6, ..entry("rd_region_bulk_delete_movables", 5, movable_unload::bulk_delete) },
        BridgeEntry { max_args: 6, ..entry("rd_region_touched", 5, touched) },
        entry("rd_region_turfs_with", 6, turfs_with),
        entry("rd_area_turfs", 2, area_members),
        entry("rd_area_turf_count", 2, area_count),
        entry("rd_class_vertical", 2, vertical::declare),
        entry("rd_class_see_through", 2, see_through::declare),
        entry("rd_vertical_stats", 5, vertical::stats),
        entry("rd_area_keep_members", 2, area_keep_members),
        entry("rd_area_count_type", 2, area_count_type),
        entry("rd_class_certify", 2, certify::certify),
        entry("rd_legacy_class_table", 0, legacy_class_table),
        entry("rd_image_define", 2, define),
        entry("rd_world_hash", 5, hash),
        entry("rd_level_finish_air", 6, crate::engine::planet::bridge::v2::finish_air),
    ];
    CALLS
}
fn word(cx: &BridgeCx, args: &[Val], i: usize) -> Result<u16, String> {
    api::arg_int(cx, args, i)?
        .try_into()
        .map_err(|_| format!("argument {} exceeds u16", i + 1))
}
pub(crate) fn rect(cx: &BridgeCx, a: &[Val]) -> Result<Rect, String> {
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
fn preserve_turf_refs(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let w = word(cx, a, 0)?;
    let h = word(cx, a, 1)?;
    if !(1..=1024).contains(&w) || !(1..=1024).contains(&h) {
        return Err("expected tile extent in 1..=1024".into());
    }
    let enabled = cx.vm.preserve_turf_refs(w, h);
    Ok(BridgeOut::Value(Val::num(if enabled { 1. } else { 0. })))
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

/// Same live class test as a DM loop over block(). No turf list allocation.
fn region_all_type(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let bounds = rect(cx, args)?;
    api::arg_class(cx, args, 5)?;
    let all = bounds.ids().all(|id| cx.vm.istype_value(cx.frame, Val::object(id), args[5]));
    Ok(BridgeOut::Value(Val::num(u8::from(all) as f32)))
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
fn pristine(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    let proto = Proto { class: api::arg_class(cx, a, 5)?, area: area(cx, a[6])? };
    let matches = tiles(cx)?.matches_pristine(r, proto)
        && !cx.vm.world.contents.borrow().vis.owners().any(|id| r.contains(id));
    Ok(BridgeOut::Value(Val::num(f32::from(matches))))
}
fn contents(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    let occupied = tiles(cx)?.occupied_tiles_in(r);
    let contents = cx.vm.world.contents.borrow();
    let mut members = Vec::new();
    for tile in occupied {
        members.extend_from_slice(contents.get(tile));
    }
    drop(contents);
    ids(cx, members)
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
/// Turfs in a rectangle where any of the listed variables is set. The last argument is
/// `list("name" = bits)`: with bits, the variable must have one of them, and with 0 it
/// only has to be true. Reads nothing in DM for the turfs it leaves out.
fn turfs_with(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = rect(cx, a)?;
    let mut masks: Vec<(u32, i64)> = vec![];
    for (name, bits) in api::assoc_items(cx, a[5])? {
        let name = api::arg_text(cx, &[name], 0)?;
        let bits = api::arg_int(cx, &[bits], 0)?;
        let ids = cx.vm.string_ids(&name);
        if ids.is_empty() {
            return Err(format!("unknown turf var {name}"));
        }
        masks.extend(ids.into_iter().map(|id| (id, bits)));
    }
    let fields: Vec<u32> = masks.iter().map(|&(f, _)| f).collect();
    let world = &cx.vm.world;
    let found = tiles(cx)?.tiles_with_value(
        r,
        &fields,
        |class, f| class_default_value(&world.class_defaults, &world.class_tags, class, f),
        |f, v| {
            let bits = masks.iter().find(|m| m.0 == f).map_or(0, |m| m.1);
            if bits == 0 { cx.vm.truthy(&v) } else { v.tag == 0x2a && v.as_f32() as i64 & bits != 0 }
        },
    );
    ids(cx, found)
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
/// Match the DM area rebuild: consume the first occurrence of each pending
/// departure, retaining the position of every later re-entry.
fn area_keep_members(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let mut members = api::list_items(cx, a[0])?;
    let cuts = api::list_items(cx, a[1])?;
    if !cuts.iter().all(|value| value.tag == 0x29 && is_tile(value.data)) {
        return Ok(BridgeOut::Value(Val::null()));
    }
    let mut remaining = std::collections::HashMap::<u32, usize>::new();
    for value in cuts {
        *remaining.entry(value.data).or_default() += 1;
    }
    members.retain(|value| {
        if value.tag == 0x29 && let Some(count) = remaining.get_mut(&value.data) && *count != 0 {
            *count -= 1;
            return false;
        }
        true
    });
    Ok(BridgeOut::Value(Val { tag: 0x28, data: cx.frame.lists().create(members, false) }))
}

/// Count the actual DM area list, including repeated entries, using the live
/// turf classes. A later stamp can change class even when area membership stays put.
fn area_count_type(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    api::arg_class(cx, a, 1)?;
    let map = tiles(cx)?;
    let mut by_class = std::collections::HashMap::new();
    let mut count: u32 = 0;
    for row in api::list_items(cx, a[0])? {
        for value in api::list_items(cx, row)? {
            let matches = if value.tag == 0x29 && is_tile(value.data) {
                let Some(class) = map.class_of(value.data) else { continue };
                *by_class.entry(class).or_insert_with(|| cx.vm.istype_value(cx.frame, value, a[1]))
            } else {
                cx.vm.istype_value(cx.frame, value, a[1])
            };
            count += u32::from(matches);
        }
    }
    Ok(BridgeOut::Value(Val::num(count as f32)))
}
#[path = "level/session.rs"]
mod session;
#[path = "level/cleanup.rs"]
pub(crate) mod cleanup;
#[path = "level/movable_unload.rs"]
pub(crate) mod movable_unload;
#[path = "level/movable_populate.rs"]
pub(crate) mod movable_populate;
pub(crate) use session::Sessions;
use session::{band,cancel,commit,commit_begin,finish,release_begin,release_rect};

const BANKS: &[&str] = &[
    "/turf/open/misc/asteroid/basalt",
    "/turf/open/misc/asteroid/basalt/lava_land_surface",
    "/turf/open/misc/asteroid/snow/icemoon/breathable",
];
const WALLS: &[&str] = &[
    "/turf/closed/mineral/random/volcanic/voidcrew",
    "/turf/closed/mineral/random/high_chance/volcanic/voidcrew",
    "/turf/closed/mineral/random/snow",
    "/turf/closed/mineral/random/beach",
];
/// The air-finishing path receives a class path without a VM argument.
pub(crate) fn reviewed(path: &str) -> bool {
    let world = crate::runtime::exec_ctx::ExecCtx::current_world();
    world.as_ref().and_then(|w| w.tiles.as_deref())
        .map_or_else(|| legacy_reviewed(path), |tiles| tiles.certified.reviewed(path))
}

pub(super) fn legacy_reviewed(path: &str) -> bool {
    REVIEWED.contains(&path) || BANKS.contains(&path) || WALLS.contains(&path)
}
pub(super) fn legacy_emitting(path: &str, state: &str) -> bool {
    BANKS[..2].contains(&path) && matches!(state, "basalt1" | "basalt2" | "basalt3" | "basalt5" | "basalt9")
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

pub(crate) fn global(vm: &Vm, name: &str) -> Option<Val> {
    vm.string_ids(name).iter().find_map(|id| {
        let entries = &vm.world.global_vars.entries;
        let i = entries.binary_search_by_key(id, |e| e.0).ok()?;
        vm.world.globals.borrow().get(entries[i].1).copied()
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

pub(crate) fn class_field(vm: &Vm, class: u32, name: &str) -> Option<Val> {
    vm.string_ids(name)
        .into_iter()
        .find_map(|f| class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f))
}

// The exporter supplies the weighted roll. At definition time verify its result
// is in the reviewed domain; installing the chosen image performs no second roll.
pub(super) fn legacy_state(path: &str, state: &str) -> bool {
    legacy_states(path).is_none_or(|states| states.iter().any(|s| s == state))
}

/// The engine's own copy of the game's terrain table (`rd_class_declarations()`,
/// the classes with a `legacy_version`), used only until the game certifies its
/// classes through `rd_class_certify`. `None` means any icon state. The game's
/// unit test `rustdream_class_tables` compares this copy through
/// `rd_legacy_class_table`, so it cannot drift from the certified table unseen.
fn legacy_states(path: &str) -> Option<Vec<String>> {
    let numbered = |prefix: &str, first: u8, last: u8, base: bool| -> Vec<String> {
        base.then(|| prefix.to_string()).into_iter().chain((first..=last).map(|n| format!("{prefix}{n}"))).collect()
    };
    let list = |states: &[&str]| states.iter().map(|s| s.to_string()).collect();
    Some(match path {
        "/turf/open/floor/plating/rubble" => list(&["rubblefull", "rubbleslab", "rubbleplate", "rubblepillar"]),
        "/turf/open/floor/plating/tunnel" => list(&[
            "tunnelintact", "tunneldirty", "tunnelrusty", "tunnelchess", "tunnelchess2", "tunnelhole",
            "tunnelwastelandfull", "tunnelwastelandfullvar", "tunnelwasteland",
        ]),
        "/turf/open/misc/asteroid/basalt" | "/turf/open/misc/asteroid/basalt/lava_land_surface" |
        "/turf/open/misc/asteroid/planetary_basalt/lava_land_surface" => numbered("basalt", 0, 12, true),
        "/turf/open/misc/asteroid/snow/icemoon/breathable" | "/turf/open/misc/asteroid/snow/breathable" => {
            numbered("snow", 0, 12, true)
        }
        "/turf/open/misc/dirt/jungle/wasteland" => numbered("wasteland", 0, 12, true),
        "/turf/open/misc/wasteland" => numbered("wasteland", 1, 33, false),
        "/turf/open/misc/dust" => numbered("dust", 1, 2, false),
        _ => return None,
    })
}

/// `rd_legacy_class_table()`: the legacy copy as path -> list("states", "emitting"),
/// states null for any. A debug call for the game's table test; it changes nothing.
fn legacy_class_table(cx: &BridgeCx, _a: &[Val]) -> BridgeResult {
    let texts = |items: Vec<String>| {
        let vals: Vec<Val> = items.iter().map(|s| api::make_text(cx, s)).collect();
        api::make_list(cx, &vals)
    };
    let mut rows = Vec::new();
    for path in REVIEWED.iter().chain(BANKS).chain(WALLS) {
        let states = legacy_states(path).map_or_else(Val::null, &texts);
        let emitting: Vec<String> = ["basalt1", "basalt2", "basalt3", "basalt5", "basalt9"]
            .iter()
            .filter(|s| legacy_emitting(path, s))
            .map(|s| s.to_string())
            .collect();
        let row = api::make_assoc(cx, &[("states", states), ("emitting", texts(emitting))]);
        rows.push((*path, row));
    }
    Ok(BridgeOut::Value(api::make_assoc(cx, &rows)))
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
    if !vm.world.tiles.as_deref().map_or_else(|| legacy_reviewed(path), |tiles| tiles.certified.reviewed(path)) {
        tile.image = 0;
        for (image, _) in &mut tile.icon_variants {
            *image = 0;
        }
        return Ok(());
    }
    let mut by_state = BTreeMap::<String, Vec<u16>>::new();
    if let Some(tiles) = vm.world.tiles.as_deref() {
        if let Some(appearance) = tiles.certified.smoothed(path) {
            appearance.validate_recipe(tile)?;
        }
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
            let state = (if mineral(path) { class_field(vm, class, "base_icon_state") } else { effective("icon_state") })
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

/// The worker's passability bit alone cannot certify a class with a live hook.
pub(super) fn image_passes_air(vm: &Vm, class: u32) -> bool {
    let open = vm.text_to_path("/turf/open");
    open.tag == 0x0a
        && !mineral(&vm.class_paths[class as usize])
        && vm.class_method(class as usize, "can_atmos_pass") == vm.class_method(open.data as usize, "can_atmos_pass")
        && class_field(vm, class, "can_atmos_pass").is_some_and(|v| matches!(v.as_f32(), 1. | -1.))
        && ["blocks_air", "density", "requires_activation", "_listen_lookup"].iter()
            .all(|name| !class_field(vm, class, name).is_some_and(|v| v.truthy()))
}

pub(crate) fn shared_air(vm: &Vm, gas: Val, air: Val) -> bool {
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
    let path = &vm.class_paths[key.class as usize];
    if !tiles.certified.reviewed(path) { return false; }
    if mineral(path) { return true; }
    let Some(gas) =
        from_row("initial_gas_mix").or_else(|| class_field(vm, key.class, "initial_gas_mix"))
    else {
        return false;
    };
    from_row("air").is_some_and(|air| shared_air(vm, gas, air))
}
pub(super) fn source_obligation(vm: &Vm, tiles: &TileMap, look: LookKey) -> bool {
    let path = vm.class_paths[look.class as usize].as_str();
    vm.string_ids("icon_state").into_iter().find_map(|field| tiles.image_value(look.image, field))
        .or_else(|| class_field(vm, look.class, "icon_state"))
        .is_some_and(|v| v.tag == 6 && tiles.certified.emitting(path, &vm.string_of(v.data)))
}
pub(crate) fn mineral(path: &str) -> bool {
    path == "/turf/closed/mineral" || path.starts_with("/turf/closed/mineral/")
}

pub(super) fn image_field(key: &str) -> bool {
    matches!(key, "flags_1" | "planetary_atmos" | "directional_opacity" | "air" | "initial_gas_mix"
        | "baseturfs" | "name" | "icon_state" | "smoothing_groups" | "canSmoothWith")
}

fn define_rock_overlay(cx: &BridgeCx, class: u32, row: &mut BTreeMap<String, Val>) -> Result<(), String> {
    let vm = cx.vm;
    let overlay = row.remove("wall_overlay").ok_or("missing static wall_overlay")?;
    let app = if overlay.tag == 0x29 && class_path(vm, overlay) == Some("/mutable_appearance") {
        let _site = crate::runtime::reclaim::Site::enter(crate::runtime::reclaim::SITE_LEVEL_BRIDGE);
        vm.read_appearance(cx.frame, overlay)
    } else { overlay };
    if app.tag != crate::runtime::APPEARANCE { return Err("expected wall appearance".into()) }
    // Appearance entries omit engine defaults. Reject overlays with their own
    // filters, children, colour, transparency, offsets or transforms.
    let allowed = ["icon","icon_state","layer","plane","appearance_flags"].map(|name| vm.alloc_name(name));
    if !vm.appearances.borrow().entries.get(app.data as usize).is_some_and(|entry|
        entry.entries().all(|(id,_)| id >= u32::MAX-3 || allowed.contains(&id))) {
        return Err("wall_overlay must be a static rock mask".into());
    }
    let field = |name: &str| vm.appearance_field(app, vm.alloc_name(name));
    let icon = field("icon");
    let state = field("icon_state");
    if icon.tag != 0x0c || vm.icon_store.resource_name(icon.data).is_none_or(|p| p.replace('\\', "/") != "icons/turf/mining.dmi")
        || state.tag != 0x06 || vm.string_of(state.data) != "rock"
        || field("layer") != Val::num(-1.) || field("appearance_flags") != Val::num(8.) || field("plane") != Val::num(-5.) {
        return Err("expected mining.dmi rock with RESET_TRANSFORM on WALL_PLANE".into());
    }
    let overlays = vm.special_list_ids()[0];
    let cached = tiles(cx)?.class_images(class).into_iter()
        .filter_map(|i| tiles(cx).ok()?.image_value(i, overlays))
        .find(|v| vm.lists().items(v.data) == [app]);
    row.insert("overlays".into(), cached.unwrap_or_else(|| api::make_list(cx, &[app])));
    Ok(())
}

fn define(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let class = api::arg_class(cx, a, 0)?;
    let path = vm.class_paths[class as usize].as_str();
    let wall = mineral(path);
    let registry = &tiles(cx)?.certified;
    if !registry.reviewed(path) {
        return Err("class is not a reviewed direct turf".into());
    }
    let smoothed = registry.smoothed(path);
    let static_overlay = registry.static_overlay(path);
    let mut row = BTreeMap::new();
    for (k, v) in api::assoc_items(cx, a[1])? {
        if k.tag != 0x06 {
            return Err("image keys must be var names".into());
        }
        let name = vm.string_of(k.data);
        if name == "vis_contents" && v.tag == 0x28 && vm.lists().len(v.data) == 0 {
            continue;
        }
        let appearance_field = smoothed.is_some() && matches!(name.as_str(), "icon" | "transform" | "no_rock_mask");
        let overlay_field = !wall && static_overlay.is_some() && name == "static_overlay";
        if !image_field(&name)
            && !appearance_field
            && !overlay_field
            && !matches!(name.as_str(), "version" | "wall_overlay")
        {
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
    let state = row
        .get("icon_state")
        .copied()
        .or_else(|| class_field(vm, class, "icon_state")).unwrap_or_else(Val::null);
    let allowed = match state.tag {
        0 => registry.permits_null(path),
        0x06 => registry.reviewed_state(path, &vm.string_of(state.data)),
        _ => false,
    };
    if !allowed {
        return Err("icon_state outside the reviewed image domain".into());
    }
    for name in ["smoothing_groups", "canSmoothWith"] {
        if let Some(signature) = class_field(vm, class, name).filter(|v| v.truthy()) {
            let cached = table(vm, "GLOB", "bitflag_lists", signature);
            if cached.is_none() || row.get(name).copied() != cached {
                return Err(format!("image {name} must use the interned bitflag list"));
            }
        }
    }
    let version = match row.remove("version") {
        Some(v) if v == Val::num(3.) => 3,
        None if registry.is_legacy() && REVIEWED.contains(&path) => 2,
        None => 3,
        _ => return Err("unsupported image version".into()),
    };
    if let Some(appearance) = smoothed.as_ref() {
        appearance.check_image(cx, class, &mut row)?;
    } else if version >= 3 {
        let initial = class_field(vm,class,"flags_1").filter(|v| v.tag == 0x2a).map_or(0, |v| v.as_f32() as u32);
        let required = initial | 32 | if wall { 1 << 13 } else { 0 };
        if row["flags_1"] != Val::num(required as f32) { return Err("image flags differ from reviewed initializer".into()) }
    }
    if wall {
        if row.contains_key("air") || row.contains_key("planetary_atmos")
            || row.get("directional_opacity") != Some(&Val::num(15.))
            || row["flags_1"].as_f32() as u32 & (1 << 13) == 0 {
            return Err("mineral image requires opaque initialized HTML wall flags and no shared air".into());
        }
        if !smoothed.as_ref().is_some_and(|appearance| appearance.no_rock_mask) {
            define_rock_overlay(cx, class, &mut row)?;
        }
    } else {
        if row.contains_key("wall_overlay") || row.contains_key("directional_opacity")
            || row.get("planetary_atmos").is_some_and(|v| *v != Val::num(1.)) {
            return Err("invalid open image atmosphere or wall fields".into());
        }
        if version == 3 { row.insert("planetary_atmos".into(), Val::num(1.)); }
        if let Some(expected) = static_overlay {
            let overlay = row.remove("static_overlay").ok_or("missing static_overlay")?;
            let app = certify::parse_static_overlay(cx, overlay)?;
            if app != expected {
                return Err("static_overlay differs from certified declaration".into());
            }
            let overlays = vm.special_list_ids()[0];
            let cached = tiles(cx)?
                .class_images(class)
                .into_iter()
                .filter_map(|i| tiles(cx).ok()?.image_value(i, overlays))
                .find(|v| vm.lists().items(v.data) == [app]);
            row.insert("overlays".into(), cached.unwrap_or_else(|| api::make_list(cx, &[app])));
        }
        let gas = row
            .get("initial_gas_mix")
            .copied()
            .or_else(|| {
                vm.string_ids("initial_gas_mix")
                    .into_iter()
                    .find_map(|f| class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f))
            })
            .ok_or("image has no gas string")?;
        let air = *row.get("air").ok_or("image has no shared air")?;
        if !shared_air(vm, gas, air) {
            return Err("shared turf air and the separate atmosphere above must be registered for the gas string".into());
        }
    }
    match row.get("baseturfs").copied() {
        Some(v) if v.tag == 0x0a && vm.world.class_tags.get(v.data as usize) == Some(&0x0a) => (),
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
                class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f).is_some()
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
        tiles(cx)?.register_image(class, fields, aliases, version)?,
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
            Ok(Box::new(vec![bands::Fixture::prepare(LevelData {
                width: w,
                height: h,
                classes: vec![class, other],
                area_keys: if mixed { vec![0, 1] } else { vec![0] },
                looks,
                cells,
                columns,
            })?]))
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

#[cfg(test)]
mod image_tests {
    use super::*;
    #[test]
    fn reviewed_classes_and_rolled_source_states_are_exact() {
        let registry = certify::Registry::default();
        let legacy: std::collections::BTreeSet<_> = REVIEWED.iter().chain(BANKS).chain(WALLS).copied().collect();
        let expected = [
            "/turf/open/misc/asteroid/basalt", "/turf/open/misc/asteroid/basalt/lava_land_surface",
            "/turf/open/misc/asteroid/snow/icemoon/breathable",
            "/turf/closed/mineral/random/volcanic/voidcrew", "/turf/closed/mineral/random/high_chance/volcanic/voidcrew",
            "/turf/closed/mineral/random/snow", "/turf/closed/mineral/random/beach", "/turf/open/floor/plating/mossy_stone",
            "/turf/open/floor/plating/rubble", "/turf/open/floor/plating/tunnel",
            "/turf/open/misc/asteroid/planetary_basalt/lava_land_surface", "/turf/open/misc/asteroid/snow/breathable",
            "/turf/open/misc/asteroid/sand/beach", "/turf/open/misc/asteroid/sand/beach/dense",
            "/turf/open/misc/dirt/dry", "/turf/open/misc/dirt/jungle", "/turf/open/misc/dirt/jungle/dark",
            "/turf/open/misc/dirt/jungle/wasteland", "/turf/open/misc/dirt/snow", "/turf/open/misc/dust",
            "/turf/open/misc/wasteland",
        ];
        assert_eq!(legacy, expected.into_iter().collect());
        for path in legacy {
            assert!(registry.reviewed(path));
            assert!(!registry.reviewed(&format!("{path}/child")));
        }
        assert!(!reviewed("/turf/closed/mineral/random"));
        for path in &BANKS[..2] {
            for n in 0..=12 {
                let state = format!("basalt{n}");
                assert!(registry.reviewed_state(path, &state));
                assert_eq!(registry.emitting(path, &state), matches!(n, 1|2|3|5|9));
            }
        }
        assert!(!registry.emitting(REVIEWED[3], "basalt1"));
    }

    #[test]
    fn the_legacy_table_lists_exactly_the_states_it_accepts() {
        assert_eq!(legacy_states("/turf/open/misc/dust").unwrap(), ["dust1", "dust2"]);
        let basalt = legacy_states("/turf/open/misc/asteroid/basalt").unwrap();
        assert_eq!(basalt.len(), 14);
        assert!(basalt.iter().any(|s| s == "basalt") && basalt.iter().any(|s| s == "basalt12"));
        assert_eq!(legacy_states("/turf/open/misc/wasteland").unwrap().len(), 33);
        assert!(!legacy_state("/turf/open/misc/wasteland", "wasteland0"));
        assert!(legacy_state("/turf/open/misc/dirt/jungle/wasteland", "wasteland0"));
        assert!(!legacy_state("/turf/open/floor/plating/rubble", "rubble"));
        // A class without a state list accepts any state, as before.
        assert!(legacy_states("/turf/open/floor/plating/mossy_stone").is_none());
        assert!(legacy_state("/turf/open/floor/plating/mossy_stone", "anything"));
        let entry = entries().iter().find(|e| e.name == "rd_legacy_class_table").unwrap();
        assert_eq!((entry.min_args, entry.max_args), (0, 0));
    }
}
