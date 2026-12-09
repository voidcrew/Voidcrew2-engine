//! What a built level is tied to (WP-245). `rd_ho_mark` records the heap bounds before a build.
//! `rd_ho_census` walks the built level afterwards and writes a JSON report: what the level
//! owns, what it references that existed before, and what outside the level references it.
//! Read-only: it never runs game procs and keeps no DM reference between calls.
use super::bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::engine::tiles::{is_tile, tile_xyz};
use crate::runtime::{APPEARANCE, Val};
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};

mod transfer;

pub(super) const OBJ: u8 = 0x29;
pub(super) const LIST: u8 = 0x28;
pub(super) const NONE: u32 = u32::MAX;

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
    pub(crate) lists: u32,
    pub(crate) tick: u64,
}

#[derive(Default)]
pub(crate) struct Handover {
    pub(super) marks: Cell<Option<Marks>>,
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
        &["rects", "out", "label", "no_follow", "detail", "file", "time", "time_fields", "anchors", "skip_fields", "skip_holders"],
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

pub(crate) fn walk(cx: &BridgeCx, area: &Area, marks: Marks, no_follow: &[String]) -> Walk {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let statics = cx.vm.strings.len() as u32;
    let skip: HashSet<u32> = no_follow.iter().flat_map(|n| cx.vm.string_ids(n)).collect();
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
    let mut work = Vec::new();
    {
        let contents = cx.frame.world.contents.borrow();
        let mut stack = Vec::new();
        for rect in &area.0 {
            for y in rect.y0..=rect.y1 {
                for x in rect.x0..=rect.x1 {
                    if let Some(id) = cx.vm.turf_at(i32::from(x), i32::from(y), i32::from(rect.z)) {
                        if w.rect_level.insert(id) {
                            w.order.push(id);
                            stack.push(id);
                        }
                    }
                }
            }
        }
        while let Some(id) = stack.pop() {
            for child in contents.get(id).iter().copied() {
                if w.rect_level.insert(child) {
                    w.order.push(child);
                    stack.push(child);
                }
            }
        }
    }
    w.owned = w.rect_level.clone();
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
                if t >= marks.objects && follow {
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
            } else if l >= marks.lists && follow {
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
    loop {
        while let Some(node) = work.pop() {
            match node {
                Node::Obj(id) => {
                    let Some(class) = heap.class_of(id) else { continue };
                    heap.own_fields(id, &mut fields);
                    // A datum that is not an atom of the level can sit on an intrusive list
                    // shared with unrelated datums. The caller names those fields.
                    let atom = w.rect_level.contains(&id);
                    for &(field, v) in &fields {
                        edge(&mut w, &mut work, class, field, v, atom || !skip.contains(&field));
                    }
                }
                Node::List(l, class, field) => {
                    let items = lists.with_positions(l, <[Val]>::to_vec);
                    w.list_items += items.len() as u64;
                    for v in items {
                        edge(&mut w, &mut work, class, field, v, true);
                    }
                    for (k, v) in lists.values_of(l) {
                        w.list_items += 1;
                        edge(&mut w, &mut work, class, field, k, true);
                        edge(&mut w, &mut work, class, field, v, true);
                    }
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
        for id in marks.objects..heap.arena_len() {
            if w.owned.contains(&id) {
                continue;
            }
            let Some(class) = heap.class_of(id) else { continue };
            heap.own_fields(id, &mut fields);
            let points_in = fields.iter().any(|&(field, v)| {
                if skip.contains(&field) {
                    return false;
                }
                if owned_value(&w, v) {
                    return true;
                }
                // One level of a list the build made for this datum.
                v.tag == LIST && v.data != NONE && v.data >= marks.lists && lists.is_live(v.data) && {
                    lists.with_positions(v.data, |items| items.iter().any(|&item| owned_value(&w, item)))
                        || lists.values_of(v.data).into_iter().any(|(k, x)| owned_value(&w, k) || owned_value(&w, x))
                }
            });
            if points_in {
                w.owned.insert(id);
                w.order.push(id);
                *w.inward_by_class.entry(class).or_default() += 1;
                work.push(Node::Obj(id));
            }
        }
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

fn mark(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let marks = Marks {
        objects: cx.frame.heap().arena_len(),
        lists: cx.frame.lists().slot_count() as u32,
        tick: cx.vm.now.get(),
    };
    cx.vm.engine.handover.marks.set(Some(marks));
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

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry { name: "rd_ho_role", system: "handover", min_args: 0, max_args: 0, call: role },
        BridgeEntry { name: "rd_ho_builder_start", system: "handover", min_args: 1, max_args: 1, call: builder_start },
        BridgeEntry { name: "rd_ho_mark", system: "handover", min_args: 0, max_args: 0, call: mark },
        BridgeEntry { name: "rd_ho_census", system: "handover", min_args: 1, max_args: 1, call: census },
        BridgeEntry { name: "rd_ho_capture", system: "handover", min_args: 1, max_args: 1, call: transfer::capture },
        BridgeEntry { name: "rd_ho_install", system: "handover", min_args: 1, max_args: 1, call: transfer::install },
    ]
}
