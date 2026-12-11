//! What a built level is tied to (WP-245). `rd_ho_mark` records the heap bounds before a build.
//! `rd_ho_census` walks the built level afterwards and writes a JSON report: what the level
//! owns, what it references that existed before, and what outside the level references it.
//! Read-only: it never runs game procs and keeps no DM reference between calls.
use super::bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::engine::tiles::{is_tile, tile_xyz};
use crate::runtime::{APPEARANCE, Val};
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) mod pool;
mod rules;
#[cfg(test)]
pub(crate) mod transfer;
#[cfg(not(test))]
mod transfer;

pub(super) const OBJ: u8 = 0x29;
pub(super) const LIST: u8 = 0x28;
pub(super) const NONE: u32 = u32::MAX;

pub(super) const SEM_TIMEDEVENT: u16 = 1 << 0;
pub(super) const SEM_MOVE_LOOP: u16 = 1 << 1;
pub(super) const SEM_ALARM_LISTENER: u16 = 1 << 2;
pub(super) const SEM_AI_CONTROLLER: u16 = 1 << 3;
pub(super) const SEM_CAMERA: u16 = 1 << 4;
pub(super) const SEM_TELECOMMS: u16 = 1 << 5;
pub(super) const SEM_AREA: u16 = 1 << 6;
pub(super) const SEM_MATERIAL: u16 = 1 << 7;
pub(super) const SEM_MATERIAL_CONTAINER: u16 = 1 << 8;
pub(super) const SEM_AIR_SENSOR: u16 = 1 << 9;
pub(super) const SEM_OVERLAY_LIGHT: u16 = 1 << 10;
pub(super) const SEM_LIGHTING_OBJECT: u16 = 1 << 11;

thread_local! {
    /// Set on the thread of a builder world. A world never leaves its thread.
    static BUILDER: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn set_builder() {
    BUILDER.with(|b| b.set(true));
}

pub(crate) fn is_builder() -> bool {
    BUILDER.with(Cell::get)
}

#[derive(Clone, Copy)]
pub(crate) struct Marks {
    pub(crate) objects: u32,
    pub(crate) obj_created: u32,
    pub(crate) lists: u32,
    pub(crate) tick: u64,
}

pub(super) struct PreTurfState {
    pub(super) turf_class: u32,
    pub(super) overlays_len: usize,
    pub(super) managed_overlays: Val,
    pub(super) baseturfs: Val,
    pub(super) dynamic_lumcount: f32,
    pub(super) status_traits: HashSet<String>,
    pub(super) light_on: Val,
    pub(super) light_range: Val,
    pub(super) light_power: Val,
    pub(super) light_color: Val,
    pub(super) turf_flags: u32,
    pub(super) excited: bool,
    pub(super) explosive_resistance: f32,
    pub(super) listen_pairs: HashSet<(String, u32)>,
}

#[derive(Default)]
pub(crate) struct Handover {
    pub(super) marks: Cell<Option<Marks>>,
    pub(super) null_globals_at_mark: RefCell<HashSet<usize>>,
    pub(super) pre_turf_state: RefCell<HashMap<u32, PreTurfState>>,
    pub(super) cached_capture: RefCell<Option<rules::CachedCapture>>,
    pub(super) compiled_rules: RefCell<Option<std::sync::Arc<rules::CompiledRules>>>,
    pub(super) globals_by_name: RefCell<Option<std::sync::Arc<HashMap<String, usize>>>>,
    pub(super) semantic_masks: RefCell<Option<Vec<u16>>>,
    pub(super) next_session: Cell<u32>,
    pub(super) sessions: RefCell<HashMap<u32, transfer::InstallSession>>,
    pub(super) global_snapshots: RefCell<Vec<Vec<(usize, u32, f32)>>>,
    pub(super) stale_ref_seq: Cell<u32>,
}

impl Handover {
    /// Visit every live heap/list/string/appearance reference held inside active sliced install
    /// sessions, cached captures, and builder pre-turf snapshots so tick-boundary GC and string
    /// reclaim never collect live handover references across yields.
    pub(crate) fn try_visit_roots(&self, visit: &mut impl FnMut(Val)) -> Option<()> {
        let sessions = self.sessions.try_borrow().ok()?;
        for session in sessions.values() {
            session.visit_roots(visit);
        }
        if let Ok(cached) = self.cached_capture.try_borrow()
            && let Some(cap) = cached.as_ref()
            && let Ok(pure) = cap.pure_lists.try_borrow()
        {
            for &lid in pure.values() {
                if lid != u32::MAX {
                    visit(Val { tag: 0x28, data: lid });
                }
            }
        }
        if let Ok(pre) = self.pre_turf_state.try_borrow() {
            for st in pre.values() {
                for v in [
                    st.managed_overlays,
                    st.baseturfs,
                    st.light_on,
                    st.light_range,
                    st.light_power,
                    st.light_color,
                ] {
                    if v.tag != 0 {
                        visit(v);
                    }
                }
            }
        }
        Some(())
    }

    pub(super) fn globals_map(&self, cx: &BridgeCx) -> std::sync::Arc<HashMap<String, usize>> {
        if let Some(existing) = self.globals_by_name.borrow().as_ref() {
            return std::sync::Arc::clone(existing);
        }
        let map: HashMap<String, usize> = cx
            .frame
            .world
            .global_vars
            .entries
            .iter()
            .map(|&(name, slot, _)| (cx.vm.string_of(name), slot))
            .collect();
        let arc = std::sync::Arc::new(map);
        *self.globals_by_name.borrow_mut() = Some(std::sync::Arc::clone(&arc));
        arc
    }

    pub(super) fn semantic_mask_for(&self, cx: &BridgeCx, class: u32) -> u16 {
        let mut slot = self.semantic_masks.borrow_mut();
        let masks = slot.get_or_insert_with(|| {
            cx.vm
                .class_paths
                .iter()
                .map(|cpath| {
                    let mut m = 0u16;
                    if rules::class_matches(cpath, "/datum/timedevent") {
                        m |= SEM_TIMEDEVENT;
                    }
                    if rules::class_matches(cpath, "/datum/move_loop") {
                        m |= SEM_MOVE_LOOP;
                    }
                    if rules::class_matches(cpath, "/datum/alarm_listener") {
                        m |= SEM_ALARM_LISTENER;
                    }
                    if rules::class_matches(cpath, "/datum/ai_controller") {
                        m |= SEM_AI_CONTROLLER;
                    }
                    if rules::class_matches(cpath, "/obj/machinery/camera") {
                        m |= SEM_CAMERA;
                    }
                    if rules::class_matches(cpath, "/obj/machinery/telecomms") {
                        m |= SEM_TELECOMMS;
                    }
                    if rules::class_matches(cpath, "/area") {
                        m |= SEM_AREA;
                    }
                    if rules::class_matches(cpath, "/datum/material") {
                        m |= SEM_MATERIAL;
                    }
                    if rules::class_matches(cpath, "/datum/component/material_container") {
                        m |= SEM_MATERIAL_CONTAINER;
                    }
                    if rules::class_matches(cpath, "/obj/machinery/air_sensor") {
                        m |= SEM_AIR_SENSOR;
                    }
                    if rules::class_matches(cpath, "/datum/component/overlay_lighting") {
                        m |= SEM_OVERLAY_LIGHT;
                    }
                    if rules::class_matches(cpath, "/datum/lighting_object") {
                        m |= SEM_LIGHTING_OBJECT;
                    }
                    m
                })
                .collect()
        });
        masks.get(class as usize).copied().unwrap_or(0)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Rect3 {
    pub(super) z: u16,
    pub(super) x0: u16,
    pub(super) y0: u16,
    pub(super) x1: u16,
    pub(super) y1: u16,
}

/// The planes of one built level. A stacked planet has one rectangle per plane.
pub(crate) struct Area(pub(super) Vec<Rect3>);

impl Area {
    /// Plane index and offset inside it, the same in two worlds that built the same level.
    pub(super) fn relative(&self, id: u32) -> Option<(u64, u64, u64)> {
        let (x, y, z) = tile_xyz(id);
        self.0.iter().enumerate().find(|(_, r)| r.z == z && (r.x0..=r.x1).contains(&x) && (r.y0..=r.y1).contains(&y))
            .map(|(i, r)| (i as u64, u64::from(x - r.x0), u64::from(y - r.y0)))
    }
}

fn mix(mut h: u64, v: u64) -> u64 {
    h ^= v.wrapping_add(0x9e37_79b9_7f4a_7c15).wrapping_add(h << 6).wrapping_add(h >> 2);
    h.wrapping_mul(0x0000_0100_0000_01b3)
}

fn hash_text(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in s.as_bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// The level's atoms, everything created since the mark that they reach, and the edges that leave.
pub(crate) struct Walk {
    pub(crate) rect_level: HashSet<u32>,
    pub(crate) owned: HashSet<u32>,
    pub(crate) owned_lists: HashSet<u32>,
    /// Owned objects in discovery order (level tiles, their contents, then reached datums).
    pub(crate) order: Vec<u32>,
    pub(crate) list_order: Vec<u32>,
    new_by_class: BTreeMap<u32, (u64, u64)>,
    /// Created during the build, pointing into the level, referenced by nothing in it.
    inward_by_class: BTreeMap<u32, u64>,
    internal_edges: u64,
    out_obj: HashMap<(u32, u32, u32), u64>,
    pub(crate) out_targets: HashMap<u32, HashSet<u32>>,
    out_turf: HashMap<(u32, u32), u64>,
    out_list: HashMap<(u32, u32), u64>,
    pub(crate) out_old_lists: HashSet<u32>,
    dangling: u64,
    ref_strings: HashMap<(u32, u32), u64>,
    appearances: HashSet<u32>,
    appearance_refs: u64,
    list_items: u64,
}

enum Node {
    Obj(u32),
    List(u32, u32, u32),
}

pub(crate) fn area_of(cx: &BridgeCx, spec: Val) -> Result<(Area, Vec<(String, Val)>), String> {
    let fields = api::spec_fields(
        cx,
        spec,
        &[
            "rects",
            "out",
            "label",
            "no_follow",
            "detail",
            "file",
            "pool_key",
            "parsed_job",
            "build_ms",
            "time",
            "time_fields",
            "anchors",
            "skip_fields",
            "skip_holders",
            "noop_turfs",
            "ground_area",
            "border_radius",
            "rules",
            "strict",
            "allow_positional",
            "return_assoc",
            "area_noop_keep_existing",
            "coa_new_elements",
            "exclude_singletons",
            "strip_fields",
            "strip_out_classes",
        ],
    )?;
    let (w, h, d) = cx.frame.world.grid.borrow().dimensions;
    let rects = fields.iter().find(|(k, _)| k == "rects").ok_or("spec needs rects")?.1;
    let mut area = Vec::new();
    for row in api::list_items(cx, rects)? {
        let n: Vec<i64> = api::list_items(cx, row)?.into_iter().map(|v| if v.tag == 0x2a { v.as_f32() as i64 } else { -1 }).collect();
        let [x, y, z, rw, rh] = n[..] else { return Err("a rect is list(x, y, z, width, height)".into()) };
        if x < 1 || y < 1 || z < 1 || rw < 1 || rh < 1 || x + rw - 1 > i64::from(w) || y + rh - 1 > i64::from(h) || z > i64::from(d) {
            return Err(format!("rect {x},{y},{z} {rw}x{rh} is outside the world {w}x{h}x{d}"));
        }
        area.push(Rect3 { z: z as u16, x0: x as u16, y0: y as u16, x1: (x + rw - 1) as u16, y1: (y + rh - 1) as u16 });
    }
    if area.is_empty() {
        return Err("spec needs at least one rect".into());
    }
    Ok((Area(area), fields))
}

pub(super) fn text_list(cx: &BridgeCx, fields: &[(String, Val)], name: &str) -> Vec<String> {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| api::list_items(cx, *v).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.tag == 0x06)
        .map(|v| cx.vm.string_of(v.data))
        .collect()
}

pub(super) struct WalkOptions<'a> {
    pub(super) no_follow: &'a [String],
    pub(super) strip_fields: &'a [(String, String)],
    pub(super) noop_turfs: &'a HashSet<u32>,
    pub(super) singleton_objs: &'a HashSet<u32>,
    pub(super) singleton_lists: &'a HashSet<u32>,
}

pub(crate) fn walk(cx: &BridgeCx, area: &Area, marks: Marks, no_follow: &[String]) -> Walk {
    let empty = HashSet::new();
    walk_with_options(
        cx,
        area,
        marks,
        &WalkOptions {
            no_follow,
            strip_fields: &[],
            noop_turfs: &empty,
            singleton_objs: &empty,
            singleton_lists: &empty,
        },
    )
}

pub(super) fn walk_with_options(cx: &BridgeCx, area: &Area, marks: Marks, opts: &WalkOptions<'_>) -> Walk {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let statics = cx.vm.strings.len() as u32;
    let skip: HashSet<u32> = opts.no_follow.iter().flat_map(|n| cx.vm.string_ids(n)).collect();
    let mut w = Walk {
        rect_level: HashSet::new(),
        owned: HashSet::new(),
        owned_lists: HashSet::new(),
        order: Vec::new(),
        list_order: Vec::new(),
        new_by_class: BTreeMap::new(),
        inward_by_class: BTreeMap::new(),
        internal_edges: 0,
        out_obj: HashMap::new(),
        out_targets: HashMap::new(),
        out_turf: HashMap::new(),
        out_list: HashMap::new(),
        out_old_lists: HashSet::new(),
        dangling: 0,
        ref_strings: HashMap::new(),
        appearances: HashSet::new(),
        appearance_refs: 0,
        list_items: 0,
    };
    let is_new_obj = |id: u32| heap.allocated_created_seq(id).is_some_and(|c| c >= marks.obj_created);
    let air_field_id = cx.vm.string_ids("air").first().copied();
    let mut work = Vec::new();
    {
        let contents = cx.frame.world.contents.borrow();
        let mut stack = Vec::new();
        for rect in &area.0 {
            for y in rect.y0..=rect.y1 {
                for x in rect.x0..=rect.x1 {
                    if let Some(id) = cx.vm.turf_at(i32::from(x), i32::from(y), i32::from(rect.z)) {
                        if opts.noop_turfs.contains(&id) {
                            for child in contents.get(id).iter().copied() {
                                if is_new_obj(child) && !opts.singleton_objs.contains(&child) && w.rect_level.insert(child) {
                                    w.order.push(child);
                                    stack.push(child);
                                }
                            }
                            if let Some(afid) = air_field_id
                                && let Some(av) = heap.own(id, afid)
                                && av.tag == OBJ
                                && !is_tile(av.data)
                                && is_new_obj(av.data)
                                && !opts.singleton_objs.contains(&av.data)
                                && w.owned.insert(av.data)
                            {
                                w.order.push(av.data);
                                work.push(Node::Obj(av.data));
                            }
                        } else if w.rect_level.insert(id) {
                            w.order.push(id);
                            stack.push(id);
                        }
                    }
                }
            }
        }
        while let Some(id) = stack.pop() {
            for child in contents.get(id).iter().copied() {
                if !opts.singleton_objs.contains(&child) && w.rect_level.insert(child) {
                    w.order.push(child);
                    stack.push(child);
                }
            }
        }
    }
    w.owned.extend(w.rect_level.iter().copied());
    for &id in w.order.iter().rev() {
        work.push(Node::Obj(id));
    }
    let mut fields = Vec::new();
    let edge = |w: &mut Walk, work: &mut Vec<Node>, class: u32, field: u32, v: Val, follow: bool| match v.tag {
        OBJ => {
            let t = v.data;
            if w.owned.contains(&t) {
                w.internal_edges += 1;
            } else if is_tile(t) {
                if heap.class_of(t).is_some() {
                    *w.out_turf.entry((class, field)).or_default() += 1;
                } else {
                    w.dangling += 1;
                }
            } else if let Some(target) = heap.class_of(t) {
                if is_new_obj(t) && follow && !opts.singleton_objs.contains(&t) {
                    w.owned.insert(t);
                    w.order.push(t);
                    let row = w.new_by_class.entry(target).or_default();
                    row.0 += 1;
                    if matches!(heap.kind_of(t), 0x08 | 0x09) {
                        row.1 += 1;
                    }
                    work.push(Node::Obj(t));
                } else {
                    *w.out_obj.entry((class, field, target)).or_default() += 1;
                    w.out_targets.entry(target).or_default().insert(t);
                }
            } else {
                w.dangling += 1;
            }
        }
        LIST if v.data != NONE => {
            let l = v.data;
            if w.owned_lists.contains(&l) {
                w.internal_edges += 1;
            } else if l >= marks.lists && follow && !opts.singleton_lists.contains(&l) {
                w.owned_lists.insert(l);
                w.list_order.push(l);
                work.push(Node::List(l, class, field));
            } else {
                *w.out_list.entry((class, field)).or_default() += 1;
                w.out_old_lists.insert(l);
            }
        }
        0x06 | 0x0d if v.data >= statics => {
            if cx.vm.string_of(v.data).contains("[0x") {
                *w.ref_strings.entry((class, field)).or_default() += 1;
            }
        }
        APPEARANCE => {
            w.appearance_refs += 1;
            w.appearances.insert(v.data);
        }
        _ => {}
    };
    let gc_destroyed_ids: HashSet<u32> = cx.vm.string_ids("gc_destroyed").into_iter().collect();
    let sig_field_ids: HashSet<u32> = cx
        .vm
        .string_ids("_listen_lookup")
        .into_iter()
        .chain(cx.vm.string_ids("_signal_procs"))
        .collect();
    let protected_lists: HashSet<u32> = {
        let mut prot = HashSet::new();
        for &v in cx.frame.world.globals.borrow().iter() {
            if v.tag == LIST && v.data >= marks.lists {
                prot.insert(v.data);
            }
        }
        for oid in 0..heap.arena_len() {
            if is_new_obj(oid) || heap.class_of(oid).is_none() {
                continue;
            }
            heap.own_fields(oid, &mut fields);
            for &(fid, v) in &fields {
                if v.tag == LIST && v.data != NONE && lists.is_live(v.data) {
                    if v.data >= marks.lists {
                        prot.insert(v.data);
                    }
                    if sig_field_ids.contains(&fid) {
                        lists.for_each_assoc(v.data, |_, sub| {
                            if sub.tag == LIST && sub.data >= marks.lists {
                                prot.insert(sub.data);
                            }
                        });
                    }
                }
            }
        }
        prot
    };
    loop {
        while let Some(node) = work.pop() {
            match node {
                Node::Obj(id) => {
                    let Some(class) = heap.class_of(id) else { continue };
                    heap.own_fields(id, &mut fields);
                    // A datum that is not an atom of the level can sit on an intrusive list
                    // shared with unrelated datums. The caller names those fields.
                    let atom = w.rect_level.contains(&id);
                    let cname_opt = (!opts.strip_fields.is_empty()).then(|| class_name(cx, class));
                    for &(field, v) in &fields {
                        if let Some(cname) = cname_opt.as_deref() {
                            let fname = cx.vm.string_of(field);
                            if opts
                                .strip_fields
                                .iter()
                                .any(|(sc, sf)| sf == &fname && rules::class_matches(cname, sc))
                            {
                                continue;
                            }
                        }
                        edge(&mut w, &mut work, class, field, v, atom || !skip.contains(&field));
                    }
                }
                Node::List(l, class, field) => {
                    lists.with_positions(l, |items| {
                        w.list_items += items.len() as u64;
                        for &v in items {
                            edge(&mut w, &mut work, class, field, v, true);
                        }
                    });
                    lists.for_each_assoc(l, |k, v| {
                        w.list_items += 1;
                        edge(&mut w, &mut work, class, field, k, true);
                        edge(&mut w, &mut work, class, field, v, true);
                    });
                }
            }
        }
        // A datum the build created that points into the level, while nothing in the level
        // points at it (a point of interest, a tracker), is part of the product as well.
        let owned_value = |w: &Walk, v: Val| match v.tag {
            OBJ => w.owned.contains(&v.data),
            LIST => w.owned_lists.contains(&v.data),
            _ => false,
        };
        for id in 0..heap.arena_len() {
            if !is_new_obj(id) || w.owned.contains(&id) || opts.singleton_objs.contains(&id) {
                continue;
            }
            let Some(class) = heap.class_of(id) else { continue };
            heap.own_fields(id, &mut fields);
            if fields.iter().any(|&(f, v)| gc_destroyed_ids.contains(&f) && v.tag != 0) {
                continue;
            }
            let cname_opt = (!opts.strip_fields.is_empty()).then(|| class_name(cx, class));
            let points_in = fields.iter().any(|&(field, v)| {
                if skip.contains(&field) {
                    return false;
                }
                if let Some(cname) = cname_opt.as_deref() {
                    let fname = cx.vm.string_of(field);
                    if opts
                        .strip_fields
                        .iter()
                        .any(|(sc, sf)| sf == &fname && rules::class_matches(cname, sc))
                    {
                        return false;
                    }
                }
                if owned_value(&w, v) {
                    return true;
                }
                // One level of a list the build made for this datum.
                v.tag == LIST
                    && v.data != NONE
                    && v.data >= marks.lists
                    && !opts.singleton_lists.contains(&v.data)
                    && lists.is_live(v.data)
                    && lists.any_entry(v.data, |item| owned_value(&w, item))
            });
            if points_in {
                w.owned.insert(id);
                w.order.push(id);
                *w.inward_by_class.entry(class).or_default() += 1;
                work.push(Node::Obj(id));
            }
        }
        // Newly-allocated live nested sub-lists (e.g. occupied_turfs[ruin_turf], machines_by_type[type])
        // that hold owned values, contain no older non-singleton outside objects (such as 1->2 promoted
        // listener lists), and are neither globals nor direct fields of older outside objects.
        let has_foreign_obj = |w: &Walk, v: Val| {
            v.tag == OBJ
                && !w.owned.contains(&v.data)
                && !opts.singleton_objs.contains(&v.data)
                && !is_tile(v.data)
                && !is_new_obj(v.data)
        };
        let ref_counts = cx.frame.world.ref_counts.borrow();
        for l in marks.lists..lists.slot_count() as u32 {
            if w.owned_lists.contains(&l)
                || opts.singleton_lists.contains(&l)
                || protected_lists.contains(&l)
                || !lists.is_live(l)
                || ref_counts.stored_count(Val { tag: LIST, data: l }) == 0
            {
                continue;
            }
            let (mut points_in, mut foreign) = (false, false);
            lists.with_positions(l, |items| {
                for &item in items {
                    if owned_value(&w, item) {
                        points_in = true;
                    } else if has_foreign_obj(&w, item) {
                        foreign = true;
                    }
                }
            });
            if !foreign {
                lists.for_each_assoc(l, |k, x| {
                    if owned_value(&w, k) || owned_value(&w, x) {
                        points_in = true;
                    }
                    if has_foreign_obj(&w, k) || has_foreign_obj(&w, x) {
                        foreign = true;
                    }
                });
            }
            if points_in && !foreign {
                w.owned_lists.insert(l);
                w.list_order.push(l);
                work.push(Node::List(l, NONE, NONE));
            }
        }
        drop(ref_counts);
        if work.is_empty() {
            break;
        }
    }
    w
}

/// One value in a form that is the same in two worlds that built the same thing.
fn canon(cx: &BridgeCx, w: &Walk, area: &Area, v: Val, depth: u8) -> u64 {
    let heap = cx.frame.heap();
    match v.tag {
        0 => 1,
        OBJ => {
            let class = u64::from(heap.class_of(v.data).unwrap_or(NONE));
            if is_tile(v.data) {
                if let Some((plane, x, y)) = area.relative(v.data) {
                    mix(mix(0x74, class), (x << 32) | (y << 16) | plane)
                } else {
                    mix(0x54, class)
                }
            } else if w.owned.contains(&v.data) {
                mix(0x6f, class)
            } else {
                mix(0x78, class)
            }
        }
        LIST => {
            if !w.owned_lists.contains(&v.data) || depth == 0 {
                return 0x4c;
            }
            let lists = cx.frame.lists();
            let items = lists.with_positions(v.data, <[Val]>::to_vec);
            let mut h = mix(0x6c, items.len() as u64);
            for item in items.into_iter().take(256) {
                h = mix(h, canon(cx, w, area, item, depth - 1));
            }
            // Association order follows key identity, which differs between worlds.
            let mut pairs = 0u64;
            for (k, val) in lists.values_of(v.data).into_iter().take(256) {
                pairs = pairs.wrapping_add(mix(canon(cx, w, area, k, depth - 1), canon(cx, w, area, val, depth - 1)));
            }
            mix(h, pairs)
        }
        0x06 | 0x0d | 0x27 => mix(u64::from(v.tag), hash_text(&cx.vm.string_of(v.data))),
        APPEARANCE => 0x61,
        _ => mix(u64::from(v.tag), u64::from(v.data)),
    }
}

pub(super) fn class_name(cx: &BridgeCx, class: u32) -> String {
    cx.vm.class_paths.get(class as usize).cloned().unwrap_or_else(|| format!("<class {class}>"))
}

fn top<K, F: Fn(&K) -> Value>(rows: HashMap<K, u64>, limit: usize, render: F) -> Vec<Value>
where
    K: std::hash::Hash + Eq,
{
    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    let total = rows.len();
    let mut out: Vec<Value> = rows
        .iter()
        .take(limit)
        .map(|(k, n)| {
            let mut v = render(k);
            v.as_object_mut().unwrap().insert("n".into(), json!(n));
            v
        })
        .collect();
    if total > limit {
        let rest: u64 = rows.iter().skip(limit).map(|r| r.1).sum();
        out.push(json!({"more_rows": total - limit, "n": rest}));
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Holder {
    None,
    Field(u32, u32),
    Global(u32),
    Sleeping(u32),
}

fn census(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = std::time::Instant::now();
    let (area, fields) = area_of(cx, args[0])?;
    let marks = cx.vm.engine.handover.marks.get().ok_or("rd_ho_mark has not been called")?;
    let text = |name: &str| fields.iter().find(|(k, _)| k == name).filter(|(_, v)| v.tag == 0x06).map(|(_, v)| cx.vm.string_of(v.data));
    let out = text("out").ok_or("spec needs out")?;
    let label = text("label").unwrap_or_default();
    let detail = fields.iter().find(|(k, _)| k == "detail").map_or(400, |(_, v)| v.as_f32() as usize);
    let no_follow = text_list(cx, &fields, "no_follow");
    let w = walk(cx, &area, marks, &no_follow);
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let name = |field: u32| cx.vm.string_of(field);
    let walked = started.elapsed();

    // Level contents and the per (class, field) fingerprint.
    let mut level_by_class: BTreeMap<u32, u64> = BTreeMap::new();
    let (mut tiles, mut mobs, mut objs) = (0u64, 0u64, 0u64);
    let mut finger: BTreeMap<(u32, u32), (u64, u64, f64, f64)> = BTreeMap::new();
    let mut scratch = Vec::new();
    for &id in &w.order {
        let Some(class) = heap.class_of(id) else { continue };
        if w.rect_level.contains(&id) {
            *level_by_class.entry(class).or_default() += 1;
            match heap.kind_of(id) {
                0x0a => tiles += 1,
                0x08 => mobs += 1,
                _ => objs += 1,
            }
        }
        heap.own_fields(id, &mut scratch);
        for &(field, v) in &scratch {
            let row = finger.entry((class, field)).or_insert((0, 0, f64::INFINITY, f64::NEG_INFINITY));
            row.0 += 1;
            row.1 = row.1.wrapping_add(canon(cx, &w, &area, v, 3));
            if v.tag == 0x2a {
                let n = f64::from(v.as_f32());
                row.2 = row.2.min(n);
                row.3 = row.3.max(n);
            }
        }
    }

    // Everything outside the level that points into it.
    let slots = lists.slot_count();
    let mut holder = vec![Holder::None; slots];
    let mut parent = vec![NONE; slots];
    let mut world_classes: HashMap<u32, u64> = HashMap::new();
    let mut in_fields: HashMap<(u32, u32, u32), u64> = HashMap::new();
    let mut in_field_holders: HashMap<(u32, u32), HashSet<u32>> = HashMap::new();
    let mut shared_lists: HashMap<(u32, u32), u64> = HashMap::new();
    let mut ids = Vec::new();
    heap.visit_live_rows(|id, _| ids.push(id));
    if let Some(tile_map) = cx.frame.world.tiles.as_deref() {
        ids.extend(tile_map.ids());
    }
    let scanned_objects = ids.len();
    for id in ids {
        let Some(class) = heap.class_of(id) else { continue };
        if !is_tile(id) {
            *world_classes.entry(class).or_default() += 1;
        }
        let inside = w.owned.contains(&id);
        heap.own_fields(id, &mut scratch);
        for &(field, v) in &scratch {
            match v.tag {
                OBJ if !inside && w.owned.contains(&v.data) => {
                    let target = heap.class_of(v.data).unwrap_or(NONE);
                    *in_fields.entry((class, field, target)).or_default() += 1;
                    in_field_holders.entry((class, field)).or_default().insert(id);
                }
                LIST if (v.data as usize) < slots => {
                    if holder[v.data as usize] == Holder::None || !inside {
                        holder[v.data as usize] = Holder::Field(class, field);
                    }
                    if !inside && w.owned_lists.contains(&v.data) {
                        *shared_lists.entry((class, field)).or_default() += 1;
                    }
                }
                _ => {}
            }
        }
    }
    let mut in_globals: HashMap<(u32, u32), u64> = HashMap::new();
    {
        let globals = cx.frame.world.globals.borrow();
        for &(field, slot, _) in &cx.frame.world.global_vars.entries {
            let Some(&v) = globals.get(slot) else { continue };
            match v.tag {
                OBJ if w.owned.contains(&v.data) => {
                    *in_globals.entry((field, heap.class_of(v.data).unwrap_or(NONE))).or_default() += 1;
                }
                LIST if (v.data as usize) < slots => holder[v.data as usize] = Holder::Global(field),
                _ => {}
            }
        }
    }
    let mut sleeping: HashMap<u32, u64> = HashMap::new();
    let mut sleeping_tasks = 0u64;
    let tasks_seen = cx.vm.pending.try_borrow().ok().map(|pending| {
        for task in pending.iter() {
            let mut hit = false;
            for cont in &task.frames {
                let f = &cont.f;
                let values = f.locals.iter().chain(f.args.iter()).chain(cont.stack.iter()).copied().chain([f.src, f.usr, f.dot]);
                let mut n = 0u64;
                for v in values {
                    match v.tag {
                        OBJ if w.owned.contains(&v.data) => n += 1,
                        LIST if w.owned_lists.contains(&v.data) => n += 1,
                        LIST if (v.data as usize) < slots && holder[v.data as usize] == Holder::None => {
                            holder[v.data as usize] = Holder::Sleeping(cont.proc as u32);
                        }
                        _ => {}
                    }
                }
                if n != 0 {
                    *sleeping.entry(cont.proc as u32).or_default() += n;
                    hit = true;
                }
            }
            sleeping_tasks += u64::from(hit);
        }
        pending.len()
    });
    let mut list_hits: HashMap<u32, BTreeMap<u32, u64>> = HashMap::new();
    let mut live_lists = 0u64;
    for l in 0..slots as u32 {
        if !lists.is_live(l) {
            continue;
        }
        live_lists += 1;
        let inside = w.owned_lists.contains(&l);
        let mut visit = |v: Val| match v.tag {
            OBJ if !inside && w.owned.contains(&v.data) => {
                *list_hits.entry(l).or_default().entry(heap.class_of(v.data).unwrap_or(NONE)).or_default() += 1;
            }
            LIST if (v.data as usize) < slots && v.data != l => {
                if parent[v.data as usize] == NONE || !inside {
                    parent[v.data as usize] = l;
                }
                if !inside && w.owned_lists.contains(&v.data) {
                    *list_hits.entry(l).or_default().entry(NONE).or_default() += 1;
                }
            }
            _ => {}
        };
        for v in lists.with_positions(l, <[Val]>::to_vec) {
            visit(v);
        }
        for (k, v) in lists.values_of(l) {
            visit(k);
            visit(v);
        }
    }
    let describe = |mut l: u32| -> String {
        let mut depth = 0;
        loop {
            match holder[l as usize] {
                Holder::Field(class, field) => {
                    return format!("{}.{}{}", class_name(cx, class), name(field), "[]".repeat(depth));
                }
                Holder::Global(field) => return format!("global.{}{}", name(field), "[]".repeat(depth)),
                Holder::Sleeping(proc) => {
                    let path = cx.vm.proc_paths.get(proc as usize).map_or("<proc>", String::as_str);
                    return format!("sleeping {path}{}", "[]".repeat(depth));
                }
                Holder::None => {}
            }
            let up = parent[l as usize];
            if up == NONE || depth >= 8 {
                return format!("<no holder found>{}", "[]".repeat(depth));
            }
            l = up;
            depth += 1;
        }
    };
    let mut in_lists: HashMap<(String, u32), u64> = HashMap::new();
    let mut in_list_count: HashMap<String, u64> = HashMap::new();
    for (l, targets) in list_hits {
        let who = describe(l);
        *in_list_count.entry(who.clone()).or_default() += 1;
        for (class, n) in targets {
            *in_lists.entry((who.clone(), class)).or_default() += n;
        }
    }
    let mut old_list_holders: HashMap<String, u64> = HashMap::new();
    for &l in &w.out_old_lists {
        *old_list_holders.entry(describe(l)).or_default() += 1;
    }

    let target_name = |class: u32| if class == NONE { "<list>".to_string() } else { class_name(cx, class) };
    let mut out_targets: Vec<_> = w
        .out_targets
        .iter()
        .map(|(&class, ids)| {
            let refs: u64 = w.out_obj.iter().filter(|(k, _)| k.2 == class).map(|(_, n)| *n).sum();
            (class, ids.len() as u64, refs, world_classes.get(&class).copied().unwrap_or(0))
        })
        .collect();
    out_targets.sort_by(|a, b| b.2.cmp(&a.2));
    let mut by_class = Map::new();
    let mut level_rows: Vec<_> = level_by_class.into_iter().collect();
    level_rows.sort_by(|a, b| b.1.cmp(&a.1));
    for (class, n) in level_rows {
        by_class.insert(class_name(cx, class), json!(n));
    }
    let mut new_rows: Vec<_> = w.new_by_class.iter().collect();
    new_rows.sort_by(|a, b| b.1.0.cmp(&a.1.0));
    let mut new_by_class = Map::new();
    for (&class, &(n, movables)) in new_rows {
        new_by_class.insert(class_name(cx, class), json!([n, movables]));
    }
    let mut finger_rows = Map::new();
    for ((class, field), (n, sum, lo, hi)) in finger {
        let range = if lo.is_finite() { json!([lo, hi]) } else { Value::Null };
        finger_rows.insert(format!("{}|{}", class_name(cx, class), name(field)), json!([n, format!("{sum:016x}"), range]));
    }
    let report = json!({
        "label": label,
        "rects": area.0.iter().map(|r| json!([r.x0, r.y0, r.z, r.x1 - r.x0 + 1, r.y1 - r.y0 + 1])).collect::<Vec<_>>(),
        "marks": {"objects": marks.objects, "lists": marks.lists, "tick": marks.tick},
        "now": {"objects": heap.arena_len(), "lists": slots, "tick": cx.vm.now.get(), "live_lists": live_lists,
            "scanned_objects": scanned_objects, "sleeping_tasks_seen": tasks_seen},
        "level": {"tiles": tiles, "mobs": mobs, "objs": objs, "by_class": by_class},
        "owned": {"objects": w.owned.len(), "datums_outside_contents": w.owned.len() - w.rect_level.len(),
            "lists": w.owned_lists.len(), "list_items": w.list_items, "new_by_class": new_by_class,
            "inward_by_class": w.inward_by_class.iter().map(|(&class, &n)| (class_name(cx, class), json!(n))).collect::<Map<String, Value>>(),
            "internal_edges": w.internal_edges, "dangling": w.dangling},
        "outbound": {
            "objects": top(w.out_obj.clone(), detail, |k| json!({"from": class_name(cx, k.0), "field": name(k.1), "to": class_name(cx, k.2)})),
            "targets": out_targets.iter().map(|&(class, distinct, refs, world)| json!({"class": class_name(cx, class),
                "distinct": distinct, "refs": refs, "world_instances": world})).collect::<Vec<_>>(),
            "turfs_outside": top(w.out_turf.clone(), detail, |k| json!({"from": class_name(cx, k.0), "field": name(k.1)})),
            "old_lists": top(w.out_list.clone(), detail, |k| json!({"from": class_name(cx, k.0), "field": name(k.1)})),
            "old_lists_distinct": w.out_old_lists.len(),
            "old_list_holders": top(old_list_holders, detail, |k| json!({"holder": k})),
        },
        "inbound": {
            "fields": top(in_fields, detail, |k| json!({"holder": class_name(cx, k.0), "field": name(k.1), "target": target_name(k.2)})),
            "field_holders": top(in_field_holders.into_iter().map(|(k, v)| (k, v.len() as u64)).collect(), detail,
                |k| json!({"holder": class_name(cx, k.0), "field": name(k.1)})),
            "lists": top(in_lists, detail, |k| json!({"holder": k.0, "target": target_name(k.1)})),
            "list_holders": top(in_list_count, detail, |k| json!({"holder": k})),
            "globals": top(in_globals, detail, |k| json!({"global": name(k.0), "target": target_name(k.1)})),
            "sleeping": top(sleeping, detail, |k| json!({"proc": cx.vm.proc_paths.get(*k as usize)})),
            "sleeping_tasks": sleeping_tasks,
            "shared_new_lists": top(shared_lists, detail, |k| json!({"holder": class_name(cx, k.0), "field": name(k.1)})),
        },
        "world_dependent": {
            "ref_strings": top(w.ref_strings.clone(), detail, |k| json!({"class": class_name(cx, k.0), "field": name(k.1)})),
            "appearances": {"distinct": w.appearances.len(), "refs": w.appearance_refs},
        },
        "fingerprint": finger_rows,
        "ms": {"walk": walked.as_secs_f64() * 1000.0, "total": started.elapsed().as_secs_f64() * 1000.0},
    });
    let path = cx.vm.resolve_path(&out);
    std::fs::write(&path, serde_json::to_string(&report).map_err(|e| e.to_string())?)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("tiles", api::make_num(tiles as f64)),
            ("movables", api::make_num((mobs + objs) as f64)),
            ("owned", api::make_num(w.owned.len() as f64)),
            ("lists", api::make_num(w.owned_lists.len() as f64)),
            ("ms", api::make_num(started.elapsed().as_secs_f64() * 1000.0)),
        ],
    )))
}

pub(crate) fn mark(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let marks = Marks {
        objects: cx.frame.heap().arena_len(),
        obj_created: cx.frame.world.next_object_creation.get(),
        lists: cx.frame.lists().slot_count() as u32,
        tick: cx.vm.now.get(),
    };
    cx.vm.engine.handover.marks.set(Some(marks));
    {
        let mut null_slots = cx.vm.engine.handover.null_globals_at_mark.borrow_mut();
        null_slots.clear();
        let globals = cx.frame.world.globals.borrow();
        for (slot, &v) in globals.iter().enumerate() {
            if v.tag == 0 {
                null_slots.insert(slot);
            }
        }
    }
    {
        let mut pre_turfs = cx.vm.engine.handover.pre_turf_state.borrow_mut();
        pre_turfs.clear();
        if let Some(&spec) = args.first()
            && spec.tag != 0
            && let Ok((area, _)) = area_of(cx, spec)
        {
            let heap = cx.frame.heap();
            let lists = cx.frame.lists();
            let overlays_id = cx.vm.special_list_ids()[0];
            let managed_id = cx.vm.string_ids("managed_overlays").first().copied();
            let baseturfs_id = cx.vm.string_ids("baseturfs").first().copied();
            let dyn_lum_id = cx.vm.string_ids("dynamic_lumcount").first().copied();
            let traits_id = cx.vm.string_ids("_status_traits").first().copied();
            let light_on_id = cx.vm.string_ids("light_on").first().copied();
            let light_range_id = cx.vm.string_ids("light_range").first().copied();
            let light_power_id = cx.vm.string_ids("light_power").first().copied();
            let light_color_id = cx.vm.string_ids("light_color").first().copied();
            let turf_flags_id = cx.vm.string_ids("turf_flags").first().copied();
            let excited_id = cx.vm.string_ids("excited").first().copied();
            let exp_res_id = cx.vm.string_ids("explosive_resistance").first().copied();
            let listen_ids = cx.vm.string_ids("_listen_lookup");
            for rect in &area.0 {
                for y in rect.y0..=rect.y1 {
                    for x in rect.x0..=rect.x1 {
                        let Some(tid) = cx.vm.turf_at(i32::from(x), i32::from(y), i32::from(rect.z)) else {
                            continue;
                        };
                        let overlays_len = heap
                            .own(tid, overlays_id)
                            .filter(|v| v.tag == LIST && v.data != NONE && lists.is_live(v.data))
                            .map_or(0, |v| lists.len(v.data));
                        let managed_overlays = managed_id
                            .and_then(|fid| heap.own(tid, fid))
                            .unwrap_or_else(Val::null);
                        let baseturfs = baseturfs_id
                            .and_then(|fid| heap.own(tid, fid))
                            .unwrap_or_else(Val::null);
                        let dynamic_lumcount = dyn_lum_id
                            .and_then(|fid| heap.own(tid, fid))
                            .filter(|v| v.tag == 0x2a)
                            .map_or(0.0, |v| v.as_f32());
                        let mut status_traits = HashSet::new();
                        if let Some(fid) = traits_id
                            && let Some(v) = heap.own(tid, fid)
                            && v.tag == LIST
                            && v.data != NONE
                            && lists.is_live(v.data)
                        {
                            for (k, _) in lists.values_of(v.data) {
                                if k.tag == 0x06 {
                                    status_traits.insert(cx.vm.string_of(k.data));
                                }
                            }
                        }
                        let light_on = light_on_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
                        let light_range = light_range_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
                        let light_power = light_power_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
                        let light_color = light_color_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
                        let turf_flags = turf_flags_id
                            .and_then(|fid| heap.get(tid, fid))
                            .filter(|v| v.tag == 0x2a)
                            .map_or(0, |v| v.as_f32() as u32);
                        let excited = excited_id
                            .and_then(|fid| heap.get(tid, fid))
                            .is_some_and(|v| v.truthy());
                        let explosive_resistance = exp_res_id
                            .and_then(|fid| heap.get(tid, fid))
                            .filter(|v| v.tag == 0x2a)
                            .map_or(0.0, |v| v.as_f32());
                        let mut listen_pairs = HashSet::new();
                        for &fid in &listen_ids {
                            if let Some(v) = heap.own(tid, fid)
                                && v.tag == LIST
                                && v.data != NONE
                                && lists.is_live(v.data)
                            {
                                for (sig, lv) in lists.values_of(v.data) {
                                    if sig.tag != 0x06 {
                                        continue;
                                    }
                                    let s = cx.vm.string_of(sig.data);
                                    if lv.tag == OBJ {
                                        listen_pairs.insert((s, lv.data));
                                    } else if lv.tag == LIST && lv.data != NONE && lists.is_live(lv.data) {
                                        for item in lists.with_positions(lv.data, <[Val]>::to_vec) {
                                            if item.tag == OBJ {
                                                listen_pairs.insert((s.clone(), item.data));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        pre_turfs.insert(
                            tid,
                            PreTurfState {
                                turf_class: heap.class_of(tid).unwrap_or(NONE),
                                overlays_len,
                                managed_overlays,
                                baseturfs,
                                dynamic_lumcount,
                                status_traits,
                                light_on,
                                light_range,
                                light_power,
                                light_color,
                                turf_flags,
                                excited,
                                explosive_resistance,
                                listen_pairs,
                            },
                        );
                    }
                }
            }
        }
    }
    Ok(BridgeOut::Value(api::make_list(
        cx,
        &[api::make_num(f64::from(marks.objects)), api::make_num(f64::from(marks.lists))],
    )))
}

/// `rd_ho_role()`: "builder" in a builder world, "live" in the world the process was started for.
fn role(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    Ok(BridgeOut::Value(api::make_text(cx, if is_builder() { "builder" } else { "live" })))
}

/// `rd_ho_builder_start(ticks)`: start the builder world. Returns 1, or text saying why not.
fn builder_start(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    if is_builder() {
        return Ok(BridgeOut::Value(api::make_text(cx, "a builder world cannot start another")));
    }
    if std::env::var("RUSTYOND_BUILDER_WORLD").as_deref() != Ok("1") {
        return Ok(BridgeOut::Value(api::make_text(cx, "RUSTYOND_BUILDER_WORLD=1 is not set")));
    }
    let ticks = api::arg_num(cx, args, 0)?.max(1.0) as u64;
    Ok(BridgeOut::Value(match crate::start_builder_world(ticks) {
        Ok(()) => api::make_num(1.0),
        Err(why) => api::make_text(cx, &why),
    }))
}

/// `rd_ho_globals_snapshot()`: snapshot every numeric global variable (including proc-local statics).
fn globals_snapshot(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let globals = cx.frame.world.globals.borrow();
    let mut snap = Vec::new();
    for &(name, slot, _) in &cx.frame.world.global_vars.entries {
        if let Some(&v) = globals.get(slot)
            && v.tag == 0x2a
        {
            snap.push((slot, name, v.as_f32()));
        }
    }
    let mut snaps = cx.vm.engine.handover.global_snapshots.borrow_mut();
    let id = snaps.len();
    snaps.push(snap);
    Ok(BridgeOut::Value(api::make_num(id as f64)))
}

/// `rd_ho_globals_diff(snapshot_id)`: JSON array of numeric globals that changed since `snapshot_id`.
fn globals_diff(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let id = api::arg_num(cx, args, 0)? as usize;
    let snaps = cx.vm.engine.handover.global_snapshots.borrow();
    let Some(before) = snaps.get(id) else {
        return Err(format!("unknown globals snapshot {id}"));
    };
    let before_map: HashMap<usize, f32> = before.iter().map(|&(slot, _, v)| (slot, v)).collect();
    let globals = cx.frame.world.globals.borrow();
    let mut changed = Vec::new();
    for &(name, slot, _) in &cx.frame.world.global_vars.entries {
        let Some(&v) = globals.get(slot) else { continue };
        if v.tag != 0x2a {
            continue;
        }
        let now = v.as_f32();
        let prev = before_map.get(&slot).copied();
        if prev.map(f32::to_bits) != Some(now.to_bits()) {
            changed.push(json!({
                "slot": slot,
                "name": cx.vm.string_of(name),
                "before": prev,
                "after": now,
            }));
        }
    }
    let text = serde_json::to_string(&changed).map_err(|e| e.to_string())?;
    Ok(BridgeOut::Value(api::make_text(cx, &text)))
}

/// `rd_ho_offset_counters(spec)`: offset numeric global counter slots (including proc-local statics)
/// so a builder world issues IDs from a range disjoint from the live world.
/// `spec` is an assoc list of `counter_name -> base_value` (or `slot_number -> base_value`).
/// Every matching numeric (or null) global slot whose current value is below `base_value` is raised to `base_value`.
fn offset_counters(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let pairs = api::assoc_items(cx, args[0])?;
    let mut by_name: HashMap<String, f32> = HashMap::new();
    let mut by_slot: HashMap<usize, f32> = HashMap::new();
    for (k, v) in pairs {
        if v.tag != 0x2a {
            continue;
        }
        let base = v.as_f32();
        if k.tag == 0x06 {
            by_name.insert(cx.vm.string_of(k.data), base);
        } else if k.tag == 0x2a {
            by_slot.insert(k.as_f32() as usize, base);
        }
    }
    let mut globals = cx.frame.world.globals.borrow_mut();
    let mut touched = Vec::new();
    for &(name_id, slot, _) in &cx.frame.world.global_vars.entries {
        let name = cx.vm.string_of(name_id);
        let target = by_slot.get(&slot).or_else(|| by_name.get(&name)).copied();
        let Some(base) = target else { continue };
        let Some(cell) = globals.get_mut(slot) else { continue };
        let current = if cell.tag == 0x2a {
            Some(cell.as_f32())
        } else if cell.tag == 0 {
            Some(0.0)
        } else {
            None
        };
        if let Some(cur) = current
            && cur < base
        {
            *cell = Val::num(base);
            touched.push(json!({"slot": slot, "name": name, "from": cur, "to": base}));
        }
    }
    let text = serde_json::to_string(&touched).map_err(|e| e.to_string())?;
    Ok(BridgeOut::Value(api::make_text(cx, &text)))
}

/// `rd_ho_set_rules(spec)`: parse and cache the handover rule set, positional allowlist,
/// time fields, and skip fields once per world so repeated prepares/installs skip reparsing.
pub(crate) fn set_rules(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let spec = api::spec_fields(
        cx,
        args[0],
        &["rules", "allow_positional", "strict", "time_fields", "skip_fields"],
    )?;
    let rules = rules::RuleSet::parse(cx, &spec)?;
    let time_fields: HashSet<u32> = text_list(cx, &spec, "time_fields")
        .iter()
        .flat_map(|n| cx.vm.string_ids(n))
        .collect();
    let skip_fields: HashSet<u32> = text_list(cx, &spec, "skip_fields")
        .iter()
        .flat_map(|n| cx.vm.string_ids(n))
        .collect();
    let count = rules.rules.len();
    *cx.vm.engine.handover.compiled_rules.borrow_mut() = Some(std::sync::Arc::new(
        rules::CompiledRules { rules, time_fields, skip_fields },
    ));
    let _ = cx.vm.engine.handover.globals_map(cx);
    let _ = cx.vm.engine.handover.semantic_mask_for(cx, 0);
    Ok(BridgeOut::Value(api::make_num(count as f64)))
}

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry { name: "rd_ho_role", system: "handover", min_args: 0, max_args: 0, call: role },
        BridgeEntry { name: "rd_ho_builder_start", system: "handover", min_args: 1, max_args: 1, call: builder_start },
        BridgeEntry { name: "rd_ho_builder_stop", system: "handover", min_args: 0, max_args: 0, call: pool::bridge_stop },
        BridgeEntry { name: "rd_ho_set_rules", system: "handover", min_args: 1, max_args: 1, call: set_rules },
        BridgeEntry { name: "rd_ho_mark", system: "handover", min_args: 0, max_args: 1, call: mark },
        BridgeEntry { name: "rd_ho_census", system: "handover", min_args: 1, max_args: 1, call: census },
        BridgeEntry { name: "rd_ho_capture", system: "handover", min_args: 1, max_args: 1, call: transfer::capture },
        BridgeEntry { name: "rd_ho_prepare", system: "handover", min_args: 1, max_args: 1, call: transfer::prepare },
        BridgeEntry { name: "rd_ho_install", system: "handover", min_args: 1, max_args: 1, call: transfer::install },
        BridgeEntry { name: "rd_ho_pool_configure", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_configure },
        BridgeEntry { name: "rd_ho_pool_set_targets", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_set_targets },
        BridgeEntry { name: "rd_ho_pool_request", system: "handover", min_args: 1, max_args: 3, call: pool::bridge_request },
        BridgeEntry { name: "rd_ho_pool_consume", system: "handover", min_args: 2, max_args: 2, call: pool::bridge_consume },
        BridgeEntry { name: "rd_ho_pool_cancel_owner", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_cancel_owner },
        BridgeEntry { name: "rd_ho_pool_next", system: "handover", min_args: 0, max_args: 1, call: pool::bridge_next },
        BridgeEntry { name: "rd_ho_pool_cancel_inflight", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_cancel_inflight },
        BridgeEntry { name: "rd_ho_pool_has", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_has },
        BridgeEntry { name: "rd_ho_pool_stats", system: "handover", min_args: 0, max_args: 0, call: pool::bridge_stats },
        BridgeEntry { name: "rd_ho_pool_take_async", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_take_async },
        BridgeEntry { name: "rd_ho_pool_return_parsed", system: "handover", min_args: 1, max_args: 1, call: pool::bridge_return_parsed },
        BridgeEntry { name: "rd_ho_session_begin", system: "handover", min_args: 1, max_args: 1, call: transfer::session_begin },
        BridgeEntry { name: "rd_ho_session_coa_done", system: "handover", min_args: 2, max_args: 2, call: transfer::session_coa_done },
        BridgeEntry { name: "rd_ho_session_step", system: "handover", min_args: 2, max_args: 2, call: transfer::session_step },
        BridgeEntry { name: "rd_ho_session_commit", system: "handover", min_args: 1, max_args: 1, call: transfer::session_commit },
        BridgeEntry { name: "rd_ho_session_commit_step", system: "handover", min_args: 2, max_args: 2, call: transfer::session_commit_step },
        BridgeEntry { name: "rd_ho_session_abort", system: "handover", min_args: 1, max_args: 2, call: transfer::session_abort },
        BridgeEntry { name: "rd_ho_globals_snapshot", system: "handover", min_args: 0, max_args: 0, call: globals_snapshot },
        BridgeEntry { name: "rd_ho_globals_diff", system: "handover", min_args: 1, max_args: 1, call: globals_diff },
        BridgeEntry { name: "rd_ho_offset_counters", system: "handover", min_args: 1, max_args: 1, call: offset_counters },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tiles::{Proto, TileMap, tile_id};
    use crate::runtime::generator::BINOBJ as GEN_TAG;
    use crate::runtime::{ICON_PIXELS, VEC_TAG, Vector, set_loc, with_test_vm};
    use std::rc::Rc;

    fn setup_tile_world(vm: &mut crate::runtime::Vm<'_>, w: u16, h: u16, d: u16) -> u32 {
        let class = vm.world.default_turf;
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto { class, area };
        let listen = vm.alloc_name("_listen_lookup");
        let sig_procs = vm.alloc_name("_signal_procs");
        let world = Rc::get_mut(&mut vm.world).unwrap();
        let mut map = TileMap::new(
            vm.type_field,
            vm.density_id,
            vm.opacity_id,
            vec![],
            world.ref_counts.clone(),
            world.next_object_creation.clone(),
        );
        map.listener_fields.push(listen);
        let tiles = Rc::new(map);
        tiles.resize_xy(w, h);
        tiles.grow_z(d, proto);
        world.bindings = tiles.bindings.clone();
        world.tiles = Some(tiles.clone());
        let grid = world.grid.get_mut();
        grid.dimensions = (w.into(), h.into(), d.into());
        grid.turfs.clear();
        grid.positions.tiles = Some(tiles.clone());
        world.contents.get_mut().tiles = Some(tiles.clone());
        world.class_var_order[class as usize].extend([vm.name_id, listen, sig_procs]);
        area
    }

    fn add_global(vm: &mut crate::runtime::Vm<'_>, name: &str, initial: Val) -> usize {
        let name_id = vm.alloc_name(name);
        let world = Rc::get_mut(&mut vm.world).unwrap();
        let slot = world.globals.get_mut().len();
        crate::runtime::refcount::counted::track_replace(&world.ref_counts, None, Some(initial));
        world.globals.get_mut().push(initial);
        world.global_vars.entries.push((name_id, slot, 0));
        slot
    }

    fn call_text(res: BridgeResult, cx: &BridgeCx) -> String {
        match res.expect("bridge call succeeded") {
            BridgeOut::Value(v) => cx.vm.string_of(v.data),
            BridgeOut::Wait(_) => panic!("unexpected wait"),
        }
    }

    #[test]
    fn rules_class_matching_is_hierarchical() {
        assert!(rules::class_matches("/area", "/area"));
        assert!(rules::class_matches("/area/ruin/syndicate", "/area"));
        assert!(!rules::class_matches("/area_other", "/area"));
        assert!(!rules::class_matches("/datum/area", "/area"));
        assert_eq!(rules::RuleAction::parse("signal_merge").unwrap(), rules::RuleAction::SignalMerge);
        assert_eq!(rules::RuleAction::parse("z_indexed_append_unique").unwrap(), rules::RuleAction::ZIndexedAppend { unique: true });
        assert!(rules::RuleAction::parse("bogus").is_err());
    }

    #[test]
    fn generator_and_icons_and_counters_roundtrip() {
        with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            // Generator export/import roundtrip
            let txt = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) };
            let g1 = vm.make_generator(&f, &[txt("num"), Val::num(0.0), Val::num(2.5), Val::num(9.5)]).unwrap();
            assert_eq!(g1.tag, GEN_TAG);
            let encoded = vm.export_generator(g1.data).expect("export num generator");
            let g2 = vm.import_generator(&encoded).expect("import num generator");
            assert_eq!(vm.generator_text(g1), vm.generator_text(g2));

            let g_col = vm.make_generator(&f, &[txt("color"), Val::num(1.0), txt("#112233"), txt("#aabbcc")]).unwrap();
            let enc_col = vm.export_generator(g_col.data).expect("export color generator");
            let g_col2 = vm.import_generator(&enc_col).expect("import color generator");
            assert_eq!(vm.generator_text(g_col), vm.generator_text(g_col2));

            // Dynamic resource & ICON_PIXELS roundtrip
            let bytes = include_bytes!("../../tests/probes_diff/filterparamsicon/tile.dmi");
            let dyn_v = vm.icon_store.cache_resource("custom_test.dmi".to_owned(), bytes.to_vec());
            let (name, raw, meta) = vm.icon_store.dynamic_meta(dyn_v.data).expect("dynamic_meta");
            assert_eq!(name, "custom_test.dmi");
            assert_eq!(raw.as_ref(), bytes);
            let imported = vm.icon_store.import_dynamic_resource(name, raw.to_vec(), meta);
            assert_eq!(imported.tag, 0x0c);
            assert_eq!(vm.icon_store.dynamic_bytes(imported.data).unwrap().as_ref(), bytes);

            let pix = vm.icon_new(&[dyn_v]).unwrap();
            assert_eq!(pix.tag, ICON_PIXELS);
            let (res_id, pbytes, zero, rstate) = vm.icon_store.export_pixels(pix.data).expect("export_pixels");
            let pix2 = vm.icon_store.import_pixels(res_id, pbytes.as_deref(), zero, rstate).expect("import_pixels");
            assert_eq!(pix2.tag, ICON_PIXELS);
            drop(f);

            // Global counter snapshot, diff, and offset
            let slot = add_global(vm, "next_mob_id", Val::num(3.0));
            let f2 = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f2, depth: 0, func: "test" };
            let snap = match globals_snapshot(&cx, &[]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!(),
            };
            let spec = api::make_assoc(&cx, &[("next_mob_id", api::make_num(500_000.0))]);
            let touched_txt = call_text(offset_counters(&cx, &[spec]), &cx);
            let touched: Value = serde_json::from_str(&touched_txt).unwrap();
            assert_eq!(touched.as_array().unwrap().len(), 1);
            assert_eq!(vm.world.globals.borrow()[slot].as_f32(), 500_000.0);

            let diff_txt = call_text(globals_diff(&cx, &[snap]), &cx);
            let diff: Value = serde_json::from_str(&diff_txt).unwrap();
            assert!(diff.as_array().unwrap().iter().any(|row| row["name"] == "next_mob_id" && row["after"] == 500_000.0));
        });
    }

    #[test]
    fn handover_carries_filters_verbs_tags_noop_signals_z_lists_and_skips_dead_garbage() {
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 12, 12, 2);
            let listen_id = vm.alloc_name("_listen_lookup");
            let sig_procs_id = vm.alloc_name("_signal_procs");
            let tag_field = vm.alloc_name("custom_tag");
            let gen_field = vm.alloc_name("custom_gen");
            let vec_field = vm.alloc_name("custom_vec");
            let res_field = vm.alloc_name("custom_res");
            let pix_field = vm.alloc_name("custom_pix");
            let held_filter_field = vm.alloc_name("held_filter");
            let app_field = vm.alloc_name("saved_look");

            // Outside registries in globals:
            // 1. Plain list registry `test_reg`
            let reg_list = vm.lists().create(Vec::new(), false);
            add_global(vm, "test_reg", Val { tag: LIST, data: reg_list });
            // 2. Z-indexed registry `test_z_reg` = list(list(), list())
            let z1_list = vm.lists().create(Vec::new(), false);
            let z2_list = vm.lists().create(Vec::new(), false);
            let z_outer = vm.lists().create(vec![Val { tag: LIST, data: z1_list }, Val { tag: LIST, data: z2_list }], false);
            add_global(vm, "test_z_reg", Val { tag: LIST, data: z_outer });
            // 3. Outside signal emitter & listener datum `test_hub`
            let hub_id = vm.heap().alloc(2, &[]);
            add_global(vm, "test_hub", Val::object(hub_id));
            // Pre-existing listener on `test_hub._listen_lookup["sig_a"]` to test 1 -> 2 merge!
            let pre_listener = vm.heap().alloc(2, &[]);
            let sig_a = Val { tag: 0x06, data: vm.alloc_string("sig_a".to_owned()) };
            let hub_lookup = vm.lists().create(Vec::new(), false);
            vm.lists().set(hub_lookup, sig_a, Val::object(pre_listener));
            vm.heap().set(hub_id, listen_id, Val { tag: LIST, data: hub_lookup });

            // Second ground area for target pad (to verify noop_turf keeps target ground & area_override works)
            let other_area = vm.heap().alloc(vm.world.default_area, &[]);
            let ruin_area_class = vm.world.default_area;
            let live_t_noop = tile_id(6, 2, 2);
            {
                let f = vm.standalone_frame(Val::null(), 0);
                set_loc(&f, live_t_noop, Val::object(other_area));
                vm.heap().set(live_t_noop, vm.name_id, Val { tag: 0x06, data: vm.alloc_string("untouched_ground".to_owned()) });
            }

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            mark(&cx, &[]).unwrap();

            // Build a 2x1 ruin on z=1 at (2,2,1)..(3,2,1), where (3,2,1) is a template_noop tile
            // whose area was overridden to a new ruin area.
            let t0 = tile_id(2, 2, 1);
            let t1 = tile_id(3, 2, 1);
            let ruin_area = vm.heap().alloc(ruin_area_class, &[]);
            set_loc(&f, t0, Val::object(ruin_area));
            set_loc(&f, t1, Val::object(ruin_area));
            vm.heap().set(t0, vm.name_id, Val { tag: 0x06, data: vm.alloc_string("ruin_floor".to_owned()) });

            // Movable obj on t0 with: 0x3e, 0x45 generator, vector, dyn_res, ICON_PIXELS,
            // color-matrix filter (with var holding the exact attached filter!), inline filter
            // inside an interned appearance, and runtime-added verbs!
            let obj = vm.heap().alloc(4, &[]); // /obj/probe
            set_loc(&f, obj, Val::object(t0));
            vm.heap().set(obj, tag_field, Val { tag: 0x3e, data: 0 });
            let txt = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.to_owned()) };
            let gen_v = vm.make_generator(&f, &[txt("num"), Val::num(0.0), Val::num(1.0), Val::num(5.0)]).unwrap();
            vm.heap().set(obj, gen_field, gen_v);
            let vec_id = {
                let mut vs = f.world.vectors.borrow_mut();
                let id = vs.len() as u32;
                vs.push(Vector { dim: 3, x: 1.5, y: -2.25, z: 4.0 });
                id
            };
            vm.heap().set(obj, vec_field, Val { tag: VEC_TAG, data: vec_id });
            let dmi = include_bytes!("../../tests/probes_diff/filterparamsicon/tile.dmi");
            let dyn_v = vm.icon_store.cache_resource("ho_test.dmi".to_owned(), dmi.to_vec());
            vm.heap().set(obj, res_field, dyn_v);
            let pix_v = vm.icon_new(&[dyn_v]).unwrap();
            vm.heap().set(obj, pix_field, pix_v);

            // Color-matrix filter attached to obj.filters AND referenced from obj.held_filter!
            let fargs = vm.lists().create(Vec::new(), false);
            vm.lists().set(fargs, txt("type"), txt("color"));
            vm.lists().set(fargs, txt("name"), txt("gas"));
            vm.lists().set(fargs, txt("color"), txt("#4488cc"));
            let raw_filter = vm.make_filter(&f, Val { tag: LIST, data: fargs }).unwrap();
            let flist = vm.filters_list_for(&f, obj, raw_filter).unwrap();
            vm.heap().set(obj, vm.filters_id(), flist);
            let attached_filter = vm.lists().items(flist.data)[0];
            vm.heap().set(obj, held_filter_field, attached_filter);

            // Appearance snapshot capturing that inline filter!
            let look = vm.read_appearance(&f, Val::object(obj));
            vm.heap().set(obj, app_field, look);

            // Runtime-added verb list on obj!
            let verbs_id = vm.special_list_ids()[2];
            let vlist = f.push_list(vec![Val { tag: 0x26, data: 0 }]);
            f.world.verb_lists.borrow_mut().insert(vlist);
            vm.heap().set(obj, verbs_id, Val { tag: LIST, data: vlist });

            // Movable on noop tile t1
            let on_noop = vm.heap().alloc(4, &[]);
            set_loc(&f, on_noop, Val::object(t1));

            // Registrations: test_reg, test_z_reg[1], test_hub._listen_lookup["sig_a"], test_hub._signal_procs[obj]
            vm.lists().append(reg_list, &[Val::object(obj)], &[]);
            vm.lists().append(z1_list, &[Val::object(obj)], &[]);
            let promoted = vm.lists().create(vec![Val::object(pre_listener), Val::object(obj)], false);
            vm.lists().set(hub_lookup, sig_a, Val { tag: LIST, data: promoted });
            let hub_sp = vm.lists().create(Vec::new(), false);
            let tp = vm.lists().create(Vec::new(), false);
            vm.lists().set(tp, sig_a, Val { tag: 0x26, data: 0 });
            vm.lists().set(hub_sp, Val::object(obj), Val { tag: LIST, data: tp });
            vm.heap().set(hub_id, sig_procs_id, Val { tag: LIST, data: hub_sp });

            // Deliberately create an UNREACHABLE dead garbage list pointing at `obj` (simulates lazy GC).
            let dead_list = vm.lists().create(vec![Val::object(obj)], false);
            assert!(vm.lists().is_live(dead_list));

            // Capture!
            let tmp = std::env::temp_dir().join(format!("wp256_ho_unit_{}.capture", std::process::id()));
            let tmp_str = tmp.to_string_lossy().into_owned();
            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(2.0), api::make_num(1.0)])])),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("label", api::make_text(&cx, "unit_full")),
                    ("noop_turfs", api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(1.0), api::make_num(0.0)])])),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                    ("time", api::make_num(100.0)),
                ],
            );
            let cap_txt = call_text(transfer::capture(&cx, &[cap_spec]), &cx);
            let cap_rep: Value = serde_json::from_str(&cap_txt).unwrap();
            assert_eq!(cap_rep["not_carried"].as_object().unwrap().len(), 0, "cap not_carried: {cap_rep}");
            assert_eq!(cap_rep["noop_turfs"], 1);
            assert_eq!(cap_rep["area_overrides"], 1);
            assert_eq!(cap_rep["gens"], 1);
            assert_eq!(cap_rep["dyn_res"], 1);
            assert_eq!(cap_rep["icon_pixels"], 1);
            assert!(cap_rep["registrations"]["dead_garbage_lists_skipped"].as_u64().unwrap() >= 1);

            // Build explicit rule table and install onto z=2 at (5,2,2)..(6,2,2)!
            let r1 = api::make_assoc(&cx, &[("kind", api::make_text(&cx, "list")), ("global", api::make_text(&cx, "test_reg")), ("action", api::make_text(&cx, "append"))]);
            let r2 = api::make_assoc(&cx, &[("kind", api::make_text(&cx, "list")), ("global", api::make_text(&cx, "test_z_reg")), ("action", api::make_text(&cx, "z_indexed_append_unique"))]);
            let r3 = api::make_assoc(&cx, &[("kind", api::make_text(&cx, "listen")), ("path_prefix", api::make_text(&cx, "g:test_hub")), ("action", api::make_text(&cx, "signal_merge"))]);
            let r4 = api::make_assoc(&cx, &[("kind", api::make_text(&cx, "sig_procs")), ("path_prefix", api::make_text(&cx, "g:test_hub")), ("action", api::make_text(&cx, "signal_merge"))]);
            let rules_dm = api::make_list(&cx, &[r1, r2, r3, r4]);

            // Prepare first (also caches parsed capture).
            let target_rects = api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(5.0), api::make_num(2.0), api::make_num(2.0), api::make_num(2.0), api::make_num(1.0)])]);
            let prep_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", target_rects),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", rules_dm),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(other_area))])),
                ],
            );
            let prep_txt = call_text(transfer::prepare(&cx, &[prep_spec]), &cx);
            let prep_rep: Value = serde_json::from_str(&prep_txt).unwrap();
            assert_eq!(prep_rep["ok"], true, "prepare refused: {prep_rep}");

            // Install!
            let inst_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", target_rects),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", rules_dm),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(other_area))])),
                    ("time", api::make_num(250.0)),
                    ("return_assoc", api::make_num(1.0)),
                ],
            );
            let inst_out = match transfer::install(&cx, &[inst_spec]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!(),
            };
            let inst_pairs = api::assoc_items(&cx, inst_out).unwrap();
            let get_k = |name: &str| {
                inst_pairs.iter().find(|(k, _)| k.tag == 0x06 && vm.string_of(k.data) == name).unwrap().1
            };
            let inst_rep: Value = serde_json::from_str(&vm.string_of(get_k("report").data)).unwrap();
            assert_eq!(inst_rep["ok"], true, "install rep: {inst_rep}");
            assert_eq!(inst_rep["write_errors"].as_object().unwrap().len(), 0, "write_errors: {inst_rep}");
            assert_eq!(inst_rep["problems"].as_object().unwrap().len(), 0, "problems: {inst_rep}");

            // Verify installed turf vs untouched noop turf + area override + movable on noop turf.
            let live_t0 = tile_id(5, 2, 2);
            assert_eq!(vm.string_of(vm.heap().own(live_t0, vm.name_id).unwrap().data), "ruin_floor");
            assert_eq!(vm.string_of(vm.heap().own(live_t_noop, vm.name_id).unwrap().data), "untouched_ground");
            assert_eq!(vm.world.contents.borrow().get(live_t_noop).len(), 1);
            assert_eq!(vm.heap().own(live_t_noop, f.world.loc_id_spatial), vm.heap().own(live_t0, f.world.loc_id_spatial));

            // Verify installed movable's special carriers, filter identity, verbs, signals, and z-indexed list!
            let inst_obj = vm.world.contents.borrow().get(live_t0)[0];
            assert_eq!(vm.heap().own(inst_obj, tag_field), Some(Val { tag: 0x3e, data: 0 }));
            assert_eq!(vm.generator_text(vm.heap().own(inst_obj, gen_field).unwrap()), vm.generator_text(gen_v));
            let iv = vm.heap().own(inst_obj, vec_field).unwrap();
            assert_eq!(iv.tag, VEC_TAG);
            assert_eq!(vm.world.vectors.borrow()[iv.data as usize].y, -2.25);
            assert_eq!(vm.heap().own(inst_obj, res_field).unwrap().tag, 0x0c);
            assert_eq!(vm.heap().own(inst_obj, pix_field).unwrap().tag, ICON_PIXELS);

            // Filter identity preserved: inst_obj.filters[1] == inst_obj.held_filter AND owner == inst_obj!
            let inst_flist = vm.heap().own(inst_obj, vm.filters_id()).unwrap();
            let inst_f0 = vm.lists().items(inst_flist.data)[0];
            assert_eq!(vm.heap().own(inst_obj, held_filter_field), Some(inst_f0));
            assert_eq!(vm.filter_owner(inst_f0), Some(inst_obj));
            assert_eq!(vm.lists().get(inst_flist.data, txt("gas")), Some(inst_f0));

            // Verbs restored and registered in verb_lists!
            let inst_vlist = vm.heap().own(inst_obj, verbs_id).unwrap();
            assert!(f.world.verb_lists.borrow().contains(inst_vlist.data));
            assert_eq!(vm.lists().items(inst_vlist.data), vec![Val { tag: 0x26, data: 0 }]);

            // Z-indexed list targeted live z=2 (`z2_list`), NOT builder's z=1 (`z1_list`)!
            assert_eq!(vm.lists().items(z2_list), vec![Val::object(inst_obj)]);
            assert_eq!(vm.lists().items(z1_list), vec![Val::object(obj)]);

            // Signal merge on `test_hub._listen_lookup["sig_a"]` now has all 3 listeners!
            let merged_l = vm.lists().get(hub_lookup, sig_a).unwrap();
            assert_eq!(vm.lists().items(merged_l.data).len(), 3);
            assert!(vm.lists().items(merged_l.data).contains(&Val::object(inst_obj)));

            // Signal procs on `test_hub._signal_procs[inst_obj]["sig_a"]` restored!
            let inst_tp = vm.lists().get(hub_sp, Val::object(inst_obj)).unwrap();
            assert_eq!(vm.lists().get(inst_tp.data, sig_a), Some(Val { tag: 0x26, data: 0 }));

            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(tmp.with_extension("capture.json"));
        });
    }

    #[test]
    fn fail_closed_refusal_blocks_before_mutating_live_world() {
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 8, 8, 1);
            let reg_list = vm.lists().create(Vec::new(), false);
            add_global(vm, "unruled_reg", Val { tag: LIST, data: reg_list });
            let tag_map = vm.lists().create(Vec::new(), false);
            add_global(vm, "tag_map", Val { tag: LIST, data: tag_map });

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            mark(&cx, &[]).unwrap();

            let t0 = tile_id(2, 2, 1);
            vm.heap().set(t0, vm.name_id, Val { tag: 0x06, data: vm.alloc_string("builder_tile".to_owned()) });
            let obj = vm.heap().alloc(4, &[]);
            set_loc(&f, obj, Val::object(t0));
            vm.lists().append(reg_list, &[Val::object(obj)], &[]);
            let key_tag = Val { tag: 0x06, data: vm.alloc_string("dup_key".to_owned()) };
            vm.lists().set(tag_map, key_tag, Val::object(obj));

            let tmp = std::env::temp_dir().join(format!("wp256_ho_refuse_{}.capture", std::process::id()));
            let tmp_str = tmp.to_string_lossy().into_owned();
            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(1.0), api::make_num(1.0)])])),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            call_text(transfer::capture(&cx, &[cap_spec]), &cx);

            // Sentinel on target tile (5,5,1) that must stay UNTOUCHED after refusal.
            let target_t = tile_id(5, 5, 1);
            vm.heap().set(target_t, vm.name_id, Val { tag: 0x06, data: vm.alloc_string("original_live".to_owned()) });
            let target_rects = api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(5.0), api::make_num(5.0), api::make_num(1.0), api::make_num(1.0), api::make_num(1.0)])]);

            // Case 1: Empty rule table in strict mode -> refuses `unruled_in_list`, live tile untouched!
            let empty_rules = api::make_list(&cx, &[]);
            let inst_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", target_rects),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", empty_rules),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let rep1: Value = serde_json::from_str(&call_text(transfer::install(&cx, &[inst_spec]), &cx)).unwrap();
            assert_eq!(rep1["refused"], true);
            assert!(rep1["refusals"].as_object().unwrap().keys().any(|k| k.contains("unruled_in_list")));
            assert_eq!(vm.string_of(vm.heap().own(target_t, vm.name_id).unwrap().data), "original_live");
            assert_eq!(vm.lists().items(reg_list).len(), 1);

            // Case 2: Both lists ruled, but `tag_map["dup_key"]` already exists -> refuses `conflict_in_list` BEFORE mutation!
            let r1 = api::make_assoc(&cx, &[("kind", api::make_text(&cx, "list")), ("global", api::make_text(&cx, "unruled_reg")), ("action", api::make_text(&cx, "append"))]);
            let r2 = api::make_assoc(&cx, &[("kind", api::make_text(&cx, "list")), ("global", api::make_text(&cx, "tag_map")), ("action", api::make_text(&cx, "set_if_empty"))]);
            let conflict_rules = api::make_list(&cx, &[r1, r2]);
            let inst_spec2 = api::make_assoc(
                &cx,
                &[
                    ("rects", target_rects),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", conflict_rules),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let rep2: Value = serde_json::from_str(&call_text(transfer::install(&cx, &[inst_spec2]), &cx)).unwrap();
            assert_eq!(rep2["refused"], true, "rep2: {rep2}");
            assert!(rep2["refusals"].as_object().unwrap().keys().any(|k| k.contains("conflict_in_list")));
            assert_eq!(vm.string_of(vm.heap().own(target_t, vm.name_id).unwrap().data), "original_live");
            assert_eq!(vm.lists().items(reg_list).len(), 1);

            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(tmp.with_extension("capture.json"));
        });
    }

    #[test]
    fn static_global_coa_tracks_refcounts_and_ref_text_preserves_paths() {
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 8, 8, 1);
            let static_list = vm.lists().create(vec![Val::num(11.0), Val::num(22.0)], false);
            add_global(vm, "wp256_pure_static", Val { tag: LIST, data: static_list });
            let global_slot = vm.world.global_vars.entries.iter().find(|&&(n, _, _)| vm.string_of(n) == "wp256_pure_static").unwrap().1;

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            mark(&cx, &[]).unwrap();

            let t0 = tile_id(2, 2, 1);
            let obj = vm.heap().alloc(4, &[]);
            set_loc(&f, obj, Val::object(t0));
            // Store the static global list on the object and a path REF inside a string field.
            let ref_field = vm.alloc_string("ref_holder".to_owned());
            let list_field = vm.alloc_string("static_ref".to_owned());
            let path_val = Val { tag: 0x09, data: 4 };
            let spelled_path = format!("key&{}&end", vm.ref_text(path_val));
            vm.heap().set(obj, ref_field, Val { tag: 0x06, data: vm.alloc_string(spelled_path.clone()) });
            vm.heap().set(obj, list_field, Val { tag: LIST, data: static_list });

            let tmp = std::env::temp_dir().join(format!("wp256_ho_rc_{}.capture", std::process::id()));
            let tmp_str = tmp.to_string_lossy().into_owned();
            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(1.0), api::make_num(1.0)])])),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let cap_rep: Value = serde_json::from_str(&call_text(transfer::capture(&cx, &[cap_spec]), &cx)).unwrap();
            assert_eq!(cap_rep["stale_refs"], 0, "type path ref must not become stale token: {cap_rep}");

            // Simulate a cold live world where `wp256_pure_static` is still null.
            {
                let old = {
                    let mut g = vm.world.globals.borrow_mut();
                    let prev = g[global_slot];
                    g[global_slot] = Val::null();
                    prev
                };
                crate::runtime::refcount::counted::track_replace(&vm.world.ref_counts, Some(old), Some(Val::null()));
            }
            let target_rects = api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(5.0), api::make_num(5.0), api::make_num(1.0), api::make_num(1.0), api::make_num(1.0)])]);
            let inst_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", target_rects),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", api::make_list(&cx, &[])),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let rep: Value = serde_json::from_str(&call_text(transfer::install(&cx, &[inst_spec]), &cx)).unwrap();
            assert_eq!(rep["ok"], true, "install rep: {rep}");
            let materialized = vm.world.globals.borrow()[global_slot];
            assert_eq!(materialized.tag, LIST);
            assert_eq!(vm.lists().items(materialized.data), vec![Val::num(11.0), Val::num(22.0)]);
            // Dropping the global must NOT underflow refcounts (proves set_global_tracked tracked it).
            let underflows_before = crate::runtime::refcount::underflows();
            crate::runtime::refcount::counted::track_replace(&vm.world.ref_counts, Some(materialized), Some(Val::null()));
            assert_eq!(crate::runtime::refcount::underflows(), underflows_before);
            // Restore refcount for clean teardown.
            crate::runtime::refcount::counted::track_replace(&vm.world.ref_counts, Some(Val::null()), Some(materialized));

            // Installed object kept exact path REF string.
            let t5 = tile_id(5, 5, 1);
            let inst_obj = vm.world.contents.borrow().get(t5)[0];
            assert_eq!(vm.string_of(vm.heap().own(inst_obj, ref_field).unwrap().data), spelled_path);

            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(tmp.with_extension("capture.json"));
        });
    }

    #[test]
    fn noop_deltas_and_no_follow_in_taken_objects() {
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 8, 8, 1);
            let dyn_lum_id = vm.alloc_name("dynamic_lumcount");
            let traits_id = vm.alloc_name("_status_traits");
            let turf_flags_id = vm.alloc_name("turf_flags");
            let excited_id = vm.alloc_name("excited");
            let next_id = vm.alloc_name("next");
            let link_id = vm.alloc_name("link");
            let stripped_list_id = vm.alloc_name("stripped_areas");
            let default_turf = vm.world.default_turf as usize;
            Rc::get_mut(&mut vm.world).unwrap().class_var_order[default_turf]
                .extend([dyn_lum_id, traits_id, turf_flags_id, excited_id]);

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            let rect_b = api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(1.0), api::make_num(1.0)])]);
            let t2 = tile_id(2, 2, 1);
            vm.heap().set(t2, turf_flags_id, Val::num(96.0));
            mark(&cx, &[api::make_assoc(&cx, &[("rects", rect_b)])]).unwrap();

            // Simulate a ruin datum on noop tile (2,2,1) whose `next` links to an unrelated
            // background datum and whose `stripped_areas` holds an outside list that must be skipped by walk.
            let ruin_obj = vm.heap().alloc(4, &[]);
            set_loc(&f, ruin_obj, Val::object(t2));
            let ruin_timer = vm.heap().alloc(4, &[]);
            let bg_timer = vm.heap().alloc(4, &[]);
            let stripped_lst = vm.lists().create(vec![Val::object(bg_timer)], false);
            vm.heap().set(ruin_obj, link_id, Val::object(ruin_timer));
            vm.heap().set(ruin_timer, next_id, Val::object(bg_timer));
            vm.heap().set(ruin_timer, stripped_list_id, Val { tag: LIST, data: stripped_lst });

            // Mutate noop turf's dynamic_lumcount, _status_traits, turf_flags, and excited after mark.
            vm.heap().set(t2, dyn_lum_id, Val::num(0.5));
            vm.heap().set(t2, turf_flags_id, Val::num(112.0));
            vm.heap().set(t2, excited_id, Val::num(1.0));
            let tmap = vm.lists().create(Vec::new(), false);
            let rref = Val { tag: 0x06, data: vm.alloc_string(vm.ref_text(Val::object(ruin_obj))) };
            let srcs = vm.lists().create(vec![rref], false);
            let tkey = Val { tag: 0x06, data: vm.alloc_string("chasm_stopped".to_owned()) };
            vm.lists().set(tmap, tkey, Val { tag: LIST, data: srcs });
            vm.heap().set(t2, traits_id, Val { tag: LIST, data: tmap });

            let tmp = std::env::temp_dir().join(format!("wp256_ho_v7_{}.capture", std::process::id()));
            let tmp_str = tmp.to_string_lossy().into_owned();
            let c4_next = format!("{}.next", vm.class_paths[4]);
            let c4_stripped = format!("{}.stripped_areas", vm.class_paths[4]);
            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_b),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("no_follow", api::make_list(&cx, &[api::make_text(&cx, "next")])),
                    ("strip_fields", api::make_list(&cx, &[api::make_text(&cx, &c4_next), api::make_text(&cx, &c4_stripped)])),
                    ("noop_turfs", api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(0.0), api::make_num(0.0)])])),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let cap_rep: Value = serde_json::from_str(&call_text(transfer::capture(&cx, &[cap_spec]), &cx)).unwrap();
            assert_eq!(cap_rep["objects"], 2, "bg_timer via no_follow/strip_fields must NOT be captured: {cap_rep}");

            // Install onto clean noop tile (5,5,1) and verify dynamic_lumcount, _status_traits, turf_flags, and excited.
            let t5 = tile_id(5, 5, 1);
            vm.heap().set(t5, turf_flags_id, Val::num(96.0));
            let rect_i = api::make_list(&cx, &[api::make_list(&cx, &[api::make_num(5.0), api::make_num(5.0), api::make_num(1.0), api::make_num(1.0), api::make_num(1.0)])]);
            let inst_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", api::make_list(&cx, &[])),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let rep: Value = serde_json::from_str(&call_text(transfer::install(&cx, &[inst_spec]), &cx)).unwrap();
            assert_eq!(rep["ok"], true, "install rep: {rep}");
            assert_eq!(vm.heap().own(t5, dyn_lum_id).unwrap().as_f32(), 0.5);
            assert_eq!(vm.heap().own(t5, turf_flags_id).unwrap().as_f32(), 112.0);
            assert_eq!(vm.heap().own(t5, excited_id).unwrap().as_f32(), 1.0);
            let inst_obj = vm.world.contents.borrow().get(t5)[0];
            let expected_ref = vm.ref_text(Val::object(inst_obj));
            let t5_traits = vm.heap().own(t5, traits_id).unwrap();
            assert_eq!(t5_traits.tag, LIST);
            let t5_srcs = vm.lists().get(t5_traits.data, tkey).unwrap();
            assert_eq!(t5_srcs.tag, LIST);
            let items = vm.lists().items(t5_srcs.data);
            assert_eq!(items.len(), 1);
            assert_eq!(vm.string_of(items[0].data), expected_ref);

            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(tmp.with_extension("capture.json"));
        });
    }

    #[test]
    fn installed_ruin_unload_leaves_holder_index_live_counts_and_stores_clean() {
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 12, 12, 2);
            let listen_id = vm.alloc_name("_listen_lookup");
            let sig_procs_id = vm.alloc_name("_signal_procs");
            let held_field = vm.alloc_name("held_ruin_obj");
            let shared_field = vm.alloc_name("shared_ext_ref");
            let turf_datum_field = vm.alloc_name("turf_owned_datum");
            let owned_list_field = vm.alloc_name("owned_list_ref");
            let default_turf = vm.world.default_turf;
            let default_area = vm.world.default_area;
            Rc::get_mut(&mut vm.world).unwrap().class_var_order[default_turf as usize]
                .push(turf_datum_field);

            // Outside holders in the live world before mark:
            let reg_list = vm.lists().create(Vec::new(), false);
            add_global(vm, "unload_test_reg", Val { tag: LIST, data: reg_list });
            let z1_list = vm.lists().create(Vec::new(), false);
            let z2_list = vm.lists().create(Vec::new(), false);
            let z_outer = vm.lists().create(
                vec![Val { tag: LIST, data: z1_list }, Val { tag: LIST, data: z2_list }],
                false,
            );
            add_global(vm, "unload_z_reg", Val { tag: LIST, data: z_outer });
            let ext_holder = vm.heap().alloc(0, &[]);
            add_global(vm, "unload_ext_holder", Val::object(ext_holder));
            let shared_ext = vm.heap().alloc(0, &[]);
            add_global(vm, "unload_shared_ext", Val::object(shared_ext));

            // Pre-existing listener on ext_holder._listen_lookup["sig_u"] to exercise 1 -> 2 merge.
            let pre_listener = vm.heap().alloc(0, &[]);
            let sig_u = Val { tag: 0x06, data: vm.alloc_string("sig_u".to_owned()) };
            let ext_lookup = vm.lists().create(Vec::new(), false);
            vm.lists().set(ext_lookup, sig_u, Val::object(pre_listener));
            vm.heap().set(ext_holder, listen_id, Val { tag: LIST, data: ext_lookup });

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            let rect_b = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            mark(&cx, &[api::make_assoc(&cx, &[("rects", rect_b)])]).unwrap();

            // Build a 2x1 ruin at (2,2,1)..(3,2,1):
            // - t0 (2,2,1): replaced turf in ruin_area holding simple_obj (bulk-delete eligible) + turf_datum
            // - t1 (3,2,1): replaced turf in ruin_area holding complex_obj (registered in outside lists/fields/signals/z-list)
            let t0 = tile_id(2, 2, 1);
            let t1 = tile_id(3, 2, 1);
            let ruin_area = vm.heap().alloc(default_area, &[]);
            set_loc(&f, t0, Val::object(ruin_area));
            set_loc(&f, t1, Val::object(ruin_area));

            let simple_obj = vm.heap().alloc(4, &[]);
            set_loc(&f, simple_obj, Val::object(t0));
            vm.heap().set(simple_obj, shared_field, Val::object(shared_ext));

            let turf_datum = vm.heap().alloc(0, &[]);
            vm.heap().set(t0, turf_datum_field, Val::object(turf_datum));

            let complex_obj = vm.heap().alloc(4, &[]);
            set_loc(&f, complex_obj, Val::object(t1));
            let owned_list = vm.lists().create(vec![Val::object(turf_datum)], false);
            vm.heap().set(complex_obj, owned_list_field, Val { tag: LIST, data: owned_list });

            // Outside registrations pointing at complex_obj:
            vm.lists().append(reg_list, &[Val::object(complex_obj)], &[]);
            vm.lists().append(z1_list, &[Val::object(complex_obj)], &[]);
            vm.heap().set(ext_holder, held_field, Val::object(complex_obj));
            let promoted_b = vm.lists().create(vec![Val::object(pre_listener), Val::object(complex_obj)], false);
            vm.lists().set(ext_lookup, sig_u, Val { tag: LIST, data: promoted_b });
            let sp_outer = vm.lists().create(Vec::new(), false);
            let sp_inner = vm.lists().create(Vec::new(), false);
            vm.lists().set(sp_inner, sig_u, Val { tag: 0x26, data: 0 });
            vm.lists().set(sp_outer, Val::object(complex_obj), Val { tag: LIST, data: sp_inner });
            vm.heap().set(ext_holder, sig_procs_id, Val { tag: LIST, data: sp_outer });

            // Register native lighting receiver/source on builder ruin.
            crate::engine::lighting::bridge::handover_install(
                &cx,
                &[t0, t1],
                &[t0, t1],
                &[(t0, [3.0, 1.0, 1.0, 1.0, 1.0, 1.0, 360.0, 0.0, 0.0, 0.0])],
            );

            let tmp = std::env::temp_dir().join(format!("wp264_ho_unload_{}.capture", std::process::id()));
            let tmp_str = tmp.to_string_lossy().into_owned();
            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_b),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let cap_rep: Value = serde_json::from_str(&call_text(transfer::capture(&cx, &[cap_spec]), &cx)).unwrap();
            assert_eq!(cap_rep["objects"], 6, "unexpected capture count: {cap_rep}");

            // Clear ext_holder.held_field before installing into live z=2 so set_if_empty succeeds cleanly.
            vm.heap().set(ext_holder, held_field, Val::null());

            let tiles = vm.world.tiles.as_ref().unwrap().clone();
            let base_tiles = tiles.live_tile_count();
            let base_atoms = vm.heap().live_atom_count();

            let rules = api::make_list(
                &cx,
                &[
                    api::make_assoc(&cx, &[("kind", api::make_text(&cx, "list")), ("global", api::make_text(&cx, "unload_test_reg")), ("action", api::make_text(&cx, "append_unique"))]),
                    api::make_assoc(&cx, &[("kind", api::make_text(&cx, "list")), ("path_prefix", api::make_text(&cx, "g:unload_z_reg")), ("action", api::make_text(&cx, "z_indexed_append_unique"))]),
                    api::make_assoc(&cx, &[("kind", api::make_text(&cx, "field")), ("field", api::make_text(&cx, "held_ruin_obj")), ("action", api::make_text(&cx, "set_if_empty"))]),
                    api::make_assoc(&cx, &[("kind", api::make_text(&cx, "listen")), ("action", api::make_text(&cx, "signal_merge"))]),
                    api::make_assoc(&cx, &[("kind", api::make_text(&cx, "sig_procs")), ("action", api::make_text(&cx, "signal_merge"))]),
                ],
            );
            let rect_i = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(5.0), api::make_num(5.0), api::make_num(2.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            let inst_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i),
                    ("file", api::make_text(&cx, &tmp_str)),
                    ("rules", rules),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let rep: Value = serde_json::from_str(&call_text(transfer::install(&cx, &[inst_spec]), &cx)).unwrap();
            assert_eq!(rep["ok"], true, "install failed: {rep}");
            assert_eq!(rep["refused"], false, "unexpected refusal: {rep}");

            // Check live counts immediately after install (+3 atoms: ruin_area, simple_obj, complex_obj).
            assert_eq!(tiles.live_tile_count(), base_tiles);
            assert_eq!(vm.heap().live_atom_count(), base_atoms + 3);

            let it0 = tile_id(5, 5, 2);
            let it1 = tile_id(6, 5, 2);
            let inst_area = vm.heap().own(it0, vm.world.loc_id_spatial).unwrap().data;
            let inst_simple = vm.world.contents.borrow().get(it0)[0];
            let inst_complex = vm.world.contents.borrow().get(it1)[0];
            let inst_turf_datum = vm.heap().own(it0, turf_datum_field).unwrap().data;
            let inst_owned_list = vm.heap().own(inst_complex, owned_list_field).unwrap().data;

            // Verify HolderTable recorded every installed reference (object, list, tile, signal table, z-list).
            {
                let counts = vm.world.ref_counts.borrow();
                assert_eq!(counts.object(inst_simple), 1, "simple movable should have refcount 1 (contents only)");
                let h_complex = counts.holders_for(&[Val::object(inst_complex)]);
                assert!(h_complex.lists.contains(&reg_list), "reg_list missing from HolderTable: {h_complex:?}");
                assert!(h_complex.lists.contains(&z2_list), "z2_list missing from HolderTable: {h_complex:?}");
                assert!(h_complex.objects.contains(&ext_holder), "ext_holder missing from HolderTable: {h_complex:?}");
                let h_td = counts.holders_for(&[Val::object(inst_turf_datum)]);
                assert!(h_td.objects.contains(&it0), "tile holder missing from HolderTable: {h_td:?}");
                let h_shared = counts.holders_for(&[Val::object(shared_ext)]);
                assert!(h_shared.objects.contains(&inst_simple), "simple_obj missing as holder of shared_ext: {h_shared:?}");
            }

            // Now unload the installed ruin via the real planet unload mechanisms:
            // 1. Native bulk delete for simple_obj (wp255 path).
            vm.delete_movable(&f, inst_simple);
            assert_eq!(vm.world.ref_counts.borrow().object(inst_simple), 0);

            // 2. Explicit del() for complex_obj and ruin_area (exercises HolderTable-indexed scrub_deleted_refs).
            vm.delete_object(&f, Val::object(inst_complex), 0).unwrap();
            vm.delete_object(&f, Val::object(inst_area), 0).unwrap();

            // 3. Native tile release + lighting/liquid region clear (wp255/wp262 path).
            let unload_rect = crate::engine::level::Rect { z: 2, x: 5, y: 5, w: 2, h: 1 };
            vm.world.light_replace_region(unload_rect, true, None);
            vm.world.liquid_replace_region(unload_rect, true);
            tiles.replace_rect(unload_rect, Proto { class: default_turf, area: ground_area }, None);

            // 4. Advance tick-boundary collector so zero-ref installed lists and datums reclaim cleanly.
            vm.now.set(1);
            vm.collect_tick();
            vm.now.set(2);
            vm.collect_tick();

            // Verify ZERO stale references remain in any outside holder or engine store.
            assert_eq!(tiles.live_tile_count(), base_tiles);
            assert_eq!(vm.heap().live_atom_count(), base_atoms);
            assert_eq!(vm.heap().own(ext_holder, held_field), Some(Val::null()));
            assert!(!vm.lists().items(reg_list).contains(&Val::object(inst_complex)));
            assert!(!vm.lists().items(z2_list).contains(&Val::object(inst_complex)));
            let ext_sig_entry = vm.lists().get(ext_lookup, sig_u).unwrap();
            assert_eq!(ext_sig_entry.tag, LIST);
            assert!(!vm.lists().items(ext_sig_entry.data).contains(&Val::object(inst_complex)));
            assert!(vm.lists().get(sp_outer, Val::object(inst_complex)).is_none());
            assert!(vm.world.contents.borrow().get(it0).is_empty());
            assert!(vm.world.contents.borrow().get(it1).is_empty());
            assert_eq!(vm.world.ref_counts.borrow().object(inst_simple), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(inst_complex), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(inst_area), 0);
            assert_eq!(vm.world.ref_counts.borrow().object(inst_turf_datum), 0);
            assert!(!vm.lists().is_live(inst_owned_list));
            assert!(vm.heap().class_of(inst_turf_datum).is_none());
            assert!(!crate::engine::lighting::bridge::handover_receiver(vm, it0));
            assert!(crate::engine::lighting::bridge::handover_source(vm, it0).is_none());

            // Deleting shared_ext must also succeed cleanly via HolderTable with dead inst_simple compacted/ignored.
            vm.delete_object(&f, Val::object(shared_ext), 0).unwrap();
            assert_eq!(vm.world.ref_counts.borrow().object(shared_ext), 0);

            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(tmp.with_extension("capture.json"));
        });
    }

    static TEST_POOL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn pool_single_use_demand_eviction_and_stop() {
        let _guard = TEST_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pool::reset_for_test();
        pool::configure(Some(10 * 1024 * 1024));
        pool::set_targets(vec![
            pool::BgTarget {
                key: "/bg_a|2".into(),
                type_path: "/bg_a".into(),
                theme: "beach".into(),
                band: 2,
                target: 2,
            },
            pool::BgTarget {
                key: "/bg_b|2".into(),
                type_path: "/bg_b".into(),
                theme: "beach".into(),
                band: 2,
                target: 1,
            },
        ]);
        // Demand takes priority over background targets.
        let pushed = pool::request_demand(vec![("/dem|2".into(), "/dem".into(), "ice".into(), 2, 1)], None, 0);
        assert_eq!(pushed, 1);
        match pool::next_work(0) {
            pool::NextWork::Build { item, is_demand } => {
                assert!(is_demand);
                assert_eq!(item.key, "/dem|2");
            }
            _ => panic!("expected demand item first"),
        }
        assert!(pool::push_entry(pool::PoolEntry {
            key: "/dem|2".into(),
            doc_json: std::sync::Arc::from(&br#"{"v":3}"#[..]),
            noop_offsets: vec![(0, 0)],
            bytes: 4 * 1024 * 1024,
            build_ms: 12.0,
            capture_ms: 2.0,
        }));
        assert_eq!(pool::count_for("/dem|2"), 1);
        // Single-use: first take succeeds, second misses.
        let taken = pool::take_entry("/dem|2");
        assert!(taken.is_some());
        assert!(pool::take_entry("/dem|2").is_none());
        // Background fill + eviction under memory cap (10 MiB): pushing 3 x 5 MiB evicts oldest.
        for key in ["/bg_a|2", "/bg_b|2", "/bg_c|2"] {
            assert!(pool::push_entry(pool::PoolEntry {
                key: key.into(),
                doc_json: std::sync::Arc::from(&br#"{"v":3}"#[..]),
                noop_offsets: vec![],
                bytes: 5 * 1024 * 1024,
                build_ms: 5.0,
                capture_ms: 1.0,
            }));
        }
        let st = pool::stats();
        assert!(st.total_bytes <= st.max_bytes, "total {} > max {}", st.total_bytes, st.max_bytes);
        assert!(st.evictions >= 1);
        assert_eq!(st.misses, 1);
        // Stop wakes immediately and clears cached entries.
        pool::request_stop();
        assert!(matches!(pool::next_work(0), pool::NextWork::Stop));
        assert_eq!(pool::stats().total_entries, 0);
        pool::reset_for_test();
    }

    #[test]
    fn sliced_session_gc_safety_abort_and_commit_with_unload() {
        let _guard = TEST_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pool::reset_for_test();
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 12, 12, 2);
            let default_turf = vm.world.default_turf;
            let default_area = vm.world.default_area;
            let reg_list = vm.lists().create(Vec::new(), false);
            add_global(vm, "sliced_reg", Val { tag: LIST, data: reg_list });
            let tag_field = vm.alloc_name("sliced_tag");
            let list_field = vm.alloc_name("sliced_list");

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };

            // Cache rules once via rd_ho_set_rules.
            let rules_spec = api::make_assoc(
                &cx,
                &[
                    (
                        "rules",
                        api::make_list(
                            &cx,
                            &[api::make_assoc(
                                &cx,
                                &[
                                    ("kind", api::make_text(&cx, "list")),
                                    ("global", api::make_text(&cx, "sliced_reg")),
                                    ("action", api::make_text(&cx, "append_unique")),
                                ],
                            )],
                        ),
                    ),
                    ("allow_positional", api::make_list(&cx, &[])),
                    ("time_fields", api::make_list(&cx, &[])),
                ],
            );
            set_rules(&cx, &[rules_spec]).unwrap();

            let rect_b = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            mark(&cx, &[api::make_assoc(&cx, &[("rects", rect_b)])]).unwrap();

            let t0 = tile_id(2, 2, 1);
            let t1 = tile_id(3, 2, 1);
            let ruin_area = vm.heap().alloc(default_area, &[]);
            set_loc(&f, t0, Val::object(ruin_area));
            set_loc(&f, t1, Val::object(ruin_area));

            let obj = vm.heap().alloc(4, &[]);
            set_loc(&f, obj, Val::object(t0));
            let inner_datum = vm.heap().alloc(0, &[]);
            let inner_list = vm.lists().create(vec![Val::object(inner_datum)], false);
            vm.heap().set(obj, list_field, Val { tag: LIST, data: inner_list });
            vm.heap().set(obj, tag_field, api::make_text(&cx, "hello_sliced"));
            vm.lists().append(reg_list, &[Val::object(obj)], &[]);

            let tiles = vm.world.tiles.as_ref().unwrap().clone();
            let base_tiles = tiles.live_tile_count();
            let base_atoms = vm.heap().live_atom_count();

            // Capture #1 straight into in-memory pool (no file).
            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_b),
                    ("pool_key", api::make_text(&cx, "test_ruin|2")),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let cap_val = match transfer::capture(&cx, &[cap_spec]).unwrap() {
                BridgeOut::Value(v) => v,
                BridgeOut::Wait(_) => panic!("unexpected wait"),
            };
            assert_eq!(vm.lists().get(cap_val.data, api::make_text(&cx, "stored")), Some(Val::num(1.0)));
            assert_eq!(pool::count_for("test_ruin|2"), 1);

            let rect_i = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(5.0), api::make_num(5.0), api::make_num(2.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            let begin_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i),
                    ("pool_key", api::make_text(&cx, "test_ruin|2")),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );

            // 1. Begin -> step -> run tick GC mid-session -> abort -> verify zero leaks & untouched z=2.
            let bres = match transfer::session_begin(&cx, &[begin_spec]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert_eq!(vm.lists().get(bres.data, api::make_text(&cx, "ok")), Some(Val::num(1.0)));
            let h1 = vm.lists().get(bres.data, api::make_text(&cx, "handle")).unwrap();
            let _ = transfer::session_step(&cx, &[h1, api::make_num(10.0)]).unwrap();

            // Tick GC while session is active must NOT reclaim detached objects/lists!
            vm.now.set(1);
            vm.collect_tick();
            assert!(vm.heap().live_atom_count() > base_atoms);
            assert!(vm.world.contents.borrow().get(tile_id(5, 5, 2)).is_empty(), "detached step mutated live turf!");

            // Abort must reclaim every detached atom/datum/list cleanly.
            let _ = transfer::session_abort(&cx, &[h1]).unwrap();
            vm.now.set(2);
            vm.collect_tick();
            vm.now.set(3);
            vm.collect_tick();
            assert_eq!(vm.heap().live_atom_count(), base_atoms, "abort leaked atoms!");
            assert_eq!(tiles.live_tile_count(), base_tiles);
            assert!(vm.world.contents.borrow().get(tile_id(5, 5, 2)).is_empty());

            // 2. Capture #2 -> begin -> step (with GC between slices) -> commit -> verify -> unload!
            let rect_c2 = api::make_list(&cx, &[api::make_list(&cx, &[Val::num(2.0), Val::num(2.0), Val::num(1.0), Val::num(2.0), Val::num(1.0)])]);
            let cap_spec2 = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_c2),
                    ("pool_key", api::make_text(&cx, "test_ruin|2")),
                    ("build_ms", api::make_num(4.2)),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let _ = transfer::capture(&cx, &[cap_spec2]).unwrap();
            let rect_i2 = api::make_list(&cx, &[api::make_list(&cx, &[Val::num(5.0), Val::num(5.0), Val::num(2.0), Val::num(2.0), Val::num(1.0)])]);
            let begin_spec2 = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i2),
                    ("pool_key", api::make_text(&cx, "test_ruin|2")),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let bres2 = match transfer::session_begin(&cx, &[begin_spec2]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            let h2 = vm.lists().get(bres2.data, api::make_text(&cx, "handle")).unwrap();
            let mut tick_n = 4u64;
            loop {
                let sres = match transfer::session_step(&cx, &[h2, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                let done = vm.lists().get(sres.data, api::make_text(&cx, "done")) == Some(Val::num(1.0));
                vm.now.set(tick_n);
                tick_n += 1;
                vm.collect_tick();
                if done {
                    break;
                }
            }
            let cres = match transfer::session_commit(&cx, &[h2]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert_eq!(vm.lists().get(cres.data, api::make_text(&cx, "ok")), Some(Val::num(1.0)));
            assert_eq!(vm.heap().live_atom_count(), base_atoms + 2); // ruin_area + obj

            let it0 = tile_id(5, 5, 2);
            let inst_obj = vm.world.contents.borrow().get(it0)[0];
            let inst_area = vm.heap().own(it0, vm.world.loc_id_spatial).unwrap().data;
            let inst_tag = vm.heap().own(inst_obj, tag_field).unwrap();
            assert_eq!(vm.string_of(inst_tag.data), "hello_sliced");
            assert!(vm.lists().items(reg_list).contains(&Val::object(inst_obj)));

            // Unload installed ruin and confirm exact baseline restored.
            vm.delete_object(&f, Val::object(inst_obj), 0).unwrap();
            vm.delete_object(&f, Val::object(inst_area), 0).unwrap();
            let unload_rect = crate::engine::level::Rect { z: 2, x: 5, y: 5, w: 2, h: 1 };
            tiles.replace_rect(unload_rect, Proto { class: default_turf, area: ground_area }, None);
            vm.now.set(tick_n);
            vm.collect_tick();
            vm.now.set(tick_n + 1);
            vm.collect_tick();
            assert_eq!(vm.heap().live_atom_count(), base_atoms);
            assert_eq!(tiles.live_tile_count(), base_tiles);
            assert!(!vm.lists().items(reg_list).contains(&Val::object(inst_obj)));
            pool::reset_for_test();
        });
    }

    #[test]
    fn async_parse_and_sliced_commit_respect_gc_and_return_unused() {
        let _guard = TEST_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pool::reset_for_test();
        with_test_vm(|vm| {
            let ground_area = setup_tile_world(vm, 10, 10, 2);
            let default_turf = vm.world.default_turf;
            let default_area = vm.world.default_area;
            let tag_field = vm.alloc_name("ruin_tag");
            let reg_list = vm.lists().create(Vec::new(), false);
            add_global(vm, "ho_async_reg", Val { tag: LIST, data: reg_list });

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "rd_ho_session_commit_step" };
            let rules_spec = api::make_assoc(
                &cx,
                &[
                    ("strict", api::make_num(1.0)),
                    (
                        "rules",
                        api::make_list(
                            &cx,
                            &[api::make_assoc(
                                &cx,
                                &[
                                    ("name", api::make_text(&cx, "reg_list")),
                                    ("kind", api::make_text(&cx, "list")),
                                    ("global", api::make_text(&cx, "ho_async_reg")),
                                    ("action", api::make_text(&cx, "append_unique")),
                                ],
                            )],
                        ),
                    ),
                    ("allow_positional", api::make_list(&cx, &[])),
                    ("time_fields", api::make_list(&cx, &[])),
                ],
            );
            set_rules(&cx, &[rules_spec]).unwrap();

            let rect_b = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            mark(&cx, &[api::make_assoc(&cx, &[("rects", rect_b)])]).unwrap();

            let t0 = tile_id(2, 2, 1);
            let t1 = tile_id(3, 2, 1);
            let ruin_area = vm.heap().alloc(default_area, &[]);
            set_loc(&f, t0, Val::object(ruin_area));
            set_loc(&f, t1, Val::object(ruin_area));
            let obj = vm.heap().alloc(4, &[]);
            set_loc(&f, obj, Val::object(t0));
            vm.heap().set(obj, tag_field, api::make_text(&cx, "hello_async_commit"));
            vm.lists().append(reg_list, &[Val::object(obj)], &[]);

            let tiles = vm.world.tiles.as_ref().unwrap().clone();
            let base_tiles = tiles.live_tile_count();
            let base_atoms = vm.heap().live_atom_count();

            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_b),
                    ("pool_key", api::make_text(&cx, "async_ruin|2")),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let _ = transfer::capture(&cx, &[cap_spec]).unwrap();
            assert_eq!(pool::count_for("async_ruin|2"), 1);

            // 1. Take async -> pump -> return unused -> verify entry is back in pool.
            let job1 = match pool::bridge_take_async(&cx, &[api::make_text(&cx, "async_ruin|2")]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert!(job1.as_f32() >= 1.0);
            assert_eq!(pool::count_for("async_ruin|2"), 0);
            vm.now.set(1);
            vm.engine.jobs.pump(vm);
            let ret = match pool::bridge_return_parsed(&cx, &[job1]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert_eq!(ret, Val::num(1.0));
            assert_eq!(pool::count_for("async_ruin|2"), 1);

            // 2. Take async again -> pump -> session_begin(parsed_job) -> step -> commit_step (with GC) -> unload!
            let job2 = match pool::bridge_take_async(&cx, &[api::make_text(&cx, "async_ruin|2")]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            vm.now.set(2);
            vm.engine.jobs.pump(vm);

            let rect_i = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(5.0), api::make_num(5.0), api::make_num(2.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            let begin_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i),
                    ("parsed_job", job2),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let bres = match transfer::session_begin(&cx, &[begin_spec]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert_eq!(vm.lists().get(bres.data, api::make_text(&cx, "ok")), Some(Val::num(1.0)));
            let handle = vm.lists().get(bres.data, api::make_text(&cx, "handle")).unwrap();

            let mut tick_n = 3u64;
            loop {
                let sres = match transfer::session_step(&cx, &[handle, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                let done = vm.lists().get(sres.data, api::make_text(&cx, "done")) == Some(Val::num(1.0));
                vm.now.set(tick_n);
                tick_n += 1;
                vm.collect_tick();
                if done {
                    break;
                }
            }

            let cres = loop {
                let step = match transfer::session_commit_step(&cx, &[handle, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                if vm.lists().get(step.data, api::make_text(&cx, "done")) == Some(Val::num(1.0)) {
                    break step;
                }
                vm.now.set(tick_n);
                tick_n += 1;
                vm.collect_tick();
            };
            assert_eq!(vm.lists().get(cres.data, api::make_text(&cx, "ok")), Some(Val::num(1.0)));
            assert_eq!(vm.heap().live_atom_count(), base_atoms + 2);

            let it0 = tile_id(5, 5, 2);
            let inst_obj = vm.world.contents.borrow().get(it0)[0];
            let inst_area = vm.heap().own(it0, vm.world.loc_id_spatial).unwrap().data;
            let inst_tag = vm.heap().own(inst_obj, tag_field).unwrap();
            assert_eq!(vm.string_of(inst_tag.data), "hello_async_commit");
            assert!(vm.lists().items(reg_list).contains(&Val::object(inst_obj)));

            vm.delete_object(&f, Val::object(inst_obj), 0).unwrap();
            vm.delete_object(&f, Val::object(inst_area), 0).unwrap();
            let unload_rect = crate::engine::level::Rect { z: 2, x: 5, y: 5, w: 2, h: 1 };
            tiles.replace_rect(unload_rect, Proto { class: default_turf, area: ground_area }, None);
            vm.now.set(tick_n);
            vm.collect_tick();
            vm.now.set(tick_n + 1);
            vm.collect_tick();
            assert_eq!(vm.heap().live_atom_count(), base_atoms);
            assert_eq!(tiles.live_tile_count(), base_tiles);
            assert!(!vm.lists().items(reg_list).contains(&Val::object(inst_obj)));
            pool::reset_for_test();
        });
    }

    #[test]
    fn pre_commit_abort_queued_cancel_vis_cleanup_and_pos_index() {
        let _guard = TEST_POOL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        pool::reset_for_test();
        with_test_vm(|vm| {
            // 1. lists.replace_items must invalidate PosIndex so contains() stays accurate.
            let big_list = vm.lists().create((0..40).map(|n| Val::num(n as f32)).collect(), false);
            assert!(vm.lists().contains(big_list, Val::num(25.0)));
            vm.lists().replace_items(big_list, vec![Val::num(99.0), Val::num(100.0)]);
            assert!(!vm.lists().contains(big_list, Val::num(25.0)));
            assert!(vm.lists().contains(big_list, Val::num(99.0)));

            let ground_area = setup_tile_world(vm, 12, 12, 2);
            let default_area = vm.world.default_area;
            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            let rules_spec = api::make_assoc(
                &cx,
                &[
                    ("strict", api::make_num(1.0)),
                    ("rules", api::make_list(&cx, &[])),
                    ("allow_positional", api::make_list(&cx, &[])),
                    ("time_fields", api::make_list(&cx, &[])),
                ],
            );
            set_rules(&cx, &[rules_spec]).unwrap();

            // Build a 2x1 ruin at (2,2,1)..(3,2,1) with a movable that holds a vis_contents child.
            let rect_b = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            mark(&cx, &[api::make_assoc(&cx, &[("rects", rect_b)])]).unwrap();
            let t0 = tile_id(2, 2, 1);
            let t1 = tile_id(3, 2, 1);
            let ruin_area = vm.heap().alloc(default_area, &[]);
            set_loc(&f, t0, Val::object(ruin_area));
            set_loc(&f, t1, Val::object(ruin_area));
            let holder_obj = vm.heap().alloc(4, &[]);
            let vis_child = vm.heap().alloc(4, &[]);
            set_loc(&f, holder_obj, Val::object(t0));
            set_loc(&f, vis_child, Val::object(t1));
            let vc_field = vm.special_list_ids()[4];
            let vc_list = vm.lists().create(vec![Val::object(vis_child)], false);
            let mut mf = vm.standalone_frame(Val::object(holder_obj), 0);
            mf.set_cache(Val::object(holder_obj));
            vm.assign(&mut mf, crate::runtime::Var::Field(vc_field), Val { tag: LIST, data: vc_list }, 0).unwrap();

            let cap_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_b),
                    ("pool_key", api::make_text(&cx, "vis_abort_ruin|2")),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let _ = transfer::capture(&cx, &[cap_spec]).unwrap();
            assert_eq!(pool::count_for("vis_abort_ruin|2"), 1);

            // 2. Cancelling a queued async parse BEFORE pump must return the entry to the pool.
            let job_q = match pool::bridge_take_async(&cx, &[api::make_text(&cx, "vis_abort_ruin|2")]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert_eq!(pool::count_for("vis_abort_ruin|2"), 0);
            let _ = pool::bridge_return_parsed(&cx, &[job_q]).unwrap();
            vm.now.set(1);
            vm.engine.jobs.pump(vm);
            assert_eq!(pool::count_for("vis_abort_ruin|2"), 1, "queued cancel must return entry to pool");

            // 3. Put stale vis_contents on live target turf (5,5,2) to verify vis_forget on replace.
            let target_t0 = tile_id(5, 5, 2);
            let stale_vis_child = vm.heap().alloc(4, &[]);
            let stale_vc_list = vm.lists().create(vec![Val::object(stale_vis_child)], false);
            let mut tf = vm.standalone_frame(Val::object(target_t0), 0);
            tf.set_cache(Val::object(target_t0));
            vm.assign(&mut tf, crate::runtime::Var::Field(vc_field), Val { tag: LIST, data: stale_vc_list }, 0).unwrap();
            assert!(!vm.vis_contents_of(target_t0).is_empty());

            // 4. Pre-commit abort returns the capture to pool cleanly.
            let rect_i = api::make_list(
                &cx,
                &[api::make_list(
                    &cx,
                    &[api::make_num(5.0), api::make_num(5.0), api::make_num(2.0), api::make_num(2.0), api::make_num(1.0)],
                )],
            );
            let begin_spec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i),
                    ("pool_key", api::make_text(&cx, "vis_abort_ruin|2")),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let bres = match transfer::session_begin(&cx, &[begin_spec]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            let h1 = vm.lists().get(bres.data, api::make_text(&cx, "handle")).unwrap();
            assert_eq!(pool::count_for("vis_abort_ruin|2"), 0);
            let _ = transfer::session_step(&cx, &[h1, api::make_num(0.5)]).unwrap();
            let ab = match transfer::session_abort(&cx, &[h1]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            assert_eq!(ab, Val::num(1.0));
            assert_eq!(pool::count_for("vis_abort_ruin|2"), 1, "pre-commit abort must return pool entry");

            // 5. DetachedFields must NOT mutate world.contents.vis before commit, mid-commit abort
            // must be refused, and commit must vis_forget stale turf vis_contents and attach new vis.
            let bres2 = match transfer::session_begin(&cx, &[begin_spec]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            let h2 = vm.lists().get(bres2.data, api::make_text(&cx, "handle")).unwrap();
            let vis_count_before = vm.vis_holders().len();
            loop {
                let sres = match transfer::session_step(&cx, &[h2, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                assert_eq!(
                    vm.vis_holders().len(),
                    vis_count_before,
                    "DetachedFields must not publish detached vis_contents before commit"
                );
                if vm.lists().get(sres.data, api::make_text(&cx, "done")) == Some(Val::num(1.0)) {
                    break;
                }
            }
            // Run sliced commit steps; if commit yields mid-way, session_abort must refuse.
            loop {
                let cres = match transfer::session_commit_step(&cx, &[h2, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                if vm.lists().get(cres.data, api::make_text(&cx, "done")) == Some(Val::num(1.0)) {
                    break;
                }
                assert!(
                    transfer::session_abort(&cx, &[h2]).is_err(),
                    "session_abort must fail after commit has started"
                );
            }
            assert!(
                vm.vis_contents_of(target_t0).is_empty(),
                "replaced turf must forget stale vis_contents"
            );
            let inst_holder = vm.world.contents.borrow().get(target_t0)[0];
            assert_eq!(
                vm.vis_contents_of(inst_holder).len(),
                1,
                "deferred vis_contents on installed movable must attach during commit"
            );
            pool::reset_for_test();
        });
    }

    #[test]
    fn lighting_span_coalescing_and_sliced_post_turf_commit() {
        let tiles = vec![
            tile_id(4, 2, 1),
            tile_id(2, 2, 1),
            tile_id(3, 2, 1),
            tile_id(7, 2, 1),
            tile_id(2, 2, 1), // duplicate
            tile_id(1, 3, 1),
            tile_id(2, 3, 1),
            tile_id(1, 1, 2),
        ];
        let spans = crate::engine::lighting::bridge::handover_coalesce_spans(&tiles);
        assert_eq!(spans, vec![(1, 2, 2, 4), (1, 2, 7, 7), (1, 3, 1, 2), (2, 1, 1, 1)]);
    }

    #[test]
    fn baseturfs_rebase_matches_load_on_top_open_closed_helper_and_override() {
        let extra = [
            ("/turf/open/misc/asteroid/sand/beach", "/turf"),
            ("/turf/open/water/beach", "/turf"),
            ("/turf/closed/mineral/volcanic", "/turf"),
            ("/turf/open/misc/asteroid/basalt", "/turf"),
            ("/turf/open/floor/plating", "/turf"),
            ("/turf/open/space", "/turf"),
            ("/turf/open/lava/smooth", "/turf"),
        ];
        crate::runtime::with_custom_classes_vm(&extra, &[], |vm| {
            let class_of = |vm: &crate::runtime::Vm<'_>, path: &str| -> u32 {
                vm.class_paths.iter().position(|p| p == path).unwrap() as u32
            };
            let pad_sand = class_of(vm, "/turf/open/misc/asteroid/sand/beach");
            let live_water = class_of(vm, "/turf/open/water/beach");
            let live_rock = class_of(vm, "/turf/closed/mineral/volcanic");
            let live_basalt = class_of(vm, "/turf/open/misc/asteroid/basalt");
            let ruin_plating = class_of(vm, "/turf/open/floor/plating");
            let space_turf = class_of(vm, "/turf/open/space");
            let helper_lava = class_of(vm, "/turf/open/lava/smooth");

            let string_lists_id = vm.lists().create(Vec::new(), false);
            add_global(vm, "string_lists", Val { tag: LIST, data: string_lists_id });

            let f = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
            let globals = vm.engine.handover.globals_map(&cx);
            let pad_prefix = vec![pad_sand, pad_sand];
            let mk_list = |classes: &[u32]| -> Val {
                let vals: Vec<Val> = classes.iter().map(|&c| Val { tag: 0x20, data: c }).collect();
                Val { tag: LIST, data: vm.lists().create(vals, false) }
            };
            let read_classes = |v: Val| -> Vec<u32> {
                vm.lists().with_positions(v.data, |items| items.iter().map(|x| x.data).collect())
            };

            // 1. Open live turf: [live_bt, live_type] replaces [pad_sand, pad_sand].
            let cap_open = mk_list(&[pad_sand, pad_sand, ruin_plating]);
            let res_open = transfer::rebase_baseturfs_val(
                &cx,
                &globals,
                Some(live_water),
                Val { tag: 0x20, data: live_basalt },
                cap_open,
                &pad_prefix,
                false,
            );
            assert_eq!(read_classes(res_open), vec![live_basalt, live_water, ruin_plating]);
            // Second call returns the exact same interned GLOB.string_lists entry!
            let res_open2 = transfer::rebase_baseturfs_val(
                &cx,
                &globals,
                Some(live_water),
                Val { tag: 0x20, data: live_basalt },
                cap_open,
                &pad_prefix,
                false,
            );
            assert_eq!(res_open, res_open2, "rebased baseturfs must intern via GLOB.string_lists");

            // 2. Closed live turf: does NOT append live_rock, keeps only [live_basalt, ruin_plating].
            let res_closed = transfer::rebase_baseturfs_val(
                &cx,
                &globals,
                Some(live_rock),
                Val { tag: 0x20, data: live_basalt },
                cap_open,
                &pad_prefix,
                false,
            );
            assert_eq!(read_classes(res_closed), vec![live_basalt, ruin_plating]);

            // 3. baseturf_helper bottom insert: strips blacklisted space from live prefix and keeps helper bottom.
            let cap_helper = mk_list(&[helper_lava, pad_sand, pad_sand, ruin_plating]);
            let res_helper = transfer::rebase_baseturfs_val(
                &cx,
                &globals,
                Some(live_water),
                mk_list(&[space_turf, live_basalt]),
                cap_helper,
                &pad_prefix,
                false,
            );
            assert_eq!(read_classes(res_helper), vec![helper_lava, live_basalt, live_water, ruin_plating]);

            // 4. Explicit .dmm override (no pad_prefix present): kept verbatim.
            let cap_override = mk_list(&[helper_lava, ruin_plating]);
            let res_override = transfer::rebase_baseturfs_val(
                &cx,
                &globals,
                Some(live_water),
                Val { tag: 0x20, data: live_basalt },
                cap_override,
                &pad_prefix,
                false,
            );
            assert_eq!(res_override, cap_override);
        });
    }

    #[test]
    fn additive_multi_owner_demand_priority_eviction_pinning_and_cancel() {
        pool::reset_for_test();
        let mk_entry = |key: &str, bytes: usize| pool::PoolEntry {
            key: key.to_owned(),
            doc_json: std::sync::Arc::from(vec![b'x'; bytes].into_boxed_slice()),
            noop_offsets: Vec::new(),
            bytes,
            build_ms: 1.0,
            capture_ms: 1.0,
        };
        let req = |key: &str, n: usize| {
            (key.to_owned(), format!("/datum/map_template/ruin/{key}"), "beach".to_owned(), 2, n)
        };

        // 3 concurrent planets each request 2 copies of "bar" (prio 0) and 2 copies of "def_bar" (prio 1),
        // plus one distinct near ruin each so round-robin + priority ordering is exercised.
        pool::request_demand(vec![req("bar", 2), req("near_a", 1)], Some("p1|near".into()), 0);
        pool::request_demand(vec![req("bar", 2), req("near_b", 1)], Some("p2|near".into()), 0);
        pool::request_demand(vec![req("bar", 2), req("near_c", 1)], Some("p3|near".into()), 0);
        pool::request_demand(vec![req("bar", 3), req("def_a", 1)], Some("p1|def".into()), 1);

        // Priority 0 must build all 6 copies of "bar" + 3 distinct near ruins before ANY prio-1 item.
        let mut prio0_keys: HashMap<String, usize> = HashMap::new();
        for _ in 0..9 {
            match pool::next_work(0) {
                pool::NextWork::Build { item, is_demand } => {
                    assert!(is_demand);
                    assert_ne!(item.key, "def_a", "priority 1 must wait for priority 0");
                    *prio0_keys.entry(item.key.clone()).or_default() += 1;
                    assert!(pool::push_entry(mk_entry(&item.key, 1024)));
                }
                _ => panic!("expected priority-0 demand work"),
            }
        }
        assert_eq!(prio0_keys.get("bar").copied(), Some(6), "3 owners x 2 copies must be additive");
        assert_eq!(prio0_keys.get("near_a").copied(), Some(1));
        assert_eq!(prio0_keys.get("near_b").copied(), Some(1));
        assert_eq!(prio0_keys.get("near_c").copied(), Some(1));

        // Next work must now move to priority 1 ("bar" #7..#9 and "def_a").
        let mut prio1_seen_def_a = false;
        for _ in 0..4 {
            match pool::next_work(0) {
                pool::NextWork::Build { item, is_demand } => {
                    assert!(is_demand);
                    if item.key == "def_a" {
                        prio1_seen_def_a = true;
                    }
                    assert!(pool::push_entry(mk_entry(&item.key, 1024)));
                }
                _ => panic!("expected priority-1 demand work"),
            }
        }
        assert!(prio1_seen_def_a);
        assert_eq!(pool::count_for("bar"), 9);
        assert!(matches!(pool::next_work(0), pool::NextWork::Idle));

        // Eviction pinning: push a cold un-demanded 6 MiB entry under an 8 MiB cap, then push a
        // demanded 4 MiB entry; the cold entry must be evicted instead of pinned demanded keys.
        pool::configure(Some(8 * 1024 * 1024));
        assert!(pool::push_entry(mk_entry("cold_junk", 6 * 1024 * 1024)));
        assert_eq!(pool::count_for("cold_junk"), 1);
        assert!(pool::push_entry(mk_entry("hot_incoming", 4 * 1024 * 1024)));
        assert_eq!(pool::count_for("cold_junk"), 0, "unpinned cold entry must be evicted first");
        assert_eq!(pool::count_for("bar"), 9, "pinned demanded entries must survive eviction");

        // Consume and cancel release ownership cleanly.
        assert!(pool::consume_demand("p1|near", "bar"));
        assert!(pool::consume_demand("p1|near", "bar"));
        assert!(!pool::consume_demand("p1|near", "bar"));
        assert_eq!(pool::cancel_owner("p1|def"), 4);
        assert_eq!(pool::cancel_owner("p1|def"), 0);
        let st = pool::stats();
        assert_eq!(st.active_owners, 3);
        pool::reset_for_test();
    }
}
