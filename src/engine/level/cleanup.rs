//! Read-only DM teardown obligations. A coordinate handle survives replacement;
//! its creation serial is part of every row. This code never runs game procs.
use super::*;
use std::collections::{BTreeSet, HashMap};
#[path = "cleanup/registrations.rs"]
mod registrations;
pub(crate) use registrations::{Index, Journal};

const HOLDER: u32 = 1;
const CORNER: u32 = 2;
const SOURCE: u32 = 4;
const LISTENER: u32 = 8;
const COMPONENT: u32 = 16;
const SHAFT: u32 = 32;
const ATMOS: u32 = 64;
const STAR: u32 = 128;
const EMITTER: u32 = 256;
const UNKNOWN: u32 = 512;
const OCCUPIED: u32 = 1024;
const PROTOTYPE: u32 = 2048;
const AREA: u32 = 4096;
const GENERATION: u32 = 8192;
const INITIALIZED: u32 = 16384;
const WRITTEN: u32 = 32768;
const RECEIVER: u32 = 65536;
const CHECKED_LIMIT: usize = 4096;

const FIELD_FLAGS: &[(&str, u32)] = &[
    (crate::engine::lighting::names::HOLDER, HOLDER),
    ("lighting_corner_NE", CORNER),
    ("lighting_corner_NW", CORNER),
    ("lighting_corner_SE", CORNER),
    ("lighting_corner_SW", CORNER),
    ("light", SOURCE),
    ("light_sources", SOURCE),
    ("rd_light_registered", EMITTER),
    ("_listen_lookup", LISTENER),
    ("_signal_procs", LISTENER),
    ("_datum_components", COMPONENT),
    ("_status_traits", SHAFT),
    ("rd_explicit_light_links", SHAFT),
    ("excited", ATMOS),
    ("excited_group", ATMOS),
];

fn names(vm: &Vm, name: &str) -> Vec<u32> {
    let ids = vm.string_ids(name);
    if ids.is_empty() {
        vec![vm.alloc_name(name)]
    } else {
        ids
    }
}

#[derive(Default)]
pub(crate) struct Schema {
    reasons: HashMap<u32, u32>,
    metadata: HashMap<u32, &'static str>,
    init: Vec<u32>,
    transparent: Option<Val>,
}

impl Schema {
    fn new(vm: &Vm) -> Self {
        let mut s = Self::default();
        for &(field, flag) in FIELD_FLAGS {
            for f in names(vm, field) {
                s.reasons.insert(f, flag);
            }
        }
        for name in [
            "atmos_adjacent_turfs",
            "overlays",
            "underlays",
            "baseturfs",
            "smoothing_groups",
            "canSmoothWith",
            "generating_biome",
            "air",
            "transform",
            "vis_contents",
            "vis_locs",
        ] {
            for f in names(vm, name) {
                s.metadata.insert(f, name);
            }
        }
        s.init = names(vm, "flags_1");
        s.transparent = Some(Val {
            tag: 6,
            data: vm.alloc_name("turf_z_transparent"),
        });
        s
    }

    fn value(&self, vm: &Vm, f: u32, v: Val) -> u32 {
        if !v.truthy() {
            return 0;
        }
        if let Some(&flag) = self.reasons.get(&f) {
            if v.tag == 0x28 && vm.lists().len(v.data) == 0 {
                return 0;
            }
            if flag == SHAFT && v.tag == 0x28 {
                return if vm.lists().contains(v.data, self.transparent.unwrap()) {
                    SHAFT
                } else {
                    UNKNOWN
                };
            }
            return flag;
        }
        if !matches!(v.tag, 0x29 | 0x28) {
            return 0;
        }
        let safe = match self.metadata.get(&f).copied() {
            Some("transform") => v.tag == 0x29 && vm.is_shared_transform(v.data),
            Some("vis_contents" | "vis_locs") => v.tag == 0x28 && vm.lists().len(v.data) == 0,
            Some("air") => {
                class_path(vm, v) == Some("/datum/gas_mixture/immutable/planetary/shared_turf")
            }
            Some("generating_biome") => class_path(vm, v)
                .is_some_and(|p| p == "/datum/biome" || p.starts_with("/datum/biome/")),
            Some(name) if v.tag == 0x28 && vm.lists().len(v.data) <= 256 => {
                let safe_value = |v: Val| match v.tag {
                    0x28 => false,
                    0x29 if name == "atmos_adjacent_turfs" => is_tile(v.data),
                    0x29 if matches!(name, "overlays" | "underlays") => class_path(vm, v)
                        .is_some_and(|p| {
                            matches!(p, "/image" | "/mutable_appearance" | "/appearance")
                        }),
                    0x29 => false,
                    _ => true,
                };
                let lists = vm.lists();
                lists.with_positions(v.data, |items| items.iter().copied().all(safe_value))
                    && lists
                        .values_of(v.data)
                        .into_iter()
                        .all(|(k, v)| safe_value(k) && safe_value(v))
            }
            _ => false,
        };
        if safe { 0 } else { UNKNOWN }
    }
}

// Class defaults are shared by all coordinates of a given prototype. Keep
// only defaults which could require work, then honor explicit null shadows.
struct Local<'a> {
    schema: &'a Schema,
    defaults: HashMap<u32, (bool, Vec<u32>)>,
    fields: Vec<(u32, Val)>,
}
impl Local<'_> {
    fn flags(&mut self, vm: &Vm, tiles: &TileMap, id: u32, class: u32) -> u32 {
        let (shaft, defaults) = self.defaults.entry(class).or_insert_with(|| {
            let path = &vm.class_paths[class as usize];
            let shaft =
                path.split('/').any(|part| part == "openspace") && !tiles.see_through.is_class(class);
            let fields = vm
                .world
                .class_defaults
                .get(class as usize)
                .into_iter()
                .flatten()
                .filter(|&&(f, v)| self.schema.value(vm, f, v) != 0)
                .map(|&(f, _)| f)
                .collect();
            (shaft, fields)
        });
        let mut flags = if *shaft { SHAFT } else { 0 };
        for &f in defaults.iter() {
            if let Some(v) = vm.heap().get(id, f) {
                flags |= self.schema.value(vm, f, v);
            }
        }
        // Registered image rows are validated by rd_image_define. Any override,
        // including an unknown datum stored in a bound column, is still examined.
        if tiles.has_own(id) {
            tiles.stored_fields(id, &mut self.fields);
            for &(f, v) in &self.fields {
                flags |= self.schema.value(vm, f, v);
            }
        }
        flags
    }
}

type Flags = BTreeMap<u32, u32>;

pub(crate) fn obligations(
    vm: &Vm,
    rect: Rect,
    index: &Index,
    include_native: bool,
) -> Result<Flags, String> {
    let tiles = rect.check(vm)?;
    let mut flags = Flags::new();
    let mut local = Local {
        schema: index.schema(),
        defaults: Default::default(),
        fields: vec![],
    };
    for id in rect.ids() {
        if let Some(class) = tiles.class_of(id) {
            let reason = local.flags(vm, tiles, id, class);
            if reason != 0 {
                flags.insert(id, reason);
            }
        }
    }
    for id in tiles.occupied_tiles_in(rect) {
        *flags.entry(id).or_default() |= OCCUPIED;
    }
    if include_native {
        vm.world.light_cleanup_cells(rect, false, |id, source, _| {
            *flags.entry(id).or_default() |= if source { EMITTER } else { SHAFT };
        });
    }
    index.visit(vm, rect, |id, _, _, flag| {
        *flags.entry(id).or_default() |= flag
    });
    Ok(flags)
}

pub(in super::super) fn trace_obligation(vm: &Vm, index: &Index, id: u32, flags: u32, newly_skipped: bool) {
    let map = vm.world.tiles.as_ref().unwrap();
    let mut fields = Vec::new();
    map.stored_fields(id, &mut fields);
    let details: Vec<_> = fields.into_iter().filter_map(|(field, value)| {
        let reason = index.schema().value(vm, field, value);
        (reason != 0).then(|| (vm.string_of(field), reason, value.tag, value.data))
    }).take(16).collect();
    let (x, y, z) = tile_xyz(id);
    let mut registrations = Vec::new();
    index.visit(vm, Rect { x, y, z, w: 1, h: 1 }, |_, owner, field, flag| {
        if registrations.len() < 16 { registrations.push((owner, vm.string_of(field), flag)); }
    });
    let occupants: Vec<_> = vm.world.contents.borrow().get(id).iter().take(16)
        .map(|&o| (o, vm.heap().class_of(o).and_then(|n| vm.class_paths.get(n as usize)))).collect();
    eprintln!("RELEASE-WRITER {}", serde_json::json!({
        "event": "checked_obligation", "world_time": vm.world.time.get(), "xyz": (x, y, z),
        "flags": flags, "caused_skip": newly_skipped, "fields": details,
        "occupants": occupants, "registrations": registrations, "birth": map.created_seq(id),
    }));
}

fn serial(cx: &BridgeCx, id: u32) -> Val {
    api::make_text(cx, &format!("{:08x}", cx.vm.heap().created_seq(id)))
}

pub(super) fn query(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let r = rect(cx, args)?;
    if usize::from(r.w) * usize::from(r.h) > CHECKED_LIMIT {
        return Err("cleanup query exceeds 4096 cells".into());
    }
    let mut index = cx.vm.engine.bands.cleanup.borrow_mut();
    if !index.sync(cx.vm)? {
        return Ok(pending(cx));
    }
    let offset = if args.len() > 5 {
        usize::try_from(api::arg_int(cx, args, 5)?).map_err(|_| "negative registration offset")?
    } else {
        0
    };
    let flags = obligations(cx.vm, r, &index, true)?;
    let mut rows = Vec::with_capacity(flags.len());
    for (id, flags) in flags {
        let occupants = cx.vm.world.contents.borrow().get(id).to_vec();
        rows.push(api::make_list(
            cx,
            &[
                Val::object(id),
                Val::num(flags as f32),
                serial(cx, id),
                object_list(cx, occupants),
            ],
        ));
    }
    let (count, registrations) = registration_rows(cx, &index, r, offset);
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("ready", Val::num(1.)),
            ("rows", api::make_list(cx, &rows)),
            ("registration_count", Val::num(count as f32)),
            ("registrations", registrations),
        ],
    )))
}

pub(super) fn pending(cx: &BridgeCx) -> BridgeOut {
    BridgeOut::Value(api::make_assoc(cx, &[("ready", Val::num(0.))]))
}

pub(super) fn sync(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    Ok(BridgeOut::Value(Val::num(
        cx.vm.engine.bands.cleanup.borrow_mut().sync(cx.vm)? as u8 as f32,
    )))
}

/// Final read-only publication after a checked release. The optional work limit
/// lets a wide caller fall back to its watched bands on an expensive live face.
/// 1 = clean, 0 = dirty, -1 = journal pending, -2 = time limit.
pub(super) fn released(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let start = Instant::now();
    let limit = if args.len() > 7 {
        let us = u64::try_from(api::arg_int(cx, args, 7)?).map_err(|_| "negative seal budget")?;
        Some(std::time::Duration::from_micros(us))
    } else {
        None
    };
    let result = |n| Ok(BridgeOut::Value(Val::num(n)));
    let rect = rect(cx, args)?;
    let vm = cx.vm;
    let proto = Proto { class: api::arg_class(cx, args, 5)?, area: area(cx, args[6])? };
    let mut index = vm.engine.bands.cleanup.borrow_mut();
    if !index.sync(vm)? {
        return result(-1.);
    }
    let map = tiles(cx)?;
    if vm.world.light_plane_registered(rect) {
        return result(0.);
    }
    let mut local = Local { schema: index.schema(), defaults: Default::default(), fields: vec![] };
    let contents = vm.world.contents.borrow();
    let first = rect.id(0);
    if local.flags(vm, map, first, proto.class) != 0 || index.schema().init.iter().any(|&f| {
        vm.heap().get(first, f).is_some_and(|v| v.as_f32() as u32 & 32 != 0)
    }) {
        return result(0.);
    }
    let rows = if limit.is_some() { (1024 / rect.w).max(1) } else { rect.h };
    let mut y = rect.y;
    while y < rect.y + rect.h {
        if limit.is_some_and(|limit| start.elapsed() >= limit) {
            return result(-2.);
        }
        let strip = Rect { y, h: rows.min(rect.y + rect.h - y), ..rect };
        if !map.matches_pristine(strip, proto) || strip.ids().any(|id| {
            contents.vis.contents_list(id).is_some() || contents.vis.locs_list(id).is_some()
                || vm.world.dir_set.bits(id) != Default::default()
        }) || strip.boundary_air(vm, map, Some(proto), |_, _, _, _| true) {
            return result(0.);
        }
        let mut dirty = false;
        index.visit(vm, strip, |_, _, _, _| dirty = true);
        vm.world.light_cleanup_cells(strip, true, |_, _, _| dirty = true);
        if dirty {
            return result(0.);
        }
        y += strip.h;
    }
    result(1.)
}

#[derive(Default)]
pub(super) struct Census {
    next_row: u16,
    flags: Flags,
}

/// Keep the release watch open across census slices. Writes to previously
/// visited cells, lighting changes and cross-coordinate registrations all enter
/// the same journal as writes during replacement. Finish syncs it before sealing.
pub(super) fn certificate(
    cx: &BridgeCx,
    op: &bands::Operation,
    census: &mut Census,
    max_rows: u16,
) -> Result<Option<Val>, String> {
    let vm = cx.vm;
    let tiles = op.rect.check(vm)?;
    let index = vm.engine.bands.cleanup.borrow();
    let height = max_rows.min(op.rect.h - census.next_row);
    let strip = Rect { y: op.rect.y + census.next_row, h: height, ..op.rect };
    let mut flags = obligations(vm, strip, &index, false)?;
    vm.world
        .light_cleanup_cells(strip, true, |id, source, receiver| {
            *flags.entry(id).or_default() |= if source {
                EMITTER
            } else if receiver {
                RECEIVER
            } else {
                SHAFT
            };
        });
    let first = usize::from(census.next_row) * usize::from(op.rect.w);
    for (offset, id) in strip.ids().enumerate() {
        let i = first + offset;
        let mut reason = 0;
        if tiles.class_of(id) != Some(op.proto.class) {
            reason |= PROTOTYPE;
        }
        if tiles.area_of(id) != Some(op.proto.area) {
            reason |= AREA;
        }
        if op.births.serial(i) != Some(tiles.created_seq(id)) {
            reason |= GENERATION;
        }
        if index.schema().init.iter().any(|&f| {
            vm.heap()
                .get(id, f)
                .is_some_and(|v| v.as_f32() as u32 & 32 != 0)
        }) {
            reason |= INITIALIZED;
        }
        if reason != 0 {
            *flags.entry(id).or_default() |= reason;
        }
    }
    census.flags.extend(flags);
    census.next_row += height;
    if census.next_row < op.rect.h {
        return Ok(None);
    }
    // A write behind either cursor invalidates the receipt, even if it put
    // the same value back. Include writes since the first verification slice.
    let flags = &mut census.flags;
    for &i in &op.modified {
        *flags.entry(op.rect.id(i)).or_default() |= WRITTEN;
    }
    if let Some(trace) = &vm.engine.bridge.light_trace {
        trace.certificate(vm, op.rect, flags);
    }
    const LIMIT: usize = 64;
    let mut rows = Vec::new();
    for (&id, &reason) in flags.iter().take(LIMIT) {
        let occupants = vm.world.contents.borrow().get(id).to_vec();
        rows.push(api::make_list(
            cx,
            &[
                Val::object(id),
                Val::num(reason as f32),
                serial(cx, id),
                object_list(cx, occupants),
            ],
        ));
    }
    let (count, registrations) = registration_rows(cx, &index, op.rect, 0);
    let plane_links = vm.world.light_plane_registered(op.rect);
    let coords =
        |items: &BTreeSet<usize>| object_list(cx, items.iter().map(|&i| op.rect.id(i)).collect());
    Ok(Some(api::make_assoc(
        cx,
        &[
            (
                "clean",
                Val::num(
                    (flags.is_empty() && !plane_links && !tiles.band_watch.was_resized()) as u8
                        as f32,
                ),
            ),
            (
                "resized",
                Val::num(tiles.band_watch.was_resized() as u8 as f32),
            ),
            ("checked", Val::num(op.total() as f32)),
            ("plane_links", Val::num(plane_links as u8 as f32)),
            ("exception_count", Val::num(flags.len() as f32)),
            ("exceptions", api::make_list(cx, &rows)),
            ("registration_count", Val::num(count as f32)),
            ("registrations", registrations),
            ("written_behind", coords(&op.modified)),
            ("conflicts", coords(&op.skipped)),
        ],
    )))
}

fn registration_rows(cx: &BridgeCx, index: &Index, r: Rect, offset: usize) -> (usize, Val) {
    let mut registrations = Vec::new();
    let mut count = 0;
    index.visit(cx.vm, r, |id, owner, f, _| {
        if count >= offset && registrations.len() < 64 {
            registrations.push(api::make_list(
                cx,
                &[
                    Val::object(id),
                    owner.map_or(Val::null(), Val::object),
                    api::make_text(cx, &cx.vm.string_of(f)),
                ],
            ));
        }
        count += 1;
    });
    (count, api::make_list(cx, &registrations))
}
