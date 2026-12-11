//! Ruin hand-over capture, fail-closed preparation, and installation (WP-245 / WP-256).
//!
//! `rd_ho_capture` writes a built ruin as a world-independent JSON capture: objects and lists
//! created by the build are numbered from zero, text travels as text, looks/filters/icons/
//! generators/vectors/verbs travel by value, dynamic icon resources travel inline, and outside
//! things are named by path from a global, anchor, or relative border/noop tile.
//!
//! `rd_ho_prepare` parses and caches the capture, runs the full fail-closed rule & tie check
//! without mutating the live world, and reports any missing DM-constructed singletons
//! (areas, shared particles, non-bespoke materials, bespoke/processing elements) or exact
//! refusal reasons.
//!
//! `rd_ho_install` reuses the cached capture, runs the complete pre-flight fail-closed gate
//! before mutating any live state, installs the ruin natively (without running game procs),
//! replays ruled registrations (including 0/1/N signal merges and z-level indexed registries),
//! and returns installed object lists for DM semantic joins (timers, AI controllers, spatial
//! grid movables, cameras, telecomms, areas, area overrides, shared particle counts).
use super::pool::{self, PoolEntry};
use super::rules::{
    CachedCapture, CompiledRules, RuleAction, RuleSet, ValidationSummary, ext_holder_meta,
    is_trailing_z_index,
};
use super::{
    LIST, Marks, NONE, OBJ, SEM_AI_CONTROLLER, SEM_AIR_SENSOR, SEM_ALARM_LISTENER, SEM_AREA,
    SEM_CAMERA, SEM_LIGHTING_OBJECT, SEM_MATERIAL, SEM_MATERIAL_CONTAINER, SEM_MOVE_LOOP,
    SEM_OVERLAY_LIGHT, SEM_TELECOMMS, SEM_TIMEDEVENT, WalkOptions, class_name, text_list,
    walk_with_options,
};
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::jobs::JobHandle;
use crate::engine::lighting::bridge as lighting;
use crate::engine::tiles::{is_tile, tile_id, tile_xyz};
use crate::runtime::generator::BINOBJ as GEN_TAG;
use crate::runtime::{
    APPEARANCE, AppearanceBits, FILTER_PATH, FROZEN_TRANSFORM, ICON_PIXELS, MapMutation,
    PIXLOC_TAG, Pixloc, VEC_TAG, Val, Var, Vector, set_loc,
};
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

const NUM: u8 = 0x2a;

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

fn b64_encode(data: &[u8]) -> String {
    const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(LUT[((n >> 18) & 63) as usize] as char);
        out.push(LUT[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { LUT[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { LUT[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn b64_decode(s: &str) -> Vec<u8> {
    fn nib(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in s.bytes() {
        if b == b'=' {
            break;
        }
        let Some(v) = nib(b) else { continue };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Node {
    Obj(u32),
    List(u32),
    Res(u32),
}

#[derive(Clone, Copy)]
enum Step {
    Global(u32, usize),
    Anchor(u32),
    Tile(i64, i64, i64),
    Field(u32),
    Index(u32),
    Key(Val),
}

struct Cap<'c, 'v, 'a> {
    cx: &'c BridgeCx<'v, 'a>,
    statics: u32,
    origin: (i64, i64, i64),
    border_radius: i64,
    area_bounds: Vec<(i64, i64, i64, i64, i64)>,
    obj_ix: HashMap<u32, u32>,
    list_ix: HashMap<u32, u32>,
    from_known: HashSet<Node>,
    strings: Vec<String>,
    string_ix: HashMap<u32, u32>,
    apps: Vec<Value>,
    app_ix: HashMap<u32, u32>,
    dyn_res: Vec<Value>,
    dyn_res_ix: HashMap<u32, u32>,
    icon_pixels: Vec<Value>,
    icon_pixels_ix: HashMap<u32, u32>,
    gens: Vec<Value>,
    gen_ix: HashMap<u32, u32>,
    stale_refs: HashMap<(u8, u32), u32>,
    stale_ref_classes: BTreeMap<String, u64>,
    strip_out_classes: Vec<String>,
    stripped_out_by_class: BTreeMap<String, u64>,
    exts: Vec<Node>,
    ext_ix: HashMap<Node, u32>,
    value_exts: HashSet<u32>,
    used_classes: BTreeSet<u32>,
    used_fields: BTreeSet<u32>,
    unsupported: BTreeMap<String, u64>,
}

impl Cap<'_, '_, '_> {
    fn miss(&mut self, what: &str) {
        *self.unsupported.entry(what.to_string()).or_default() += 1;
    }

    fn ext(&mut self, node: Node) -> u32 {
        if let Some(&i) = self.ext_ix.get(&node) {
            return i;
        }
        let i = self.exts.len() as u32;
        self.exts.push(node);
        self.ext_ix.insert(node, i);
        i
    }

    fn text(&mut self, id: u32) -> u32 {
        if let Some(&i) = self.string_ix.get(&id) {
            return i;
        }
        let i = self.strings.len() as u32;
        self.strings.push(self.cx.vm.string_of(id));
        self.string_ix.insert(id, i);
        i
    }

    fn field(&mut self, id: u32) -> Value {
        if id < self.statics {
            self.used_fields.insert(id);
            json!(id)
        } else {
            json!(self.cx.vm.string_of(id))
        }
    }

    fn near_area(&self, id: u32) -> bool {
        let (x, y, z) = tile_xyz(id);
        let (x, y, z) = (i64::from(x), i64::from(y), i64::from(z));
        self.area_bounds.iter().any(|&(az, x0, y0, x1, y1)| {
            (z - az).abs() <= 1
                && x >= x0 - self.border_radius
                && x <= x1 + self.border_radius
                && y >= y0 - self.border_radius
                && y <= y1 + self.border_radius
        })
    }

    fn dyn_res_id(&mut self, res_id: u32) -> Option<u32> {
        if let Some(&i) = self.dyn_res_ix.get(&res_id) {
            return Some(i);
        }
        let (name, bytes, reference) = self.cx.vm.icon_store.dynamic_meta(res_id)?;
        let i = self.dyn_res.len() as u32;
        let ref_b64 = reference.map(|r| Value::String(b64_encode(&r))).unwrap_or(Value::Null);
        self.dyn_res.push(json!([name, b64_encode(&bytes), ref_b64]));
        self.dyn_res_ix.insert(res_id, i);
        Some(i)
    }

    fn icon_pixels_id(&mut self, slot_id: u32) -> Option<u32> {
        if let Some(&i) = self.icon_pixels_ix.get(&slot_id) {
            return Some(i);
        }
        let (res, bytes, zero, ref_state) = self.cx.vm.icon_store.export_pixels(slot_id)?;
        let row = if let Some(res_id) = res {
            let encoded = self.value(Val { tag: 0x0c, data: res_id });
            json!(["r", encoded])
        } else {
            let b64 = b64_encode(bytes.as_deref().unwrap_or(&[]));
            json!(["b", b64, zero, ref_state])
        };
        let i = self.icon_pixels.len() as u32;
        self.icon_pixels.push(row);
        self.icon_pixels_ix.insert(slot_id, i);
        Some(i)
    }

    fn gen_id(&mut self, gid: u32) -> Option<u32> {
        if let Some(&i) = self.gen_ix.get(&gid) {
            return Some(i);
        }
        let encoded = self.cx.vm.export_generator(gid)?;
        let i = self.gens.len() as u32;
        self.gens.push(encoded);
        self.gen_ix.insert(gid, i);
        Some(i)
    }

    fn stale_ref_id(&mut self, kind: u8, slot: u32) -> u32 {
        let next = self.stale_refs.len() as u32;
        *self.stale_refs.entry((kind, slot)).or_insert(next)
    }

    /// Rewrite `[0x...]` and `%5b0x...%5d` references inside dynamic strings.
    /// Owned objects/lists, nearby tiles, and globally named outside nodes are carried by value.
    /// Dead slots (or slots recycled by unreachable local objects) become consistent capture-local
    /// stale tokens `["S", idx]` so they never pull unrelated outside objects into `exts` and
    /// never collide in the live world.
    fn ref_text(&mut self, tag: u8, id: u32) -> Value {
        let text = self.cx.vm.string_of(id);
        let mut parts = Vec::new();
        let mut rest = text.as_str();
        let mut plain = String::new();
        let mut known = false;
        loop {
            let (at, encoded) = match (rest.find("[0x"), rest.find("%5b0x")) {
                (Some(a), Some(b)) if b < a => (b, true),
                (Some(a), _) => (a, false),
                (None, Some(b)) => (b, true),
                (None, None) => break,
            };
            let (before, from) = rest.split_at(at);
            plain.push_str(before);
            let (spelled, taken) = if encoded {
                match from[3..].find("%5d") {
                    Some(end) => (format!("[{}]", &from[3..3 + end]), 3 + end + 3),
                    None => (String::new(), 0),
                }
            } else {
                match from.find(']') {
                    Some(end) => (from[..=end].to_string(), end + 1),
                    None => (String::new(), 0),
                }
            };
            let parsed = crate::runtime::parse_text_ref(&spelled).filter(|(_, _, after)| after.is_empty());
            let Some((kind, slot, _)) = parsed else {
                let skip = if encoded { 5 } else { 3 };
                plain.push_str(&from[..skip]);
                rest = &from[skip..];
                continue;
            };
            let target = self.cx.vm.ref_target(kind, slot);
            let carried = match target.tag {
                OBJ => {
                    self.obj_ix.contains_key(&target.data)
                        || (is_tile(target.data) && self.near_area(target.data))
                        || self.from_known.contains(&Node::Obj(target.data))
                }
                LIST if target.data != NONE => {
                    self.list_ix.contains_key(&target.data)
                        || self.from_known.contains(&Node::List(target.data))
                }
                0x0c | 0x08..=0x0b | 0x20 | 0x26 | 0x0e | 0x2a | APPEARANCE => true,
                _ => false,
            };
            if carried {
                if !plain.is_empty() {
                    parts.push(json!(std::mem::take(&mut plain)));
                }
                let value = self.value(target);
                parts.push(if encoded { json!(["E", value]) } else { value });
                known = true;
            } else {
                if target.tag == OBJ
                    && let Some(c) = self.cx.frame.heap().class_of(target.data)
                {
                    *self.stale_ref_classes.entry(class_name(self.cx, c)).or_default() += 1;
                } else {
                    *self.stale_ref_classes.entry("<dead>".to_string()).or_default() += 1;
                }
                if !plain.is_empty() {
                    parts.push(json!(std::mem::take(&mut plain)));
                }
                let sid = self.stale_ref_id(kind, slot);
                let tok = json!(["S", sid]);
                parts.push(if encoded { json!(["E", tok]) } else { tok });
                known = true;
            }
            rest = &from[taken..];
        }
        plain.push_str(rest);
        if !known {
            return json!(["s", tag, self.text(id)]);
        }
        if !plain.is_empty() {
            parts.push(json!(plain));
        }
        json!(["r", tag, parts])
    }

    fn is_stripped_out(&self, v: Val) -> bool {
        if v.tag != OBJ || self.strip_out_classes.is_empty() || self.obj_ix.contains_key(&v.data) || is_tile(v.data) {
            return false;
        }
        let Some(c) = self.cx.frame.heap().class_of(v.data) else { return false };
        let cname = class_name(self.cx, c);
        self.strip_out_classes
            .iter()
            .any(|want| super::rules::class_matches(&cname, want))
    }

    fn value(&mut self, v: Val) -> Value {
        let cx = self.cx;
        let heap = cx.frame.heap();
        match v.tag {
            0 => Value::Null,
            NUM => {
                let n = v.as_f32();
                if n.is_finite() { json!(f64::from(n)) } else { json!(["b", v.data]) }
            }
            OBJ => {
                if let Some(&i) = self.obj_ix.get(&v.data) {
                    json!(["o", i])
                } else if is_tile(v.data) {
                    let (x, y, z) = tile_xyz(v.data);
                    json!([
                        "T",
                        i64::from(x) - self.origin.0,
                        i64::from(y) - self.origin.1,
                        i64::from(z) - self.origin.2
                    ])
                } else if let Some(c) = heap.class_of(v.data) {
                    if !self.strip_out_classes.is_empty() {
                        let cname = class_name(cx, c);
                        if self.strip_out_classes.iter().any(|want| super::rules::class_matches(&cname, want)) {
                            *self.stripped_out_by_class.entry(cname).or_default() += 1;
                            return Value::Null;
                        }
                    }
                    let i = self.ext(Node::Obj(v.data));
                    self.value_exts.insert(i);
                    json!(["x", i])
                } else {
                    self.miss("reference to a deleted object");
                    Value::Null
                }
            }
            LIST => {
                if v.data == NONE {
                    self.miss("the world contents list");
                    Value::Null
                } else if let Some(&i) = self.list_ix.get(&v.data) {
                    json!(["l", i])
                } else {
                    let i = self.ext(Node::List(v.data));
                    self.value_exts.insert(i);
                    json!(["x", i])
                }
            }
            0x06 | 0x0d | 0x27 => {
                if v.data < self.statics {
                    json!(["k", v.tag, v.data])
                } else if {
                    let text = self.cx.vm.string_text(v.data);
                    text.contains("[0x") || text.contains("%5b0x")
                } {
                    self.ref_text(v.tag, v.data)
                } else {
                    json!(["s", v.tag, self.text(v.data)])
                }
            }
            APPEARANCE => json!(["a", self.app(v.data)]),
            // Compiled type paths (0x08..=0x0b, 0x20, 0x24, 0x3b, 0x3e, 0x3f, 0x59) and procs (0x26).
            0x08..=0x0b | 0x20 | 0x24 | 0x26 | 0x3b | 0x3e | 0x3f | 0x59 => {
                json!(["k", v.tag, v.data])
            }
            0x0c => {
                if let Some(idx) = self.dyn_res_id(v.data) {
                    json!(["D", idx])
                } else {
                    json!(["k", v.tag, v.data])
                }
            }
            ICON_PIXELS => {
                if let Some(idx) = self.icon_pixels_id(v.data) {
                    json!(["I", idx])
                } else {
                    self.miss("pixels of an /icon object");
                    Value::Null
                }
            }
            GEN_TAG => {
                if let Some(idx) = self.gen_id(v.data) {
                    json!(["G", idx])
                } else {
                    self.miss("native generator value");
                    Value::Null
                }
            }
            VEC_TAG => {
                if let Some(vec) = cx.frame.world.vectors.borrow().get(v.data as usize).copied() {
                    json!(["V", vec.dim, vec.x.to_bits(), vec.y.to_bits(), vec.z.to_bits()])
                } else {
                    self.miss("invalid vector value");
                    Value::Null
                }
            }
            PIXLOC_TAG => {
                if let Some(pl) = cx.frame.world.pixlocs.borrow().get(v.data as usize).copied() {
                    json!(["P", pl.x.to_bits(), pl.y.to_bits(), pl.z])
                } else {
                    self.miss("invalid pixloc value");
                    Value::Null
                }
            }
            tag => {
                self.miss(&format!("value tag 0x{tag:02x}"));
                Value::Null
            }
        }
    }

    fn app(&mut self, id: u32) -> u32 {
        if let Some(&i) = self.app_ix.get(&id) {
            return i;
        }
        let i = self.apps.len() as u32;
        self.apps.push(Value::Null);
        self.app_ix.insert(id, i);
        let value = Val { tag: APPEARANCE, data: id };
        let entries: Vec<(u32, Val)> = self
            .cx
            .vm
            .appearances
            .borrow()
            .entries
            .get(id as usize)
            .map(|e| e.entries().collect())
            .unwrap_or_default();
        let bits = self.cx.vm.appearance_bits(value).word();
        let transform = self.cx.vm.appearance_transform(value);
        let mut fields = Vec::new();
        let mut filter_scratch = Vec::new();
        for (field, v) in entries {
            if field >= u32::MAX - 3 || v.tag == FROZEN_TRANSFORM {
                continue;
            }
            let carried = if v.tag == LIST {
                let items = self.cx.frame.lists().with_positions(v.data, <[Val]>::to_vec);
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if self.cx.vm.is_filter(item) {
                        filter_scratch.clear();
                        self.cx.frame.heap().own_fields(item.data, &mut filter_scratch);
                        let mut f_pairs = Vec::with_capacity(filter_scratch.len());
                        for &(fk, fv) in &filter_scratch {
                            f_pairs.push(json!([self.field(fk), self.value(fv)]));
                        }
                        out.push(json!(["F", f_pairs]));
                    } else {
                        out.push(self.value(item));
                    }
                }
                json!(["L", out])
            } else {
                self.value(v)
            };
            fields.push(json!([self.field(field), carried]));
        }
        self.apps[i as usize] = json!({"f": fields, "t": transform, "b": bits});
        i
    }
}

/// Collect world singletons (elements, singleton areas, shared particles, non-bespoke materials,
/// spatial grid categories, AI behaviors/subtrees, icon caches) so first-use singletons created
/// during a cold build stay outside `owned` and travel via create-or-alias descriptors.
fn collect_singletons(cx: &BridgeCx) -> (HashSet<u32>, HashSet<u32>) {
    let mut objs = HashSet::new();
    let mut lists = HashSet::new();
    let heap = cx.frame.heap();
    let list_store = cx.frame.lists();
    let globals = cx.frame.world.globals.borrow();
    let global_val = |name: &str| -> Option<Val> {
        let &(_, slot, _) = cx
            .frame
            .world
            .global_vars
            .entries
            .iter()
            .find(|&&(n, _, _)| cx.vm.string_of(n) == name)?;
        globals.get(slot).copied()
    };
    let field_val = |obj: Val, name: &str| -> Option<Val> {
        if obj.tag != OBJ {
            return None;
        }
        cx.vm.string_ids(name).into_iter().find_map(|id| heap.own(obj.data, id))
    };
    let listen_ids: Vec<u32> = cx.vm.string_ids("_listen_lookup");
    let sig_ids: Vec<u32> = cx.vm.string_ids("_signal_procs");
    let mark_sig_lists = |obj_id: u32, lists: &mut HashSet<u32>| {
        for &fid in listen_ids.iter().chain(sig_ids.iter()) {
            if let Some(v) = heap.own(obj_id, fid)
                && v.tag == LIST
                && v.data != NONE
                && list_store.is_live(v.data)
            {
                lists.insert(v.data);
                for (_, sub) in list_store.values_of(v.data) {
                    if sub.tag == LIST && sub.data != NONE && list_store.is_live(sub.data) {
                        lists.insert(sub.data);
                    }
                }
            }
        }
    };

    // 1. SSdcs.elements_by_type -> /datum/element singletons (+ their direct list & image fields)
    let mut elem_fields = Vec::new();
    let mut img_fields = Vec::new();
    if let Some(ssdcs) = global_val("SSdcs")
        && let Some(ebt) = field_val(ssdcs, "elements_by_type")
        && ebt.tag == LIST
        && list_store.is_live(ebt.data)
    {
        lists.insert(ebt.data);
        for (_, v) in list_store.values_of(ebt.data) {
            if v.tag == OBJ {
                objs.insert(v.data);
                mark_sig_lists(v.data, &mut lists);
                heap.own_fields(v.data, &mut elem_fields);
                for &(fid, fv) in &elem_fields {
                    if fv.tag == LIST && fv.data != NONE && list_store.is_live(fv.data) {
                        lists.insert(fv.data);
                        if cx.vm.string_of(fid) == "generated_visual_overlays" {
                            list_store.for_each_assoc(fv.data, |_, ov| {
                                if ov.tag == OBJ {
                                    objs.insert(ov.data);
                                }
                            });
                        }
                    } else if fv.tag == OBJ
                        && (heap.kind_of(fv.data) == 0x0d
                            || heap.class_of(fv.data).is_some_and(|c| cx.vm.is_image_family(c)))
                    {
                        objs.insert(fv.data);
                        heap.own_fields(fv.data, &mut img_fields);
                        for &(_, ifv) in &img_fields {
                            if ifv.tag == LIST && ifv.data != NONE && list_store.is_live(ifv.data) {
                                lists.insert(ifv.data);
                            }
                        }
                    }
                }
            }
        }
    }
    // 2. GLOB.areas_by_type -> singleton /area instances (per-ruin /area/ruin are not in here)
    if let Some(abt) = global_val("areas_by_type")
        && abt.tag == LIST
        && list_store.is_live(abt.data)
    {
        lists.insert(abt.data);
        for (_, v) in list_store.values_of(abt.data) {
            if v.tag == OBJ {
                objs.insert(v.data);
                mark_sig_lists(v.data, &mut lists);
            }
        }
    }
    // 3. GLOB.shared_particles -> key_str -> list(list(holder1, holder2, ...), user_count)
    if let Some(sp) = global_val("shared_particles")
        && sp.tag == LIST
        && list_store.is_live(sp.data)
    {
        lists.insert(sp.data);
        for (_, v) in list_store.values_of(sp.data) {
            if v.tag == LIST && v.data != NONE && list_store.is_live(v.data) {
                lists.insert(v.data);
                if let Some(holders_list) = list_store.with_positions(v.data, |items| items.first().copied())
                    && holders_list.tag == LIST
                    && holders_list.data != NONE
                    && list_store.is_live(holders_list.data)
                {
                    lists.insert(holders_list.data);
                    for holder in list_store.with_positions(holders_list.data, <[Val]>::to_vec) {
                        if holder.tag == OBJ {
                            objs.insert(holder.data);
                            if let Some(pv) = field_val(holder, "particles")
                                && pv.tag == OBJ
                            {
                                objs.insert(pv.data);
                            }
                        }
                    }
                }
            }
        }
    }
    // 4. SSspatial_grid.spatial_grid_categories -> key -> category list
    if let Some(sg) = global_val("SSspatial_grid")
        && let Some(cats) = field_val(sg, "spatial_grid_categories")
        && cats.tag == LIST
        && list_store.is_live(cats.data)
    {
        lists.insert(cats.data);
        for (_, v) in list_store.values_of(cats.data) {
            if v.tag == LIST && v.data != NONE && list_store.is_live(v.data) {
                lists.insert(v.data);
            }
        }
    }
    // 5. Non-bespoke SSmaterials.materials (keyed by typepath 0x20) & SSmaterials.material_combos
    if let Some(ssmat) = global_val("SSmaterials") {
        if let Some(mats) = field_val(ssmat, "materials")
            && mats.tag == LIST
            && list_store.is_live(mats.data)
        {
            lists.insert(mats.data);
            for (k, v) in list_store.values_of(mats.data) {
                if k.tag == 0x20 && v.tag == OBJ {
                    objs.insert(v.data);
                }
            }
        }
        if let Some(combos) = field_val(ssmat, "material_combos")
            && combos.tag == LIST
            && list_store.is_live(combos.data)
        {
            lists.insert(combos.data);
            for (_, v) in list_store.values_of(combos.data) {
                if v.tag == LIST && v.data != NONE && list_store.is_live(v.data) {
                    lists.insert(v.data);
                }
            }
        }
    }
    // 6. SSai_behaviors.ai_behaviors & targeting_strategies
    if let Some(ssai) = global_val("SSai_behaviors") {
        for fname in ["ai_behaviors", "targeting_strategies"] {
            if let Some(tbl) = field_val(ssai, fname)
                && tbl.tag == LIST
                && list_store.is_live(tbl.data)
            {
                lists.insert(tbl.data);
                for (_, v) in list_store.values_of(tbl.data) {
                    if v.tag == OBJ {
                        objs.insert(v.data);
                    }
                }
            }
        }
    }
    // 7. Icon caches (SSgreyscale.gags_cache, GLOB.limb_icon_cache)
    if let Some(ssg) = global_val("SSgreyscale")
        && let Some(gc) = field_val(ssg, "gags_cache")
        && gc.tag == LIST
        && list_store.is_live(gc.data)
    {
        lists.insert(gc.data);
    }
    if let Some(lic) = global_val("limb_icon_cache")
        && lic.tag == LIST
        && list_store.is_live(lic.data)
    {
        lists.insert(lic.data);
    }
    // 8. Pure-value interning caches (created on first use, keyed by string/typepath)
    for cname in [
        "string_lists",
        "bitflag_lists",
        "string_assoc_lists",
        "cached_storage_typecaches",
        "typelists",
        "wire_color_directory",
    ] {
        if let Some(tbl) = global_val(cname)
            && tbl.tag == LIST
            && list_store.is_live(tbl.data)
        {
            lists.insert(tbl.data);
            for (_, v) in list_store.values_of(tbl.data) {
                if v.tag == LIST && v.data != NONE && list_store.is_live(v.data) {
                    lists.insert(v.data);
                    if cname == "typelists" {
                        for (_, sub) in list_store.values_of(v.data) {
                            if sub.tag == LIST && sub.data != NONE && list_store.is_live(sub.data) {
                                lists.insert(sub.data);
                            }
                        }
                    }
                }
            }
        }
    }
    // 9. GLOB.human_npc_singletons -> per-type singleton datums made on first use
    if let Some(hns) = global_val("human_npc_singletons")
        && hns.tag == LIST
        && list_store.is_live(hns.data)
    {
        lists.insert(hns.data);
        for (_, v) in list_store.values_of(hns.data) {
            if v.tag == OBJ {
                objs.insert(v.data);
            }
        }
    }
    // 10. /datum/component/fantasy.affixListing -> lazy static table of /datum/fantasy_affix singletons
    if let Some(al) = global_val("affixListing")
        && al.tag == LIST
        && list_store.is_live(al.data)
    {
        lists.insert(al.data);
        list_store.with_positions(al.data, |items| {
            for &v in items {
                if v.tag == OBJ {
                    objs.insert(v.data);
                }
            }
        });
    }
    // 11. /obj/machinery/computer/arcade/orion_trail.orion_events -> lazy static weighted event singletons
    if let Some(oe) = global_val("orion_events")
        && oe.tag == LIST
        && list_store.is_live(oe.data)
    {
        lists.insert(oe.data);
        list_store.with_positions(oe.data, |items| {
            for &v in items {
                if v.tag == OBJ {
                    objs.insert(v.data);
                }
            }
        });
        list_store.for_each_assoc(oe.data, |k, v| {
            if k.tag == OBJ {
                objs.insert(k.data);
            }
            if v.tag == OBJ {
                objs.insert(v.data);
            }
        });
    }
    // 12. /datum/action/chameleon_outfit.standard_outfit_options -> lazy static job outfit singletons
    if let Some(soo) = global_val("standard_outfit_options")
        && soo.tag == LIST
        && list_store.is_live(soo.data)
    {
        lists.insert(soo.data);
        list_store.for_each_assoc(soo.data, |_, v| {
            if v.tag == OBJ {
                objs.insert(v.data);
            }
        });
    }
    // 13. SSradio.frequencies -> lazy /datum/radio_frequency singletons
    if let Some(ssr) = global_val("SSradio")
        && let Some(freqs) = field_val(ssr, "frequencies")
        && freqs.tag == LIST
        && list_store.is_live(freqs.data)
    {
        lists.insert(freqs.data);
        list_store.for_each_assoc(freqs.data, |_, v| {
            if v.tag == OBJ {
                objs.insert(v.data);
            }
        });
    }
    (objs, lists)
}

/// Sound reachability from every live outside GC root (globals, anchors, outside turfs/areas/
/// contents, clients, pending tasks, tag_index, lighting, filters). Any outside list or datum
/// NOT in this set is proven unreachable garbage waiting for lazy GC sweep.
fn live_outside_roots(
    cx: &BridgeCx,
    owned: &HashSet<u32>,
    owned_lists: &HashSet<u32>,
    anchors: &[(String, Val)],
) -> (HashSet<u32>, HashSet<u32>) {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let mut live_objs = HashSet::new();
    let mut live_lists = HashSet::new();
    let mut work: Vec<Node> = Vec::new();
    let gc_destroyed_ids: HashSet<u32> = cx.vm.string_ids("gc_destroyed").into_iter().collect();
    let is_qdeleted = |id: u32| -> bool {
        gc_destroyed_ids
            .iter()
            .any(|&fid| heap.own(id, fid).is_some_and(|v| v.tag != 0))
    };
    let push_val = |v: Val, live_objs: &mut HashSet<u32>, live_lists: &mut HashSet<u32>, work: &mut Vec<Node>| {
        match v.tag {
            OBJ if !owned.contains(&v.data) && heap.class_of(v.data).is_some() && !is_qdeleted(v.data) => {
                if live_objs.insert(v.data) {
                    work.push(Node::Obj(v.data));
                }
            }
            LIST if v.data != NONE && !owned_lists.contains(&v.data) && lists.is_live(v.data) => {
                if live_lists.insert(v.data) {
                    work.push(Node::List(v.data));
                }
            }
            _ => {}
        }
    };

    // 1. Anchors & globals
    for (_, v) in anchors {
        push_val(*v, &mut live_objs, &mut live_lists, &mut work);
    }
    {
        let globals = cx.frame.world.globals.borrow();
        for &v in globals.iter() {
            push_val(v, &mut live_objs, &mut live_lists, &mut work);
        }
    }
    // 2. All outside turfs, outside areas, and clients
    let mut all_ids = Vec::new();
    heap.visit_live_rows(|id, _| {
        let kind = heap.kind_of(id);
        if !owned.contains(&id) && matches!(kind, 0x0a | 0x0b | 0x05) {
            all_ids.push(id);
        }
    });
    if let Some(tile_map) = cx.frame.world.tiles.as_deref() {
        for id in tile_map.ids() {
            if !owned.contains(&id) {
                all_ids.push(id);
            }
        }
    }
    for id in all_ids {
        push_val(Val::object(id), &mut live_objs, &mut live_lists, &mut work);
    }
    // 3. Sleeping tasks
    if let Ok(pending) = cx.vm.pending.try_borrow() {
        for task in pending.iter() {
            for cont in &task.frames {
                let f = &cont.f;
                for v in f.locals.iter().chain(f.args.iter()).chain(cont.stack.iter()).copied().chain([f.src, f.usr, f.dot]) {
                    push_val(v, &mut live_objs, &mut live_lists, &mut work);
                }
            }
        }
    }
    // 4. tag_index & lighting sources
    for ids in cx.frame.world.tag_index.borrow().values() {
        for &id in ids {
            push_val(Val::object(id), &mut live_objs, &mut live_lists, &mut work);
        }
    }
    for id in lighting::handover_source_ids(cx.vm) {
        push_val(Val::object(id), &mut live_objs, &mut live_lists, &mut work);
    }

    let contents = cx.frame.world.contents.borrow();
    let apps = cx.vm.appearances.borrow();
    let mut seen_apps: HashSet<u32> = HashSet::new();
    let mut fields = Vec::new();
    while let Some(node) = work.pop() {
        match node {
            Node::Obj(id) => {
                for &child in contents.get(id) {
                    push_val(Val::object(child), &mut live_objs, &mut live_lists, &mut work);
                }
                heap.own_fields(id, &mut fields);
                for &(_, v) in &fields {
                    if v.tag == APPEARANCE && seen_apps.insert(v.data) {
                        if let Some(entry) = apps.entries.get(v.data as usize) {
                            for (_, av) in entry.entries() {
                                push_val(av, &mut live_objs, &mut live_lists, &mut work);
                            }
                        }
                    } else {
                        push_val(v, &mut live_objs, &mut live_lists, &mut work);
                    }
                }
            }
            Node::List(l) => {
                lists.with_positions(l, |items| {
                    for &v in items {
                        push_val(v, &mut live_objs, &mut live_lists, &mut work);
                    }
                });
                lists.for_each_assoc(l, |k, v| {
                    push_val(k, &mut live_objs, &mut live_lists, &mut work);
                    push_val(v, &mut live_objs, &mut live_lists, &mut work);
                });
            }
            Node::Res(_) => {}
        }
    }
    (live_objs, live_lists)
}

fn stable_key(k: Val) -> bool {
    matches!(k.tag, NUM | 0x06 | 0x0d | 0x27 | 0x08..=0x0b | 0x20 | 0x26)
}

/// How to reach every outside object/list from a global, anchor, or border/noop turf.
/// Priority order: (1) anchors & globals via fields/keys, (2) border/noop relative tiles,
/// (3) positional list indices (lowest priority, marked `i: true`).
fn reach(
    cx: &BridgeCx,
    area: &super::Area,
    origin: (i64, i64, i64),
    border_radius: i64,
    owned: &HashSet<u32>,
    owned_lists: &HashSet<u32>,
    anchors: &[(String, Val)],
) -> HashMap<Node, (Option<Node>, Step)> {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let gc_destroyed_ids: HashSet<u32> = cx.vm.string_ids("gc_destroyed").into_iter().collect();
    let is_qdeleted = |id: u32| -> bool {
        gc_destroyed_ids
            .iter()
            .any(|&fid| heap.own(id, fid).is_some_and(|v| v.tag != 0))
    };
    let node_of = |v: Val| match v.tag {
        OBJ if !is_tile(v.data)
            && !owned.contains(&v.data)
            && heap.class_of(v.data).is_some()
            && !is_qdeleted(v.data) =>
        {
            Some(Node::Obj(v.data))
        }
        LIST if v.data != NONE && !owned_lists.contains(&v.data) && lists.is_live(v.data) => {
            Some(Node::List(v.data))
        }
        _ => None,
    };
    let mut from: HashMap<Node, (Option<Node>, Step)> = HashMap::new();
    let mut sure: VecDeque<Node> = VecDeque::new();
    let mut tiles_q: VecDeque<(Node, Step)> = VecDeque::new();
    let mut by_position: VecDeque<(Node, u32, Node)> = VecDeque::new();

    for (i, (_, v)) in anchors.iter().enumerate() {
        if let Some(n) = node_of(*v)
            && !from.contains_key(&n)
        {
            from.insert(n, (None, Step::Anchor(i as u32)));
            sure.push_back(n);
        }
    }
    {
        let globals = cx.frame.world.globals.borrow();
        // Seed SS* subsystems first (excluding SSgarbage) so canonical subsystem tables
        // (e.g. SSeconomy.departmental_accounts) always win over arbitrary global lists.
        for pass in 0..2 {
            for &(name, slot, _) in &cx.frame.world.global_vars.entries {
                let gstr = cx.vm.string_of(name);
                if gstr == "SSgarbage" {
                    continue;
                }
                let is_ss = gstr.starts_with("SS");
                if (pass == 0) != is_ss {
                    continue;
                }
                if let Some(n) = globals.get(slot).copied().and_then(node_of)
                    && !from.contains_key(&n)
                {
                    from.insert(n, (None, Step::Global(name, slot)));
                    sure.push_back(n);
                }
            }
        }
    }
    // Queue unowned border & noop turfs within border_radius (tried after globals, before indices).
    let (w, h, d) = cx.frame.world.grid.borrow().dimensions;
    let mut queued_tiles: HashSet<u32> = HashSet::new();
    for rect in &area.0 {
        let x0 = (i64::from(rect.x0) - border_radius).max(1);
        let x1 = (i64::from(rect.x1) + border_radius).min(i64::from(w));
        let y0 = (i64::from(rect.y0) - border_radius).max(1);
        let y1 = (i64::from(rect.y1) + border_radius).min(i64::from(h));
        let z0 = (i64::from(rect.z) - 1).max(1);
        let z1 = (i64::from(rect.z) + 1).min(i64::from(d));
        for z in z0..=z1 {
            for y in y0..=y1 {
                for x in x0..=x1 {
                    if let Some(id) = cx.vm.turf_at(x as i32, y as i32, z as i32)
                        && !owned.contains(&id)
                        && queued_tiles.insert(id)
                    {
                        tiles_q.push_back((
                            Node::Obj(id),
                            Step::Tile(x - origin.0, y - origin.1, z - origin.2),
                        ));
                    }
                }
            }
        }
    }

    let listen_deprio: HashSet<u32> = cx
        .vm
        .string_ids("_listen_lookup")
        .into_iter()
        .chain(cx.vm.string_ids("_signal_procs"))
        .chain(cx.vm.string_ids("_datum_components"))
        .chain(cx.vm.string_ids("vis_contents"))
        .chain(cx.vm.string_ids("vis_locs"))
        .collect();
    let mut sig_q: VecDeque<(Node, u32, Node)> = VecDeque::new();
    let mut fields = Vec::new();
    let mut refs: Vec<(usize, Val)> = Vec::new();
    loop {
        while let Some(n) = sure.pop_front() {
            match n {
                Node::Obj(id) => {
                    heap.own_fields(id, &mut fields);
                    for &(field, v) in &fields {
                        if let Some(c) = node_of(v)
                            && !from.contains_key(&c)
                        {
                            if listen_deprio.contains(&field) {
                                sig_q.push_back((n, field, c));
                            } else {
                                from.insert(c, (Some(n), Step::Field(field)));
                                sure.push_back(c);
                            }
                        }
                    }
                }
                Node::List(l) => {
                    lists.for_each_assoc(l, |k, v| {
                        if stable_key(k)
                            && let Some(c) = node_of(v)
                            && !from.contains_key(&c)
                        {
                            from.insert(c, (Some(n), Step::Key(k)));
                            sure.push_back(c);
                        }
                    });
                    refs.clear();
                    lists.with_positions(l, |items| {
                        for (i, &item) in items.iter().enumerate() {
                            if matches!(item.tag, OBJ | LIST) {
                                refs.push((i, item));
                            }
                        }
                    });
                    for &(i, item) in &refs {
                        if let Some(c) = node_of(item)
                            && !from.contains_key(&c)
                        {
                            by_position.push_back((n, i as u32, c));
                        }
                    }
                }
                Node::Res(_) => {}
            }
        }
        // Drain one queued border/noop tile before falling back to positional indices.
        let mut more = false;
        while let Some((tnode, tstep)) = tiles_q.pop_front() {
            if !from.contains_key(&tnode) {
                from.insert(tnode, (None, tstep));
                sure.push_back(tnode);
                more = true;
                break;
            }
        }
        if more {
            continue;
        }
        while let Some((parent, index, child)) = by_position.pop_front() {
            if !from.contains_key(&child) {
                from.insert(child, (Some(parent), Step::Index(index)));
                sure.push_back(child);
                more = true;
                break;
            }
        }
        if more {
            continue;
        }
        while let Some((parent, field, child)) = sig_q.pop_front() {
            if !from.contains_key(&child) {
                from.insert(child, (Some(parent), Step::Field(field)));
                sure.push_back(child);
                more = true;
                break;
            }
        }
        if !more {
            return from;
        }
    }
}

/// Encode a pure-constant `/image` or `/mutable_appearance` (no references to atoms/datums)
/// as `["MA", class, [[field, val], ...]]` so static image caches (`atvcover`, `lighttile_designs`)
/// materialize identically in a cold live world.
fn encode_pure_image(cap: &mut Cap, oid: u32, depth: u8, budget: &mut usize) -> Option<Value> {
    if depth == 0 || *budget == 0 || is_tile(oid) || cap.obj_ix.contains_key(&oid) {
        return None;
    }
    let cx = cap.cx;
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let class = heap.class_of(oid)?;
    if heap.kind_of(oid) != 0x0d && !cx.vm.is_image_family(class) {
        return None;
    }
    let skip: HashSet<u32> = [
        "type", "vars", "_listen_lookup", "_signal_procs", "datum_flags", "gc_destroyed",
        "tag", "parent_type", "locs", "verbs",
    ]
    .iter()
    .flat_map(|name| cx.vm.string_ids(name))
    .collect();
    let mut scratch = Vec::new();
    heap.own_fields(oid, &mut scratch);
    if scratch.len() > *budget {
        return None;
    }
    *budget -= scratch.len();
    let mut cfg = Vec::with_capacity(scratch.len());
    for (fid, v) in scratch {
        if skip.contains(&fid) {
            continue;
        }
        let enc = match v.tag {
            0 | NUM | 0x06 | 0x0d | 0x27 | 0x08..=0x0b | 0x0c | 0x20 | 0x24 | 0x26 | 0x3b | 0x3e
            | 0x3f | 0x59 | APPEARANCE | VEC_TAG | PIXLOC_TAG => cap.value(v),
            LIST if v.data != NONE && lists.is_live(v.data) => {
                let pl = encode_pure_list(cap, v.data, depth - 1, budget)?;
                json!(["PL", pl])
            }
            OBJ => encode_pure_image(cap, v.data, depth - 1, budget)?,
            _ => return None,
        };
        cfg.push(json!([cap.field(fid), enc]));
    }
    cap.used_classes.insert(class);
    Some(json!(["MA", class, cfg]))
}

/// Check if a list value is composed solely of pure constants (or pure images/lists)
/// so a cold `var/static/list` global slot can be safely materialized if null in the live world.
fn encode_pure_list(cap: &mut Cap, l: u32, depth: u8, budget: &mut usize) -> Option<Value> {
    if depth == 0 || *budget == 0 {
        return None;
    }
    let lists = cap.cx.frame.lists();
    if !lists.is_live(l) {
        return None;
    }
    let items_raw = lists.with_positions(l, <[Val]>::to_vec);
    let pairs_raw = lists.values_of(l);
    if items_raw.len() + pairs_raw.len() > *budget {
        return None;
    }
    *budget -= items_raw.len() + pairs_raw.len();
    let enc_val = |v: Val, cap: &mut Cap, budget: &mut usize| -> Option<Value> {
        match v.tag {
            0 | NUM | 0x06 | 0x0d | 0x27 | 0x08..=0x0b | 0x0c | 0x20 | 0x24 | 0x26 | 0x3b | 0x3e
            | 0x3f | 0x59 => Some(cap.value(v)),
            LIST if v.data != NONE => encode_pure_list(cap, v.data, depth - 1, budget).map(|sub| json!(["PL", sub])),
            OBJ if !is_tile(v.data) => encode_pure_image(cap, v.data, depth - 1, budget),
            _ => None,
        }
    };
    let mut items = Vec::with_capacity(items_raw.len());
    for v in items_raw {
        items.push(enc_val(v, cap, budget)?);
    }
    let mut pairs = Vec::with_capacity(pairs_raw.len());
    for (k, v) in pairs_raw {
        pairs.push(json!([enc_val(k, cap, budget)?, enc_val(v, cap, budget)?]));
    }
    Some(json!([u8::from(lists.is_alist(l)), items, pairs]))
}

/// Find the nearest owning object class, field name, or global name for a node in `from`.
fn holder_meta(
    cx: &BridgeCx,
    from: &HashMap<Node, (Option<Node>, Step)>,
    node: Node,
) -> (Option<u32>, Option<String>, Option<String>) {
    let heap = cx.frame.heap();
    let mut cur = Some(node);
    let mut field_name: Option<String> = None;
    let mut global_name: Option<String> = None;
    while let Some(n) = cur {
        let Some(&(parent, step)) = from.get(&n) else { break };
        match step {
            Step::Field(fid) => {
                if field_name.is_none() {
                    field_name = Some(cx.vm.string_of(fid));
                }
                if let Some(Node::Obj(oid)) = parent {
                    return (heap.class_of(oid), field_name, global_name);
                }
            }
            Step::Global(name, _) => {
                global_name = Some(cx.vm.string_of(name));
                return (None, field_name, global_name);
            }
            Step::Tile(_, _, _) => {
                if let Node::Obj(oid) = n {
                    return (heap.class_of(oid), field_name, global_name);
                }
            }
            Step::Anchor(_) => {
                if let Node::Obj(oid) = n {
                    return (heap.class_of(oid), field_name, global_name);
                }
            }
            _ => {}
        }
        cur = parent;
    }
    (None, field_name, global_name)
}

/// Build an optional create-or-alias (`coa`) descriptor for an outside singleton or static global.
fn build_coa(
    cap: &mut Cap,
    from: &HashMap<Node, (Option<Node>, Step)>,
    n: Node,
    steps: &[Value],
) -> Option<Value> {
    let cx = cap.cx;
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let s0 = steps.first()?.as_array()?;
    let k0 = s0.first()?.as_str()?;
    if k0 != "g" {
        return None;
    }
    let gname = s0.get(1)?.as_str()?;
    let gslot = s0.get(2)?.as_u64()? as usize;

    // 0. Lazy DM-constructed global singleton tables (orion_events, standard_outfit_options, RPD recipes).
    if gname == "orion_events" && (steps.len() == 1 || steps.len() == 2) {
        return Some(json!({"kind": "orion_events"}));
    }
    if gname == "standard_outfit_options" && (steps.len() == 1 || steps.len() == 2) {
        return Some(json!({"kind": "chameleon_outfits"}));
    }
    if matches!(gname, "first_atmos" | "first_disposal" | "first_transit") && steps.len() == 1 {
        return Some(json!({"kind": "rpd_pipe_recipes"}));
    }

    // 1. Direct static global pure-constant list or image (e.g. proc-local var/static/list/..., atvcover)
    if steps.len() == 1 {
        match n {
            Node::List(l) => {
                let mut budget = 512;
                if let Some(encoded) = encode_pure_list(cap, l, 6, &mut budget) {
                    return Some(json!({"kind": "static_global", "slot": gslot, "name": gname, "val": ["PL", encoded]}));
                }
            }
            Node::Obj(oid) => {
                let mut budget = 128;
                if let Some(encoded) = encode_pure_image(cap, oid, 4, &mut budget) {
                    return Some(json!({"kind": "static_global", "slot": gslot, "name": gname, "val": encoded}));
                }
            }
            Node::Res(_) => {}
        }
        return None;
    }

    let step_tag = |idx: usize| steps.get(idx)?.as_array()?.first()?.as_str();
    let step_field_name = |idx: usize| -> Option<String> {
        let a = steps.get(idx)?.as_array()?;
        if a.first()?.as_str()? != "f" {
            return None;
        }
        match a.get(1)? {
            Value::Number(id) => Some(cx.vm.string_of(id.as_u64()? as u32)),
            Value::String(s) => Some(s.clone()),
            _ => None,
        }
    };

    // 2. g:SSdcs / f:elements_by_type / k:<key> -> /datum/element
    if gname == "SSdcs"
        && steps.len() == 3
        && step_field_name(1).as_deref() == Some("elements_by_type")
        && step_tag(2) == Some("k")
        && let Node::Obj(eid) = n
        && let Some(class) = heap.class_of(eid)
    {
        let key_val = steps[2].as_array()?.get(1)?.clone();
        // Capture scalar/constant config fields (excluding signals, flags, type, vars, and tracking lists).
        let skip_elem: HashSet<u32> = [
            "type", "vars", "_listen_lookup", "_signal_procs", "datum_flags", "gc_destroyed",
            "tag", "parent_type", "element_flags", "argument_hash_start_idx", "argument_hash_end_idx",
        ]
        .iter()
        .flat_map(|name| cx.vm.string_ids(name))
        .collect();
        let mut scratch = Vec::new();
        heap.own_fields(eid, &mut scratch);
        let mut cfg = Vec::new();
        for (fid, v) in scratch {
            if skip_elem.contains(&fid) {
                continue;
            }
            // Skip tracking lists that hold objects (those are populated by in_lists).
            if v.tag == LIST && v.data != NONE && lists.is_live(v.data) {
                let has_obj = lists.with_positions(v.data, |items| items.iter().any(|x| x.tag == OBJ))
                    || lists.values_of(v.data).into_iter().any(|(k, x)| k.tag == OBJ || x.tag == OBJ);
                if has_obj {
                    continue;
                }
                if cap.from_known.contains(&Node::List(v.data)) {
                    cfg.push(json!([cap.field(fid), ["x", cap.ext(Node::List(v.data))]]));
                } else {
                    let mut budget = 256;
                    if let Some(pl) = encode_pure_list(cap, v.data, 4, &mut budget) {
                        cfg.push(json!([cap.field(fid), ["PL", pl]]));
                    }
                }
                continue;
            }
            if v.tag == OBJ
                && (heap.kind_of(v.data) == 0x0d
                    || heap.class_of(v.data).is_some_and(|c| cx.vm.is_image_family(c)))
            {
                // Mutable appearance / image config field on an element (e.g. /datum/element/decal.pic).
                if let Some(mclass) = heap.class_of(v.data) {
                    let mut mscratch = Vec::new();
                    heap.own_fields(v.data, &mut mscratch);
                    let mut mcfg = Vec::new();
                    for (mfid, mv) in mscratch {
                        if skip_elem.contains(&mfid) {
                            continue;
                        }
                        if mv.tag == LIST && mv.data != NONE && lists.is_live(mv.data) {
                            if cap.from_known.contains(&Node::List(mv.data)) {
                                // Share the exact ext list (e.g. decal.pic.color referenced in decal's key).
                                mcfg.push(json!([cap.field(mfid), ["x", cap.ext(Node::List(mv.data))]]));
                            } else {
                                let mut budget = 128;
                                if let Some(pl) = encode_pure_list(cap, mv.data, 4, &mut budget) {
                                    mcfg.push(json!([cap.field(mfid), ["PL", pl]]));
                                }
                            }
                        } else if mv.tag != OBJ {
                            mcfg.push(json!([cap.field(mfid), cap.value(mv)]));
                        }
                    }
                    cap.used_classes.insert(mclass);
                    cfg.push(json!([cap.field(fid), ["MA", mclass, mcfg]]));
                }
                continue;
            }
            if v.tag != OBJ {
                cfg.push(json!([cap.field(fid), cap.value(v)]));
            }
        }
        cap.used_classes.insert(class);
        return Some(json!({
            "kind": "element",
            "class": class,
            "class_name": class_name(cx, class),
            "key": key_val,
            "fields": cfg,
        }));
    }

    // 3. g:areas_by_type / k:<type> -> singleton /area
    if gname == "areas_by_type"
        && steps.len() == 2
        && step_tag(1) == Some("k")
        && let Node::Obj(aid) = n
        && let Some(class) = heap.class_of(aid)
    {
        cap.used_classes.insert(class);
        return Some(json!({
            "kind": "area_singleton",
            "class": class,
            "class_name": class_name(cx, class),
        }));
    }

    // 4. g:SSmaterials / f:materials / k:<typepath> -> non-bespoke /datum/material
    if gname == "SSmaterials"
        && steps.len() == 3
        && step_field_name(1).as_deref() == Some("materials")
        && step_tag(2) == Some("k")
        && let Node::Obj(mid) = n
        && let Some(class) = heap.class_of(mid)
    {
        let key_val = steps[2].as_array()?.get(1)?;
        if key_val.as_array().and_then(|a| a.first()).and_then(Value::as_str) == Some("k")
            && key_val.as_array().and_then(|a| a.get(1)).and_then(Value::as_u64) == Some(0x20)
        {
            cap.used_classes.insert(class);
            return Some(json!({
                "kind": "material_type",
                "class": class,
                "class_name": class_name(cx, class),
            }));
        }
    }

    // 4b. g:SSmaterials / f:material_combos / k:<combo_key> -> cached material combination list
    if gname == "SSmaterials"
        && steps.len() == 3
        && step_field_name(1).as_deref() == Some("material_combos")
        && step_tag(2) == Some("k")
        && let Node::List(lid) = n
    {
        let id_fid = cx.vm.string_ids("id").first().copied();
        let mut entries = Vec::new();
        let mut ok = true;
        for (mk, mv) in lists.values_of(lid) {
            if mk.tag != OBJ || mv.tag != NUM {
                ok = false;
                break;
            }
            let Some(mclass) = heap.class_of(mk.data) else {
                ok = false;
                break;
            };
            let mat_id = id_fid
                .and_then(|fid| heap.get(mk.data, fid))
                .filter(|v| v.tag == 0x06)
                .map(|v| cx.vm.string_of(v.data));
            entries.push(json!([class_name(cx, mclass), mat_id, f64::from(mv.as_f32())]));
        }
        if ok && !entries.is_empty() {
            let key_val = steps[2].as_array()?.get(1)?;
            let key_str = match key_val.as_array() {
                Some(a) if a.first().and_then(Value::as_str) == Some("k") => {
                    a.get(2).and_then(Value::as_u64).map(|id| cx.vm.string_of(id as u32))
                }
                Some(a) if a.first().and_then(Value::as_str) == Some("s") => {
                    a.get(2).and_then(Value::as_u64).and_then(|i| cap.strings.get(i as usize).cloned())
                }
                _ => None,
            }
            .unwrap_or_else(|| format!("combo_{lid}"));
            return Some(json!({
                "kind": "material_combo",
                "key": key_str,
                "entries": entries,
            }));
        }
    }

    // 4c. g:affixListing / i:<idx> -> /datum/component/fantasy lazy affix singletons
    if gname == "affixListing" && steps.len() == 2 && step_tag(1) == Some("i") {
        return Some(json!({"kind": "fantasy_affixes"}));
    }

    // 5. g:shared_particles / k:<key_str> / i:0 / i:<pool_idx> -> /obj/effect/abstract/shared_particle_holder
    if gname == "shared_particles" && step_tag(1) == Some("k") {
        let key_val = steps[1].as_array()?.get(1)?;
        let key_str = match key_val.as_array() {
            Some(a) if a.first().and_then(Value::as_str) == Some("k") => {
                a.get(2).and_then(Value::as_u64).map(|id| cx.vm.string_of(id as u32))
            }
            Some(a) if a.first().and_then(Value::as_str) == Some("s") => {
                a.get(2).and_then(Value::as_u64).and_then(|i| cap.strings.get(i as usize).cloned())
            }
            _ => None,
        };
        if let Some(key_str) = key_str {
            if steps.len() == 4
                && step_tag(2) == Some("i")
                && steps[2].as_array().and_then(|x| x.get(1)).and_then(Value::as_u64) == Some(0)
                && step_tag(3) == Some("i")
                && let Some(pool_idx) = steps[3].as_array().and_then(|x| x.get(1)).and_then(Value::as_u64)
                && let Node::Obj(hid) = n
            {
                let particles_val = cx.vm.string_ids("particles").into_iter().find_map(|fid| heap.own(hid, fid));
                let pflags = cx
                    .vm
                    .string_ids("particle_flags")
                    .into_iter()
                    .find_map(|fid| heap.own(hid, fid))
                    .map_or(0, |v| v.as_f32() as i64);
                let ptype = particles_val
                    .filter(|v| v.tag == OBJ)
                    .and_then(|v| heap.class_of(v.data))
                    .map(|c| class_name(cx, c))
                    .unwrap_or_else(|| key_str.clone());
                return Some(json!({
                    "kind": "shared_particle",
                    "key": key_str,
                    "particle_type": ptype,
                    "particle_flags": pflags,
                    "pool_idx": pool_idx,
                    "is_holder": true,
                }));
            }
        }
    }

    // 6. g:SSspatial_grid / f:spatial_grid_categories / k:<key> -> empty list
    if gname == "SSspatial_grid"
        && steps.len() == 3
        && step_field_name(1).as_deref() == Some("spatial_grid_categories")
        && step_tag(2) == Some("k")
        && matches!(n, Node::List(_))
    {
        return Some(json!({
            "kind": "cache_list",
            "table": "spatial_grid_categories",
            "key": steps[2].as_array()?.get(1)?,
        }));
    }

    // 7. Pure-value interning global caches (string_lists, bitflag_lists, string_assoc_lists,
    // cached_storage_typecaches, typelists, wire_color_directory).
    if matches!(
        gname,
        "string_lists"
            | "bitflag_lists"
            | "string_assoc_lists"
            | "cached_storage_typecaches"
            | "typelists"
            | "wire_color_directory"
    ) && steps.len() >= 2
        && step_tag(steps.len() - 1) == Some("k")
        && let Node::List(lid) = n
    {
        let mut budget = 8192;
        if let Some(encoded) = encode_pure_list(cap, lid, 5, &mut budget) {
            return Some(json!({
                "kind": "cache_list",
                "table": gname,
                "key": steps[steps.len() - 1].as_array()?.get(1)?,
                "val": encoded,
            }));
        }
    }

    // 8. GLOB.human_npc_singletons / k:<type> -> per-type singleton datum
    if gname == "human_npc_singletons"
        && steps.len() == 2
        && step_tag(1) == Some("k")
        && let Node::Obj(hid) = n
        && let Some(class) = heap.class_of(hid)
    {
        cap.used_classes.insert(class);
        return Some(json!({
            "kind": "human_npc_singleton",
            "class": class,
            "class_name": class_name(cx, class),
        }));
    }

    // 8b. g:SSradio / f:frequencies / k:<freq> -> lazy /datum/radio_frequency singleton
    if gname == "SSradio"
        && steps.len() == 3
        && step_field_name(1).as_deref() == Some("frequencies")
        && step_tag(2) == Some("k")
        && matches!(n, Node::Obj(_))
    {
        let key_val = steps[2].as_array()?.get(1)?;
        let freq_str = match key_val.as_array() {
            Some(a) if a.first().and_then(Value::as_str) == Some("k") => {
                a.get(2).and_then(Value::as_u64).map(|id| cx.vm.string_of(id as u32))
            }
            Some(a) if a.first().and_then(Value::as_str) == Some("s") => {
                a.get(2).and_then(Value::as_u64).and_then(|i| cap.strings.get(i as usize).cloned())
            }
            Some(a) if a.first().and_then(Value::as_str) == Some("n") => {
                a.get(1).and_then(Value::as_f64).map(|f| format!("{f}"))
            }
            _ => None,
        };
        if let Some(freq_str) = freq_str {
            return Some(json!({"kind": "radio_frequency", "freq": freq_str}));
        }
    }

    // 8c. g:SSdcs / f:elements_by_type / k:<ekey> / f:generated_visual_overlays / k:<okey>
    // -> cached /atom/movable/immerse_overlay flyweight on /datum/element/immerse
    if gname == "SSdcs"
        && steps.len() == 5
        && step_field_name(1).as_deref() == Some("elements_by_type")
        && step_tag(2) == Some("k")
        && step_field_name(3).as_deref() == Some("generated_visual_overlays")
        && step_tag(4) == Some("k")
        && matches!(n, Node::Obj(_))
    {
        let okey_val = steps[4].as_array()?.get(1)?;
        let okey_str = match okey_val.as_array() {
            Some(a) if a.first().and_then(Value::as_str) == Some("k") => {
                a.get(2).and_then(Value::as_u64).map(|id| cx.vm.string_of(id as u32))
            }
            Some(a) if a.first().and_then(Value::as_str) == Some("s") => {
                a.get(2).and_then(Value::as_u64).and_then(|i| cap.strings.get(i as usize).cloned())
            }
            _ => None,
        };
        if let Some(okey_str) = okey_str
            && let Some((Some(list_node), _)) = from.get(&n)
            && let Some((Some(elem_node), _)) = from.get(list_node)
            && matches!(elem_node, Node::Obj(_))
        {
            let elem_ext = cap.ext(*elem_node);
            return Some(json!({
                "kind": "immerse_overlay",
                "element_ext": elem_ext,
                "overlay_key": okey_str,
            }));
        }
    }

    // 9. Pure-value list inside an element (e.g. /datum/element/decal.pic.color referenced by key).
    if gname == "SSdcs"
        && steps.len() >= 4
        && step_field_name(1).as_deref() == Some("elements_by_type")
        && let Node::List(lid) = n
    {
        let mut budget = 256;
        if let Some(encoded) = encode_pure_list(cap, lid, 4, &mut budget) {
            return Some(json!({
                "kind": "pure_list",
                "val": encoded,
            }));
        }
    }

    None
}

fn name_rows(
    cap: &mut Cap,
    from: &HashMap<Node, (Option<Node>, Step)>,
    anchors: &[(String, Val)],
    wanted: &[Node],
) -> (Vec<Value>, u64, u64, u64) {
    let cx = cap.cx;
    let heap = cx.frame.heap();
    let (mut found, mut by_index, mut lost) = (0u64, 0u64, 0u64);
    let mut out = Vec::with_capacity(wanted.len());
    for &n in wanted {
        let class = match n {
            Node::Obj(id) => json!(heap.class_of(id)),
            Node::List(_) | Node::Res(_) => Value::Null,
        };
        let icon = matches!(n, Node::Res(_));
        if !from.contains_key(&n) {
            lost += 1;
            match n {
                Node::Obj(id) => {
                    let what = class_name(cx, heap.class_of(id).unwrap_or(NONE));
                    cap.miss(&format!("no path from a global to {what}"));
                }
                Node::Res(_) => cap.miss("icon file made at run time, in no cache a global leads to"),
                Node::List(_) => {}
            }
            out.push(json!({"c": class, "p": Value::Null, "icon": icon}));
            continue;
        }
        let mut steps = Vec::new();
        let mut at = Some(n);
        let mut positional = false;
        while let Some(node) = at {
            let (parent, step) = from[&node];
            steps.push(match step {
                Step::Global(name, slot) => json!(["g", cx.vm.string_of(name), slot]),
                Step::Anchor(i) => json!(["n", anchors[i as usize].0]),
                Step::Tile(dx, dy, dz) => json!(["t", dx, dy, dz]),
                Step::Field(field) => json!(["f", cap.field(field)]),
                Step::Index(i) => {
                    positional = true;
                    json!(["i", i])
                }
                Step::Key(k) => json!(["k", cap.value(k)]),
            });
            at = parent;
        }
        steps.reverse();
        let (hc, hf, hg) = holder_meta(cx, from, n);
        if let Some(c) = hc {
            cap.used_classes.insert(c);
        }
        let coa = build_coa(cap, from, n, &steps);
        found += 1;
        by_index += u64::from(positional);
        let mut row = Map::new();
        row.insert("c".into(), class);
        row.insert("p".into(), Value::Array(steps));
        row.insert("i".into(), json!(positional));
        if icon {
            row.insert("icon".into(), json!(true));
        }
        if let Some(c) = hc {
            row.insert("hc".into(), json!(c));
        }
        if let Some(f) = hf {
            row.insert("hf".into(), json!(f));
        }
        if let Some(g) = hg {
            row.insert("hg".into(), json!(g));
        }
        if let Some(c) = coa {
            row.insert("coa".into(), c);
        }
        out.push(Value::Object(row));
    }
    (out, found, by_index, lost)
}

/// `rd_ho_capture(spec)`: captures a built ruin into a portable JSON file.
pub(crate) fn capture(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let (area, spec) = super::area_of(cx, args[0])?;
    let marks: Marks = cx.vm.engine.handover.marks.get().ok_or("rd_ho_mark has not been called")?;
    let text = |name: &str| {
        spec.iter()
            .find(|(k, _)| k == name)
            .filter(|(_, v)| v.tag == 0x06)
            .map(|(_, v)| cx.vm.string_of(v.data))
    };
    let file = text("file");
    let pool_key = text("pool_key");
    if file.is_none() && pool_key.is_none() {
        return Err("spec needs file or pool_key".into());
    }
    let build_ms = spec
        .iter()
        .find(|(k, _)| k == "build_ms")
        .filter(|(_, v)| v.tag == NUM)
        .map_or(0.0, |(_, v)| f64::from(v.as_f32()));
    let label = text("label").unwrap_or_else(|| pool_key.clone().unwrap_or_default());
    let time = spec.iter().find(|(k, _)| k == "time").map_or(0.0, |(_, v)| f64::from(v.as_f32()));
    let border_radius = spec
        .iter()
        .find(|(k, _)| k == "border_radius")
        .map_or(3i64, |(_, v)| (v.as_f32() as i64).clamp(0, 12));
    let exclude_singletons = spec
        .iter()
        .find(|(k, _)| k == "exclude_singletons")
        .is_some_and(|(_, v)| v.truthy());
    let ground_area_name = text("ground_area").unwrap_or_else(|| "ground_area".to_string());
    let anchors: Vec<(String, Val)> = match spec.iter().find(|(k, _)| k == "anchors") {
        Some((_, v)) => api::assoc_items(cx, *v)?
            .into_iter()
            .filter(|(k, _)| k.tag == 0x06)
            .map(|(k, v)| (cx.vm.string_of(k.data), v))
            .collect(),
        None => Vec::new(),
    };
    let ground_area_val = anchors
        .iter()
        .find(|(k, _)| k == &ground_area_name)
        .map(|(_, v)| *v);

    // Optional noop_turfs mask: list of list(dx, dy) or list(plane, dx, dy) (0-based offsets).
    let mut noop_turfs: HashSet<u32> = HashSet::new();
    let mut noop_coords: Vec<(usize, u16, u16, u32)> = Vec::new();
    if let Some((_, nv)) = spec.iter().find(|(k, _)| k == "noop_turfs") {
        for item in api::list_items(cx, *nv)? {
            let nums: Vec<i64> = api::list_items(cx, item)?
                .into_iter()
                .map(|v| if v.tag == NUM { v.as_f32() as i64 } else { -1 })
                .collect();
            let (plane, dx, dy) = match nums[..] {
                [dx, dy] => (0usize, dx, dy),
                [p, dx, dy] => (p as usize, dx, dy),
                _ => return Err("noop_turfs entry must be list(dx, dy) or list(plane, dx, dy)".into()),
            };
            if let Some(rect) = area.0.get(plane)
                && dx >= 0
                && dy >= 0
            {
                let tx = i32::from(rect.x0) + dx as i32;
                let ty = i32::from(rect.y0) + dy as i32;
                if let Some(tid) = cx.vm.turf_at(tx, ty, i32::from(rect.z)) {
                    if noop_turfs.insert(tid) {
                        noop_coords.push((plane, dx as u16, dy as u16, tid));
                    }
                }
            }
        }
    }

    let (singleton_objs, singleton_lists) = if exclude_singletons {
        collect_singletons(cx)
    } else {
        (HashSet::new(), HashSet::new())
    };
    let no_follow = text_list(cx, &spec, "no_follow");
    let strip_fields: Vec<(String, String)> = text_list(cx, &spec, "strip_fields")
        .into_iter()
        .filter_map(|s| {
            let (c, f) = s.split_once('.')?;
            Some((c.to_owned(), f.to_owned()))
        })
        .collect();
    let mut w = walk_with_options(
        cx,
        &area,
        marks,
        &WalkOptions {
            no_follow: &no_follow,
            strip_fields: &strip_fields,
            noop_turfs: &noop_turfs,
            singleton_objs: &singleton_objs,
            singleton_lists: &singleton_lists,
        },
    );
    let walked = ms(started);
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let first = &area.0[0];
    let origin = (i64::from(first.x0), i64::from(first.y0), i64::from(first.z));

    let no_follow_ids: HashSet<u32> = no_follow.iter().flat_map(|n| cx.vm.string_ids(n)).collect();
    let from = reach(cx, &area, origin, border_radius, &w.owned, &w.owned_lists, &anchors);
    let (mut taken_objects, mut taken_lists) = (0u64, 0u64);
    {
        let mut frontier: Vec<Node> = w
            .order
            .iter()
            .map(|&id| Node::Obj(id))
            .chain(w.list_order.iter().map(|&l| Node::List(l)))
            .collect();
        let mut fields = Vec::new();
        let mut values: Vec<Val> = Vec::new();
        while let Some(n) = frontier.pop() {
            values.clear();
            match n {
                Node::Obj(id) => {
                    heap.own_fields(id, &mut fields);
                    let atom = w.rect_level.contains(&id);
                    let cname_opt = (!strip_fields.is_empty())
                        .then(|| heap.class_of(id).map(|c| class_name(cx, c)))
                        .flatten();
                    for &(fid, v) in &fields {
                        if !atom && no_follow_ids.contains(&fid) {
                            continue;
                        }
                        if let Some(cname) = cname_opt.as_deref() {
                            let fname = cx.vm.string_of(fid);
                            if strip_fields
                                .iter()
                                .any(|(sc, sf)| sf == &fname && super::rules::class_matches(cname, sc))
                            {
                                continue;
                            }
                        }
                        values.push(v);
                    }
                }
                Node::List(l) => {
                    lists.with_positions(l, |items| {
                        values.extend(items.iter().copied().filter(|v| matches!(v.tag, OBJ | LIST)));
                    });
                    for (k, v) in lists.values_of(l) {
                        values.push(k);
                        values.push(v);
                    }
                }
                Node::Res(_) => {}
            }
            for &v in &values {
                match v.tag {
                    OBJ if !is_tile(v.data)
                        && !w.owned.contains(&v.data)
                        && !singleton_objs.contains(&v.data)
                        && !from.contains_key(&Node::Obj(v.data))
                        && heap.class_of(v.data).is_some()
                        && !matches!(heap.kind_of(v.data), 0x08..=0x0b) =>
                    {
                        w.owned.insert(v.data);
                        w.order.push(v.data);
                        frontier.push(Node::Obj(v.data));
                        taken_objects += 1;
                    }
                    LIST if v.data != NONE
                        && !w.owned_lists.contains(&v.data)
                        && !singleton_lists.contains(&v.data)
                        && !from.contains_key(&Node::List(v.data))
                        && lists.is_live(v.data) =>
                    {
                        w.owned_lists.insert(v.data);
                        w.list_order.push(v.data);
                        frontier.push(Node::List(v.data));
                        taken_lists += 1;
                    }
                    _ => {}
                }
            }
        }
    }
    let reached = ms(started);

    let area_bounds: Vec<(i64, i64, i64, i64, i64)> = area
        .0
        .iter()
        .map(|r| (i64::from(r.z), i64::from(r.x0), i64::from(r.y0), i64::from(r.x1), i64::from(r.y1)))
        .collect();
    let strip_out_classes = text_list(cx, &spec, "strip_out_classes");
    let mut cap = Cap {
        cx,
        statics: cx.vm.strings.len() as u32,
        origin,
        border_radius,
        area_bounds,
        obj_ix: w.order.iter().enumerate().map(|(i, &id)| (id, i as u32)).collect(),
        list_ix: w.list_order.iter().enumerate().map(|(i, &id)| (id, i as u32)).collect(),
        from_known: from.keys().copied().collect(),
        strings: Vec::new(),
        string_ix: HashMap::new(),
        apps: Vec::new(),
        app_ix: HashMap::new(),
        dyn_res: Vec::new(),
        dyn_res_ix: HashMap::new(),
        icon_pixels: Vec::new(),
        icon_pixels_ix: HashMap::new(),
        gens: Vec::new(),
        gen_ix: HashMap::new(),
        stale_refs: HashMap::new(),
        stale_ref_classes: BTreeMap::new(),
        strip_out_classes,
        stripped_out_by_class: BTreeMap::new(),
        exts: Vec::new(),
        ext_ix: HashMap::new(),
        value_exts: HashSet::new(),
        used_classes: BTreeSet::new(),
        used_fields: BTreeSet::new(),
        unsupported: BTreeMap::new(),
    };

    // Encode owned objects (including runtime-added verbs and filter ownership/detached metadata).
    let type_field = cx.vm.type_field;
    let loc_field = cx.frame.world.loc_id_spatial;
    let verbs_id = cx.vm.special_list_ids()[2];
    let derived: HashSet<u32> = cx
        .vm
        .string_ids("locs")
        .into_iter()
        .chain(cx.vm.string_ids("verbs"))
        .collect();
    let mut objects = Vec::with_capacity(w.order.len());
    let mut scratch = Vec::new();
    let mut field_count = 0u64;
    {
        let builtin = cx.vm.builtin_types.borrow();
        let class_defaults = cx.frame.world.class_defaults.as_slice();
        let class_tags = cx.frame.world.class_tags.as_slice();
        for &id in &w.order {
            let Some(class) = heap.class_of(id) else {
                objects.push(Value::Null);
                continue;
            };
            let place = if is_tile(id) {
                match area.relative(id) {
                    Some((plane, dx, dy)) => json!([plane, dx, dy]),
                    None => {
                        cap.miss("owned turf outside the rects");
                        Value::Null
                    }
                }
            } else {
                Value::Null
            };
            let cname_opt = (!strip_fields.is_empty()).then(|| class_name(cx, class));
            heap.own_fields(id, &mut scratch);
            let mut fields = Vec::with_capacity(scratch.len());
            let mut kind = Value::Null;
            for &(field, v) in &scratch {
                if field == type_field {
                    kind = cap.value(v);
                    continue;
                }
                if derived.contains(&field) {
                    continue;
                }
                if let Some(cname) = cname_opt.as_deref() {
                    let fname = cx.vm.string_of(field);
                    if strip_fields
                        .iter()
                        .any(|(sc, sf)| sf == &fname && super::rules::class_matches(cname, sc))
                    {
                        continue;
                    }
                }
                field_count += 1;
                fields.push(json!([cap.field(field), cap.value(v)]));
            }
            // Runtime-added/modified `verbs` list (captured when object has an own verbs list
            // differing from its class default).
            let mut extra = Map::new();
            if let Some(vlist) = heap.own(id, verbs_id)
                && vlist.tag == LIST
                && vlist.data != NONE
                && lists.is_live(vlist.data)
            {
                let def = crate::class_default_value(class_defaults, class_tags, class, verbs_id);
                let items = lists.with_positions(vlist.data, <[Val]>::to_vec);
                let same_as_default = def.is_some_and(|d| {
                    d == vlist
                        || (d.tag == LIST
                            && d.data != NONE
                            && lists.is_live(d.data)
                            && lists.with_positions(d.data, <[Val]>::to_vec) == items)
                });
                if !same_as_default {
                    let encoded: Vec<Value> = items.into_iter().map(|v| cap.value(v)).collect();
                    extra.insert("verbs".into(), Value::Array(encoded));
                }
            }
            let bpath = builtin.get(&id).map(|b| b.path.clone());
            if bpath.as_deref() == Some(FILTER_PATH) {
                if cx.vm.is_detached_filter(Val::object(id)) {
                    extra.insert("fd".into(), json!(true));
                }
                if let Some(owner) = cx.vm.filter_owner(Val::object(id))
                    && let Some(&oix) = cap.obj_ix.get(&owner)
                {
                    extra.insert("fo".into(), json!(oix));
                }
            }
            let children: Vec<u32> = cx
                .frame
                .world
                .contents
                .borrow()
                .get(id)
                .iter()
                .filter_map(|child| cap.obj_ix.get(child).copied())
                .collect();
            let bits = if is_tile(id) { 0 } else { cx.frame.world.dir_set.bits(id).word() };
            cap.used_classes.insert(class);
            let extra_val = if extra.is_empty() { Value::Null } else { Value::Object(extra) };
            objects.push(json!([class, place, kind, fields, children, bits, bpath, extra_val]));
        }
    }

    // Area overrides on template_noop turfs (when the ruin changed a noop tile's area).
    let mut area_overrides = Vec::new();
    for &(plane, dx, dy, tid) in &noop_coords {
        if let Some(cur_area) = heap.own(tid, loc_field)
            && cur_area.tag == OBJ
            && ground_area_val != Some(cur_area)
        {
            area_overrides.push(json!([plane, dx, dy, cap.value(cur_area)]));
        }
    }

    let mut list_rows = Vec::with_capacity(w.list_order.len());
    for &l in &w.list_order {
        let raw_pairs = lists.values_of(l);
        // Drop 0-amount entries keyed by builder-pre-mark bespoke /datum/material instances
        // (e.g. autolathe material_container.materials initialized from station mobs' blood_meat).
        // Live world's allowed_materials zero-entries are populated on install by DM.
        let mut skip_zero_bespoke: HashSet<u32> = HashSet::new();
        for &(k, v) in &raw_pairs {
            if k.tag == OBJ
                && !w.owned.contains(&k.data)
                && !singleton_objs.contains(&k.data)
                && (v.tag == 0 || (v.tag == NUM && v.as_f32() == 0.0))
                && let Some(c) = heap.class_of(k.data)
                && super::rules::class_matches(&class_name(cx, c), "/datum/material")
            {
                skip_zero_bespoke.insert(k.data);
                *cap.stripped_out_by_class.entry(class_name(cx, c)).or_default() += 1;
            }
        }
        let mut items = Vec::new();
        for v in lists.with_positions(l, <[Val]>::to_vec) {
            if v.tag == OBJ && skip_zero_bespoke.contains(&v.data) {
                continue;
            }
            if cap.is_stripped_out(v) {
                if let Some(c) = heap.class_of(v.data) {
                    *cap.stripped_out_by_class.entry(class_name(cx, c)).or_default() += 1;
                }
                continue;
            }
            items.push(cap.value(v));
        }
        let mut pairs = Vec::new();
        for (k, v) in raw_pairs {
            if k.tag == OBJ && skip_zero_bespoke.contains(&k.data) {
                continue;
            }
            if cap.is_stripped_out(k) || cap.is_stripped_out(v) {
                let target = if cap.is_stripped_out(k) { k } else { v };
                if let Some(c) = heap.class_of(target.data) {
                    *cap.stripped_out_by_class.entry(class_name(cx, c)).or_default() += 1;
                }
                continue;
            }
            pairs.push(json!([cap.value(k), cap.value(v)]));
        }
        list_rows.push(json!([u8::from(lists.is_alist(l)), items, pairs]));
    }

    // Native lighting registry.
    let mut light_sources = Vec::new();
    let mut light_receivers = Vec::new();
    for (i, &id) in w.order.iter().enumerate() {
        if let Some(row) = lighting::handover_source(cx.vm, id) {
            light_sources.push(json!([i, row]));
        }
        if is_tile(id) && lighting::handover_receiver(cx.vm, id) {
            light_receivers.push(i);
        }
    }
    let light_counts = (light_sources.len(), light_receivers.len());
    let encoded = ms(started);

    // Extract builder pad's pre-mark baseturfs so live installs rebase load_on_top chains onto
    // the live planet's ground turf (open or closed) identically to normal DM load_on_top().
    let (pad_baseturfs_prefix, pad_baseturfs_raw) = {
        let pre_turfs = cx.vm.engine.handover.pre_turf_state.borrow();
        let mut prefix = Vec::new();
        let mut raw = Vec::new();
        for &id in &w.order {
            if is_tile(id)
                && let Some(pre) = pre_turfs.get(&id)
                && pre.turf_class != NONE
            {
                raw = extract_baseturf_classes(cx, pre.baseturfs);
                prefix = raw.clone();
                if !is_closed_turf_class(cx, pre.turf_class) {
                    prefix.push(pre.turf_class);
                }
                break;
            }
        }
        if prefix.is_empty() {
            for &(_, _, _, tid) in &noop_coords {
                if let Some(pre) = pre_turfs.get(&tid)
                    && pre.turf_class != NONE
                {
                    raw = extract_baseturf_classes(cx, pre.baseturfs);
                    prefix = raw.clone();
                    if !is_closed_turf_class(cx, pre.turf_class) {
                        prefix.push(pre.turf_class);
                    }
                    break;
                }
            }
        }
        (prefix, raw)
    };

    // Inbound registrations: separate `_listen_lookup` and `_signal_procs` into structured
    // signal tables (`in_listen`, `in_sig_procs`), and scan remaining live outside fields & lists.
    // Sound GC-root reachability (`live_outside_roots`) is computed lazily only when an outside
    // holder referencing owned objects/lists is not already proven live in `from`.
    let mut lazy_live: Option<(HashSet<u32>, HashSet<u32>)> = None;
    let mut dead_garbage_objs_skipped = 0u64;
    let mut dead_garbage_lists_skipped = 0u64;
    let listen_ids: HashSet<u32> = cx.vm.string_ids("_listen_lookup").into_iter().collect();
    let sig_proc_ids: HashSet<u32> = cx.vm.string_ids("_signal_procs").into_iter().collect();
    let gc_destroyed_ids: HashSet<u32> = cx.vm.string_ids("gc_destroyed").into_iter().collect();
    let vis_locs_ids: HashSet<u32> = cx.vm.string_ids("vis_locs").into_iter().collect();
    let mut signal_handled_lists: HashSet<u32> = HashSet::new();
    let mut in_listen = Vec::new();
    let mut in_sig_procs = Vec::new();
    let mut qdeleted_outside_skipped = 0u64;

    let owned_value = |v: Val| match v.tag {
        OBJ => w.owned.contains(&v.data),
        LIST => w.owned_lists.contains(&v.data),
        _ => false,
    };
    let mut in_fields = Vec::new();
    let mut suspect_objs: Vec<u32> = Vec::new();
    let mut ids = Vec::new();
    heap.visit_live_rows(|id, _| ids.push(id));
    if let Some(tile_map) = cx.frame.world.tiles.as_deref() {
        ids.extend(tile_map.ids());
    }
    let listen_list_touches_owned = |lid: u32| -> bool {
        if w.owned_lists.contains(&lid) {
            return true;
        }
        let mut hit = false;
        lists.for_each_assoc(lid, |_, lv| {
            if hit {
                return;
            }
            if lv.tag == OBJ && w.owned.contains(&lv.data) {
                hit = true;
            } else if lv.tag == LIST && lv.data != NONE && lists.is_live(lv.data) {
                lists.with_positions(lv.data, |items| {
                    if items.iter().any(|item| item.tag == OBJ && w.owned.contains(&item.data)) {
                        hit = true;
                    }
                });
            }
        });
        hit
    };
    let sig_proc_list_touches_owned = |lid: u32| -> bool {
        if w.owned_lists.contains(&lid) {
            return true;
        }
        let mut hit = false;
        lists.for_each_assoc(lid, |target, tp_val| {
            if !hit
                && target.tag == OBJ
                && w.owned.contains(&target.data)
                && tp_val.tag == LIST
                && tp_val.data != NONE
                && lists.is_live(tp_val.data)
            {
                hit = true;
            }
        });
        hit
    };
    let process_live_obj = |id: u32,
                                scratch: &[(u32, Val)],
                                cap: &mut Cap,
                                signal_handled_lists: &mut HashSet<u32>,
                                in_listen: &mut Vec<Value>,
                                in_sig_procs: &mut Vec<Value>,
                                in_fields: &mut Vec<Value>| {
        for &(field, v) in scratch {
            if vis_locs_ids.contains(&field) {
                if v.tag == LIST && v.data != NONE && lists.is_live(v.data) {
                    signal_handled_lists.insert(v.data);
                }
                continue;
            }
            // Handle `_listen_lookup` on outside target -> owned listener(s)
            if listen_ids.contains(&field) && v.tag == LIST && v.data != NONE && lists.is_live(v.data) {
                if !listen_list_touches_owned(v.data) {
                    continue;
                }
                let mut touched = false;
                for (sig, lv) in lists.values_of(v.data) {
                    if lv.tag == OBJ && w.owned.contains(&lv.data) {
                        in_listen.push(json!([cap.ext(Node::Obj(id)), cap.value(sig), cap.value(lv)]));
                        touched = true;
                    } else if lv.tag == LIST && lv.data != NONE && lists.is_live(lv.data) {
                        let mut sub_hit = false;
                        for item in lists.with_positions(lv.data, <[Val]>::to_vec) {
                            if item.tag == OBJ && w.owned.contains(&item.data) {
                                in_listen.push(json!([cap.ext(Node::Obj(id)), cap.value(sig), cap.value(item)]));
                                sub_hit = true;
                                touched = true;
                            }
                        }
                        if sub_hit {
                            signal_handled_lists.insert(lv.data);
                        }
                    }
                }
                if touched || w.owned_lists.contains(&v.data) {
                    signal_handled_lists.insert(v.data);
                }
                continue;
            }
            // Handle `_signal_procs` on outside listener -> owned target(s)
            if sig_proc_ids.contains(&field) && v.tag == LIST && v.data != NONE && lists.is_live(v.data) {
                if !sig_proc_list_touches_owned(v.data) {
                    continue;
                }
                let mut touched = false;
                for (target, tp_val) in lists.values_of(v.data) {
                    if target.tag == OBJ
                        && w.owned.contains(&target.data)
                        && tp_val.tag == LIST
                        && tp_val.data != NONE
                        && lists.is_live(tp_val.data)
                    {
                        let mut pairs_enc = Vec::new();
                        for (sig, proc_val) in lists.values_of(tp_val.data) {
                            pairs_enc.push(json!([cap.value(sig), cap.value(proc_val)]));
                        }
                        in_sig_procs.push(json!([cap.ext(Node::Obj(id)), cap.value(target), pairs_enc]));
                        signal_handled_lists.insert(tp_val.data);
                        touched = true;
                    }
                }
                if touched || w.owned_lists.contains(&v.data) {
                    signal_handled_lists.insert(v.data);
                }
                continue;
            }
            if owned_value(v) {
                if is_tile(id) && noop_turfs.contains(&id) && field == loc_field {
                    // Already carried cleanly in `area_overrides` and restored via on_change_area.
                    continue;
                }
                if is_tile(id) && !cap.near_area(id) {
                    cap.miss("distant turf outside the level holding a level object");
                    continue;
                }
                in_fields.push(json!([cap.ext(Node::Obj(id)), cap.field(field), cap.value(v)]));
            }
        }
    };
    for id in ids {
        if w.owned.contains(&id) || heap.class_of(id).is_none() {
            continue;
        }
        heap.own_fields(id, &mut scratch);
        let mut interesting = false;
        let mut direct_owned = false;
        for &(field, v) in &scratch {
            if owned_value(v) {
                interesting = true;
                direct_owned = true;
                break;
            }
            if vis_locs_ids.contains(&field)
                && v.tag == LIST
                && v.data != NONE
                && lists.is_live(v.data)
                && lists.any_entry(v.data, owned_value)
            {
                interesting = true;
                break;
            }
            if listen_ids.contains(&field)
                && v.tag == LIST
                && v.data != NONE
                && lists.is_live(v.data)
                && listen_list_touches_owned(v.data)
            {
                interesting = true;
                break;
            }
            if sig_proc_ids.contains(&field)
                && v.tag == LIST
                && v.data != NONE
                && lists.is_live(v.data)
                && sig_proc_list_touches_owned(v.data)
            {
                interesting = true;
                break;
            }
        }
        if !interesting {
            continue;
        }
        if scratch.iter().any(|&(f, v)| gc_destroyed_ids.contains(&f) && v.tag != 0) {
            if direct_owned || scratch.iter().any(|&(_, v)| owned_value(v)) {
                qdeleted_outside_skipped += 1;
            }
            continue;
        }
        if from.contains_key(&Node::Obj(id)) {
            process_live_obj(
                id,
                &scratch,
                &mut cap,
                &mut signal_handled_lists,
                &mut in_listen,
                &mut in_sig_procs,
                &mut in_fields,
            );
        } else {
            suspect_objs.push(id);
        }
    }
    if !suspect_objs.is_empty() {
        let (live_outside_objs, _) = lazy_live
            .get_or_insert_with(|| live_outside_roots(cx, &w.owned, &w.owned_lists, &anchors));
        for id in suspect_objs {
            heap.own_fields(id, &mut scratch);
            if !live_outside_objs.contains(&id) {
                if scratch.iter().any(|&(_, v)| owned_value(v)) {
                    dead_garbage_objs_skipped += 1;
                }
                continue;
            }
            process_live_obj(
                id,
                &scratch,
                &mut cap,
                &mut signal_handled_lists,
                &mut in_listen,
                &mut in_sig_procs,
                &mut in_fields,
            );
        }
    }

    // Capture post-mark overlay/trait/lighting/signal deltas applied onto /turf/template_noop tiles.
    let mut noop_deltas: Vec<Value> = Vec::new();
    if !noop_turfs.is_empty() {
        let pre_turfs = cx.vm.engine.handover.pre_turf_state.borrow();
        let overlays_id = cx.vm.special_list_ids()[0];
        let managed_id = cx.vm.string_ids("managed_overlays").first().copied();
        let baseturfs_id = cx.vm.string_ids("baseturfs").first().copied();
        let dyn_lum_id = cx.vm.string_ids("dynamic_lumcount").first().copied();
        let traits_id = cx.vm.string_ids("_status_traits").first().copied();
        let light_on_id = cx.vm.string_ids("light_on").first().copied();
        let light_range_id = cx.vm.string_ids("light_range").first().copied();
        let light_power_id = cx.vm.string_ids("light_power").first().copied();
        let light_color_id = cx.vm.string_ids("light_color").first().copied();
        let light_changed_id = cx.vm.string_ids("rd_light_changed_at").first().copied();
        let turf_flags_id = cx.vm.string_ids("turf_flags").first().copied();
        let exp_res_id = cx.vm.string_ids("explosive_resistance").first().copied();
        let mut noop_new_listeners: HashSet<(u32, u32)> = HashSet::new();
        let mut sorted_noops: Vec<u32> = noop_turfs.iter().copied().collect();
        sorted_noops.sort_unstable();
        for tid in sorted_noops {
            let pre = pre_turfs.get(&tid);
            let pre_ov_len = pre.map_or(0, |p| p.overlays_len);
            let pre_managed = pre.map_or_else(Val::null, |p| p.managed_overlays);
            let pre_baseturfs = pre.map_or_else(Val::null, |p| p.baseturfs);
            let pre_dyn_lum = pre.map_or(0.0, |p| p.dynamic_lumcount);
            // Outside listeners attached to this noop turf since mark (e.g. /datum/element/decal).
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
                        let sig_s = cx.vm.string_of(sig.data);
                        let mut check_l = |item: Val| {
                            if item.tag == OBJ
                                && !w.owned.contains(&item.data)
                                && heap.class_of(item.data).is_some()
                                && !gc_destroyed_ids.iter().any(|&gf| heap.own(item.data, gf).is_some_and(|gv| gv.tag != 0))
                                && pre.is_none_or(|p| !p.listen_pairs.contains(&(sig_s.clone(), item.data)))
                            {
                                in_listen.push(json!([cap.ext(Node::Obj(tid)), cap.value(sig), cap.value(item)]));
                                noop_new_listeners.insert((item.data, tid));
                            }
                        };
                        if lv.tag == OBJ {
                            check_l(lv);
                        } else if lv.tag == LIST && lv.data != NONE && lists.is_live(lv.data) {
                            for item in lists.with_positions(lv.data, <[Val]>::to_vec) {
                                check_l(item);
                            }
                        }
                    }
                }
            }
            // Overlays & managed_overlays added to this noop turf since mark.
            let new_ov: Vec<Value> = heap
                .own(tid, overlays_id)
                .filter(|v| v.tag == LIST && v.data != NONE && lists.is_live(v.data))
                .map(|v| {
                    lists.with_positions(v.data, |items| {
                        items.get(pre_ov_len..).unwrap_or(&[]).to_vec()
                    })
                })
                .unwrap_or_default()
                .into_iter()
                .map(|v| cap.value(v))
                .collect();
            let cur_managed = managed_id.and_then(|fid| heap.own(tid, fid)).unwrap_or_else(Val::null);
            let new_managed = if cur_managed != pre_managed && cur_managed.tag != 0 {
                if cur_managed.tag == LIST && cur_managed.data != NONE && lists.is_live(cur_managed.data) {
                    let items: Vec<Value> = lists
                        .with_positions(cur_managed.data, <[Val]>::to_vec)
                        .into_iter()
                        .map(|v| cap.value(v))
                        .collect();
                    json!(["OVL", items])
                } else {
                    cap.value(cur_managed)
                }
            } else {
                Value::Null
            };
            let cur_baseturfs = baseturfs_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
            let new_baseturfs = if cur_baseturfs != pre_baseturfs && cur_baseturfs.tag != 0 {
                if cur_baseturfs.tag == LIST && cur_baseturfs.data != NONE && lists.is_live(cur_baseturfs.data) {
                    let mut budget = 64;
                    encode_pure_list(&mut cap, cur_baseturfs.data, 3, &mut budget)
                        .map(|pl| json!(["PL", pl]))
                        .unwrap_or(Value::Null)
                } else if cur_baseturfs.tag != OBJ {
                    cap.value(cur_baseturfs)
                } else {
                    Value::Null
                }
            } else {
                Value::Null
            };
            let cur_dyn_lum = dyn_lum_id
                .and_then(|fid| heap.own(tid, fid))
                .filter(|v| v.tag == NUM)
                .map_or(0.0, |v| v.as_f32());
            let delta_dyn = cur_dyn_lum - pre_dyn_lum;
            let new_dyn = if delta_dyn.abs() > 1e-6 { json!(f64::from(delta_dyn)) } else { Value::Null };
            let mut new_traits: Vec<Value> = Vec::new();
            if let Some(tfid) = traits_id
                && let Some(tv) = heap.own(tid, tfid)
                && tv.tag == LIST
                && tv.data != NONE
                && lists.is_live(tv.data)
            {
                for (tk, sv) in lists.values_of(tv.data) {
                    if tk.tag != 0x06 {
                        continue;
                    }
                    let ks = cx.vm.string_of(tk.data);
                    if pre.is_some_and(|p| p.status_traits.contains(&ks)) {
                        continue;
                    }
                    if sv.tag == LIST && sv.data != NONE && lists.is_live(sv.data) {
                        let items: Vec<Value> = lists
                            .with_positions(sv.data, <[Val]>::to_vec)
                            .into_iter()
                            .map(|v| cap.value(v))
                            .collect();
                        new_traits.push(json!([cap.value(tk), items]));
                    } else {
                        new_traits.push(json!([cap.value(tk), [cap.value(sv)]]));
                    }
                }
            }
            let new_traits_val = if new_traits.is_empty() { Value::Null } else { Value::Array(new_traits) };
            let cur_lon = light_on_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
            let cur_lrange = light_range_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
            let cur_lpower = light_power_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
            let cur_lcolor = light_color_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
            let cur_lchg = light_changed_id.and_then(|fid| heap.get(tid, fid)).unwrap_or_else(Val::null);
            let light_changed = pre.is_some_and(|p| {
                cur_lon != p.light_on
                    || cur_lrange != p.light_range
                    || cur_lpower != p.light_power
                    || cur_lcolor != p.light_color
            });
            // Only carry raw light fields when ambient bleed was explicitly turned OFF (`!cur_lon`),
            // e.g. under `area_overrides` (`ninjashrine`/`abductor_crash`). When `cur_lon` is truthy,
            // leave light_on untouched so `rd_wake_ruin_edge_light()` registers the emitter natively.
            let new_light_val = if light_changed && !cur_lon.truthy() {
                json!([
                    cap.value(cur_lon),
                    cap.value(cur_lrange),
                    cap.value(cur_lpower),
                    cap.value(cur_lcolor),
                    cap.value(cur_lchg),
                ])
            } else {
                Value::Null
            };
            let pre_tflags = pre.map_or(0, |p| p.turf_flags);
            let cur_tflags = turf_flags_id
                .and_then(|fid| heap.get(tid, fid))
                .filter(|v| v.tag == NUM)
                .map_or(0, |v| v.as_f32() as u32);
            let added_tflags = cur_tflags & !pre_tflags;
            let new_tflags_val = if added_tflags != 0 { json!(added_tflags) } else { Value::Null };
            // Never carry `excited = 1` onto live noop turfs: a noop tile on an open builder pad
            // can land on a closed live rock/mineral turf where `excited` is meaningless, and
            // `builder_border_finish` re-activates live open edge turfs natively.
            let new_excited_val = Value::Null;
            let pre_er = pre.map_or(0.0, |p| p.explosive_resistance);
            let cur_er = exp_res_id
                .and_then(|fid| heap.get(tid, fid))
                .filter(|v| v.tag == NUM)
                .map_or(0.0, |v| v.as_f32());
            let delta_er = cur_er - pre_er;
            let new_er_val = if delta_er.abs() > 1e-6 { json!(f64::from(delta_er)) } else { Value::Null };
            if (!new_ov.is_empty()
                || !new_managed.is_null()
                || !new_baseturfs.is_null()
                || !new_dyn.is_null()
                || !new_traits_val.is_null()
                || !new_light_val.is_null()
                || !new_tflags_val.is_null()
                || !new_excited_val.is_null()
                || !new_er_val.is_null())
                && let Some((plane, dx, dy)) = area.relative(tid)
            {
                noop_deltas.push(json!([
                    plane,
                    dx,
                    dy,
                    new_ov,
                    new_managed,
                    new_baseturfs,
                    new_dyn,
                    new_traits_val,
                    new_light_val,
                    new_tflags_val,
                    new_excited_val,
                    new_er_val,
                ]));
            }
        }
        // Emit `_signal_procs` for outside listeners attached to noop turfs since mark.
        let mut sorted_nl: Vec<(u32, u32)> = noop_new_listeners.into_iter().collect();
        sorted_nl.sort_unstable();
        for (listener_id, tid) in sorted_nl {
            for &fid in &sig_proc_ids {
                if let Some(v) = heap.own(listener_id, fid)
                    && v.tag == LIST
                    && v.data != NONE
                    && lists.is_live(v.data)
                    && let Some(tp_val) = lists.get(v.data, Val::object(tid))
                    && tp_val.tag == LIST
                    && tp_val.data != NONE
                    && lists.is_live(tp_val.data)
                {
                    let mut pairs_enc = Vec::new();
                    for (sig, proc_val) in lists.values_of(tp_val.data) {
                        pairs_enc.push(json!([cap.value(sig), cap.value(proc_val)]));
                    }
                    in_sig_procs.push(json!([cap.ext(Node::Obj(listener_id)), cap.value(Val::object(tid)), pairs_enc]));
                }
            }
        }
    }

    // Capture lazy class/proc `var/static/` globals initialized from null -> pure list or pure image during build
    // (e.g. /obj/item/melee/flyswatter.splattable, lighttile_designs, /obj/vehicle/ridden/atv.atvcover).
    let mut init_static_globals: Vec<Value> = Vec::new();
    {
        let null_at_mark: Vec<usize> = {
            let mut v: Vec<usize> = cx.vm.engine.handover.null_globals_at_mark.borrow().iter().copied().collect();
            v.sort_unstable();
            v
        };
        let globals_ref = cx.frame.world.globals.borrow();
        let candidates: Vec<(usize, Val)> = null_at_mark
            .into_iter()
            .filter_map(|slot| {
                let v = *globals_ref.get(slot)?;
                if v.tag == LIST && v.data != NONE && lists.is_live(v.data) && !w.owned_lists.contains(&v.data) {
                    Some((slot, v))
                } else if v.tag == OBJ && !is_tile(v.data) && !w.owned.contains(&v.data) {
                    Some((slot, v))
                } else {
                    None
                }
            })
            .collect();
        drop(globals_ref);
        for (slot, v) in candidates {
            let mut budget = 16384;
            if v.tag == LIST {
                if let Some(encoded) = encode_pure_list(&mut cap, v.data, 4, &mut budget) {
                    init_static_globals.push(json!([slot, ["PL", encoded]]));
                }
            } else if v.tag == OBJ
                && let Some(encoded) = encode_pure_image(&mut cap, v.data, 4, &mut budget)
            {
                init_static_globals.push(json!([slot, encoded]));
            }
        }
    }

    let slots = lists.slot_count();
    let mut in_lists = Vec::new();
    let mut entry_count = 0u64;
    for l in 0..slots as u32 {
        if !lists.is_live(l)
            || w.owned_lists.contains(&l)
            || signal_handled_lists.contains(&l)
            || !lists.any_entry(l, owned_value)
        {
            continue;
        }
        if !from.contains_key(&Node::List(l)) {
            let (_, live_outside_lists) = lazy_live
                .get_or_insert_with(|| live_outside_roots(cx, &w.owned, &w.owned_lists, &anchors));
            if !live_outside_lists.contains(&l) {
                dead_garbage_lists_skipped += 1;
                continue;
            }
        }
        let pairs = lists.values_of(l);
        let mut keyed: HashSet<(u8, u32)> = HashSet::new();
        let mut entries = Vec::new();
        for &(k, v) in &pairs {
            if owned_value(k) || owned_value(v) {
                keyed.insert((k.tag, k.data));
                entries.push(json!(["a", cap.value(k), cap.value(v)]));
            }
        }
        let plain: Vec<Val> = lists.with_positions(l, |items| {
            items
                .iter()
                .copied()
                .filter(|&item| owned_value(item) && !keyed.contains(&(item.tag, item.data)))
                .collect()
        });
        for item in plain {
            entries.push(json!(["i", cap.value(item)]));
        }
        if !entries.is_empty() {
            entry_count += entries.len() as u64;
            in_lists.push(json!([cap.ext(Node::List(l)), entries]));
        }
    }

    let mut in_globals = Vec::new();
    {
        let globals = cx.frame.world.globals.borrow();
        for &(name, slot, _) in &cx.frame.world.global_vars.entries {
            if let Some(&v) = globals.get(slot)
                && owned_value(v)
            {
                in_globals.push(json!([cx.vm.string_of(name), slot, cap.value(v)]));
            }
        }
    }

    let mut sleeping = 0u64;
    let mut sleeping_procs: BTreeSet<String> = BTreeSet::new();
    if let Ok(pending) = cx.vm.pending.try_borrow() {
        for task in pending.iter() {
            let mut hit = false;
            for cont in &task.frames {
                let f = &cont.f;
                let touches = f
                    .locals
                    .iter()
                    .chain(f.args.iter())
                    .chain(cont.stack.iter())
                    .copied()
                    .chain([f.src, f.usr, f.dot])
                    .any(owned_value);
                if touches {
                    hit = true;
                    if let Some(p) = cx.vm.proc_paths.get(cont.proc) {
                        sleeping_procs.insert(p.clone());
                    }
                }
            }
            sleeping += u64::from(hit);
        }
    }
    let scanned = ms(started);

    // Name every outside node (repeating as keys/coa references add new ones).
    let mut ext_rows: Vec<Value> = Vec::new();
    let (mut found, mut by_index, mut lost) = (0u64, 0u64, 0u64);
    let (mut copied, mut copied_items) = (0u64, 0u64);
    while ext_rows.len() < cap.exts.len() {
        let base = ext_rows.len();
        let wanted: Vec<Node> = cap.exts[base..].to_vec();
        let (mut rows, f, i, l) = name_rows(&mut cap, &from, &anchors, &wanted);
        found += f;
        by_index += i;
        lost += l;
        for (at, row) in rows.iter_mut().enumerate() {
            let Node::List(l) = wanted[at] else { continue };
            if !row["p"].is_null() {
                continue;
            }
            if !cap.value_exts.contains(&((base + at) as u32)) {
                cap.miss("live registration in a list no global or border tile leads to");
                continue;
            }
            let items: Vec<Value> = lists.with_positions(l, <[Val]>::to_vec).into_iter().map(|v| cap.value(v)).collect();
            let pairs: Vec<Value> = lists.values_of(l).into_iter().map(|(k, v)| json!([cap.value(k), cap.value(v)])).collect();
            copied += 1;
            copied_items += (items.len() + pairs.len()) as u64;
            lost -= 1;
            row["copy"] = json!([u8::from(lists.is_alist(l)), items, pairs]);
        }
        for row in &rows {
            if let Some(class) = row["c"].as_u64() {
                cap.used_classes.insert(class as u32);
            }
        }
        ext_rows.extend(rows);
    }
    let class_names: Map<String, Value> =
        cap.used_classes.iter().map(|&c| (c.to_string(), json!(class_name(cx, c)))).collect();
    let field_names: Map<String, Value> =
        cap.used_fields.iter().map(|&id| (id.to_string(), json!(cx.vm.string_of(id)))).collect();
    let unsupported: Map<String, Value> = cap.unsupported.iter().map(|(k, &n)| (k.clone(), json!(n))).collect();
    let stale_classes: Map<String, Value> =
        cap.stale_ref_classes.iter().map(|(k, &n)| (k.clone(), json!(n))).collect();
    let stripped_out: Map<String, Value> =
        cap.stripped_out_by_class.iter().map(|(k, &n)| (k.clone(), json!(n))).collect();
    let sleeping_procs_vec: Vec<String> = sleeping_procs.into_iter().collect();
    let value_exts_vec: Vec<u32> = cap.value_exts.iter().copied().collect();
    let located = ms(started);

    let doc = json!({
        "v": 3,
        "label": label,
        "game": {"strings": cap.statics, "classes": cx.vm.class_paths.len(), "procs": cx.vm.proc_paths.len()},
        "names": {"classes": class_names, "fields": field_names},
        "planes": area.0.iter().map(|r| json!([r.x1 - r.x0 + 1, r.y1 - r.y0 + 1])).collect::<Vec<_>>(),
        "origin_z": first.z,
        "ground_area": ground_area_name,
        "pad_baseturfs_prefix": pad_baseturfs_prefix,
        "pad_baseturfs_raw": pad_baseturfs_raw,
        "time": time,
        "tick": cx.vm.now.get(),
        "anchors": anchors.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(),
        "strings": cap.strings,
        "apps": cap.apps,
        "dyn_res": cap.dyn_res,
        "icon_pixels": cap.icon_pixels,
        "gens": cap.gens,
        "stale_refs": cap.stale_refs.len(),
        "objs": objects,
        "lists": list_rows,
        "area_overrides": area_overrides,
        "noop_deltas": noop_deltas,
        "init_static_globals": init_static_globals,
        "light": {"sources": light_sources, "receivers": light_receivers},
        "ext": ext_rows,
        "value_exts": value_exts_vec,
        "in_fields": in_fields,
        "in_lists": in_lists,
        "in_listen": in_listen,
        "in_sig_procs": in_sig_procs,
        "in_globals": in_globals,
        "sleeping_tasks": sleeping,
        "sleeping_procs": sleeping_procs_vec,
        "not_carried": unsupported,
    });
    if let Some(pkey) = pool_key {
        let capture_ms = ms(started);
        let turfs_count = w.order.iter().filter(|&&id| is_tile(id)).count();
        let unsup_count = cap.unsupported.len();
        if sleeping > 0 {
            return Ok(BridgeOut::Value(api::make_assoc(
                cx,
                &[
                    ("ok", api::make_num(1.0)),
                    ("stored", api::make_num(0.0)),
                    ("sleeping_tasks", api::make_num(sleeping as f64)),
                    ("objects", api::make_num(w.order.len() as f64)),
                    ("turfs", api::make_num(turfs_count as f64)),
                    ("lists", api::make_num(w.list_order.len() as f64)),
                    ("unsupported", api::make_num(unsup_count as f64)),
                    ("capture_ms", api::make_num(capture_ms)),
                ],
            )));
        }
        let noop_offsets: Vec<(i32, i32)> = noop_coords
            .iter()
            .filter(|&&(plane, ..)| plane == 0)
            .map(|&(_, dx, dy, _)| (i32::from(dx), i32::from(dy)))
            .collect();
        let raw: Arc<[u8]> = serde_json::to_vec(&doc).map_err(|e| e.to_string())?.into();
        let bytes = raw.len();
        let stored = pool::push_entry(PoolEntry {
            key: pkey,
            doc_json: raw,
            noop_offsets,
            bytes,
            build_ms,
            capture_ms,
        });
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("ok", api::make_num(1.0)),
                ("stored", api::make_num(if stored { 1.0 } else { 0.0 })),
                ("sleeping_tasks", api::make_num(0.0)),
                ("objects", api::make_num(w.order.len() as f64)),
                ("turfs", api::make_num(turfs_count as f64)),
                ("lists", api::make_num(w.list_order.len() as f64)),
                ("bytes", api::make_num(bytes as f64)),
                ("unsupported", api::make_num(unsup_count as f64)),
                ("capture_ms", api::make_num(capture_ms)),
            ],
        )));
    }
    let file = file.ok_or("spec needs file or pool_key")?;
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    let path = cx.vm.resolve_path(&file);
    let partial = path.with_extension("partial");
    std::fs::write(&partial, &bytes).map_err(|e| format!("{}: {e}", partial.display()))?;
    std::fs::rename(&partial, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    let report = json!({
        "label": doc["label"],
        "objects": w.order.len(),
        "turfs": w.order.iter().filter(|&&id| is_tile(id)).count(),
        "noop_turfs": noop_turfs.len(),
        "area_overrides": area_overrides.len(),
        "lists": w.list_order.len(),
        "fields": field_count,
        "strings": doc["strings"].as_array().map_or(0, Vec::len),
        "looks": doc["apps"].as_array().map_or(0, Vec::len),
        "dyn_res": doc["dyn_res"].as_array().map_or(0, Vec::len),
        "icon_pixels": doc["icon_pixels"].as_array().map_or(0, Vec::len),
        "gens": doc["gens"].as_array().map_or(0, Vec::len),
        "stale_refs": cap.stale_refs.len(),
        "stale_ref_classes": stale_classes,
        "stripped_out_by_class": stripped_out,
        "outside": {
            "named": found, "named_by_position": by_index, "not_named": lost,
            "lists_by_value": copied, "lists_by_value_items": copied_items,
            "older_datums_taken": taken_objects, "older_lists_taken": taken_lists,
        },
        "registrations": {
            "fields": doc["in_fields"].as_array().map_or(0, Vec::len),
            "lists": doc["in_lists"].as_array().map_or(0, Vec::len),
            "list_entries": entry_count,
            "listen": doc["in_listen"].as_array().map_or(0, Vec::len),
            "sig_procs": doc["in_sig_procs"].as_array().map_or(0, Vec::len),
            "globals": doc["in_globals"].as_array().map_or(0, Vec::len),
            "sleeping_tasks": sleeping,
            "sleeping_procs": doc["sleeping_procs"],
            "dead_garbage_objs_skipped": dead_garbage_objs_skipped,
            "dead_garbage_lists_skipped": dead_garbage_lists_skipped,
            "qdeleted_outside_skipped": qdeleted_outside_skipped,
        },
        "light": {"sources": light_counts.0, "receivers": light_counts.1},
        "not_carried": doc["not_carried"],
        "bytes": bytes.len(),
        "ms": {
            "walk": walked, "reach": reached - walked, "encode": encoded - reached,
            "scan": scanned - encoded, "name": located - scanned,
            "write": ms(started) - located, "total": ms(started),
        },
    });
    let text = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    std::fs::write(path.with_extension("capture.json"), &text).map_err(|e| e.to_string())?;
    Ok(BridgeOut::Value(api::make_text(cx, &text)))
}

/// Load and cache a parsed capture document so `rd_ho_prepare` + `rd_ho_install` parse only once
/// and spell identical capture-scoped stale-ref tokens and COA pure lists.
fn load_capture_doc(
    cx: &BridgeCx,
    file: &str,
) -> Result<(Arc<Value>, Vec<String>, Rc<RefCell<HashMap<usize, u32>>>, usize, f64, f64), String> {
    let started = Instant::now();
    let path = cx.vm.resolve_path(file);
    let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = meta.len();
    let modified = meta.modified().ok();
    let key = path.to_string_lossy().into_owned();
    if let Some(cached) = cx.vm.engine.handover.cached_capture.borrow().as_ref()
        && cached.path == key
        && cached.len == len
        && cached.modified == modified
    {
        return Ok((
            Arc::clone(&cached.doc),
            cached.stale_tokens.clone(),
            Rc::clone(&cached.pure_lists),
            len as usize,
            0.0,
            0.0,
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let read_ms = ms(started);
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let parse_ms = ms(started) - read_ms;
    let stale_n = doc["stale_refs"].as_u64().unwrap_or(0) as usize;
    let mut stale_tokens = Vec::with_capacity(stale_n);
    for _ in 0..stale_n {
        let seq = cx.vm.engine.handover.stale_ref_seq.get().wrapping_add(1);
        cx.vm.engine.handover.stale_ref_seq.set(seq);
        stale_tokens.push(format!("[ho_dead_{seq}]"));
    }
    let pure_lists = Rc::new(RefCell::new(HashMap::new()));
    let doc = Arc::new(doc);
    *cx.vm.engine.handover.cached_capture.borrow_mut() = Some(CachedCapture {
        path: key,
        len,
        modified,
        doc: Arc::clone(&doc),
        stale_tokens: stale_tokens.clone(),
        pure_lists: Rc::clone(&pure_lists),
    });
    Ok((doc, stale_tokens, pure_lists, bytes.len(), read_ms, parse_ms))
}

#[derive(Default)]
pub(super) struct InstState {
    pub(super) planes: Vec<(i32, i32, i32)>,
    pub(super) strings: Vec<Option<u32>>,
    pub(super) objs: Vec<u32>,
    pub(super) lists: Vec<u32>,
    pub(super) apps: Vec<Option<Val>>,
    pub(super) dyn_res: Vec<Option<Val>>,
    pub(super) icon_pixels: Vec<Option<Val>>,
    pub(super) gens: Vec<Option<Val>>,
    pub(super) stale_tokens: Vec<String>,
    pub(super) cached_pure_lists: Rc<RefCell<HashMap<usize, u32>>>,
    pub(super) exts: Vec<Val>,
    pub(super) problems: BTreeMap<String, u64>,
}

impl InstState {
    fn new(
        doc: &Value,
        planes: Vec<(i32, i32, i32)>,
        stale_tokens: Vec<String>,
        cached_pure_lists: Rc<RefCell<HashMap<usize, u32>>>,
    ) -> Self {
        let empty = Vec::new();
        let len_of = |key: &str| doc[key].as_array().unwrap_or(&empty).len();
        Self {
            planes,
            strings: vec![None; len_of("strings")],
            objs: vec![NONE; len_of("objs")],
            lists: vec![NONE; len_of("lists")],
            apps: vec![None; len_of("apps")],
            dyn_res: vec![None; len_of("dyn_res")],
            icon_pixels: vec![None; len_of("icon_pixels")],
            gens: vec![None; len_of("gens")],
            stale_tokens,
            cached_pure_lists,
            exts: Vec::new(),
            problems: BTreeMap::new(),
        }
    }
}

struct Inst<'c, 'v, 'a> {
    cx: &'c BridgeCx<'v, 'a>,
    doc: &'c Value,
    planes: Vec<(i32, i32, i32)>,
    strings: Vec<Option<u32>>,
    objs: Vec<u32>,
    lists: Vec<u32>,
    apps: Vec<Option<Val>>,
    dyn_res: Vec<Option<Val>>,
    icon_pixels: Vec<Option<Val>>,
    gens: Vec<Option<Val>>,
    stale_tokens: Vec<String>,
    cached_pure_lists: Rc<RefCell<HashMap<usize, u32>>>,
    exts: Vec<Val>,
    problems: BTreeMap<String, u64>,
}

impl<'c, 'v, 'a> Inst<'c, 'v, 'a> {
    fn from_state(cx: &'c BridgeCx<'v, 'a>, doc: &'c Value, s: InstState) -> Self {
        Self {
            cx,
            doc,
            planes: s.planes,
            strings: s.strings,
            objs: s.objs,
            lists: s.lists,
            apps: s.apps,
            dyn_res: s.dyn_res,
            icon_pixels: s.icon_pixels,
            gens: s.gens,
            stale_tokens: s.stale_tokens,
            cached_pure_lists: s.cached_pure_lists,
            exts: s.exts,
            problems: s.problems,
        }
    }

    fn into_state(self) -> InstState {
        InstState {
            planes: self.planes,
            strings: self.strings,
            objs: self.objs,
            lists: self.lists,
            apps: self.apps,
            dyn_res: self.dyn_res,
            icon_pixels: self.icon_pixels,
            gens: self.gens,
            stale_tokens: self.stale_tokens,
            cached_pure_lists: self.cached_pure_lists,
            exts: self.exts,
            problems: self.problems,
        }
    }
}

impl Inst<'_, '_, '_> {
    fn miss(&mut self, what: &str) {
        *self.problems.entry(what.to_string()).or_default() += 1;
    }

    fn field(&self, j: &Value) -> Option<u32> {
        match j {
            Value::Number(n) => n.as_u64().map(|n| n as u32),
            Value::String(name) => self.cx.vm.string_ids(name).first().copied(),
            _ => None,
        }
    }

    fn field_or_alloc(&self, j: &Value) -> Option<u32> {
        match j {
            Value::Number(n) => n.as_u64().map(|n| n as u32),
            Value::String(name) => Some(self.cx.vm.alloc_string(name.clone())),
            _ => None,
        }
    }

    fn text(&mut self, i: usize) -> u32 {
        if let Some(id) = self.strings[i] {
            return id;
        }
        let text = self.doc["strings"][i].as_str().unwrap_or_default().to_string();
        let id = self.cx.vm.alloc_string(text);
        self.strings[i] = Some(id);
        id
    }

    fn dyn_res_val(&mut self, i: usize) -> Val {
        if let Some(v) = self.dyn_res.get(i).copied().flatten() {
            return v;
        }
        let row = &self.doc["dyn_res"][i];
        let name = row[0].as_str().unwrap_or_default().to_owned();
        let bytes = b64_decode(row[1].as_str().unwrap_or_default());
        let reference = row[2].as_str().map(b64_decode);
        let v = self.cx.vm.icon_store.import_dynamic_resource(name, bytes, reference);
        if let Some(slot) = self.dyn_res.get_mut(i) {
            *slot = Some(v);
        }
        v
    }

    fn icon_pixels_val(&mut self, i: usize) -> Val {
        if let Some(v) = self.icon_pixels.get(i).copied().flatten() {
            return v;
        }
        let row = &self.doc["icon_pixels"][i];
        let res = match row[0].as_str() {
            Some("r") => {
                let rv = self.val(&row[1]);
                if rv.tag == 0x0c {
                    self.cx.vm.icon_store.import_pixels(Some(rv.data), None, false, None)
                } else {
                    Err("icon_pixels resource did not resolve to 0x0c".into())
                }
            }
            Some("b") => {
                let bytes = b64_decode(row[1].as_str().unwrap_or_default());
                let zero = row[2].as_bool().unwrap_or(false);
                let ref_state = row[3].as_str().map(str::to_owned);
                self.cx.vm.icon_store.import_pixels(None, Some(&bytes), zero, ref_state)
            }
            _ => Err("unknown icon_pixels encoding".into()),
        };
        let v = match res {
            Ok(v) => v,
            Err(_) => {
                self.miss("icon pixels could not be decoded");
                Val::null()
            }
        };
        if let Some(slot) = self.icon_pixels.get_mut(i) {
            *slot = Some(v);
        }
        v
    }

    fn gen_val(&mut self, i: usize) -> Val {
        if let Some(v) = self.gens.get(i).copied().flatten() {
            return v;
        }
        let v = match self.cx.vm.import_generator(&self.doc["gens"][i]) {
            Some(v) => v,
            None => {
                self.miss("generator could not be restored");
                Val::null()
            }
        };
        if let Some(slot) = self.gens.get_mut(i) {
            *slot = Some(v);
        }
        v
    }

    fn decode_pure_list(&mut self, pl: &Value) -> Val {
        let lists = self.cx.frame.lists();
        let is_alist = pl[0].as_u64() == Some(1);
        let id = lists.create(Vec::new(), is_alist);
        let empty = Vec::new();
        let items: Vec<Val> = pl[1].as_array().unwrap_or(&empty).iter().map(|v| self.decode_coa_val(v)).collect();
        let pairs: Vec<(Val, Val)> = pl[2]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .map(|p| (self.decode_coa_val(&p[0]), self.decode_coa_val(&p[1])))
            .collect();
        if is_alist {
            for (k, v) in pairs {
                lists.set(id, k, v);
            }
        } else if !items.is_empty() || !pairs.is_empty() {
            lists.append(id, &items, &pairs);
        }
        Val { tag: LIST, data: id }
    }

    fn decode_coa_val(&mut self, j: &Value) -> Val {
        if let Some(a) = j.as_array() {
            match a.first().and_then(Value::as_str) {
                Some("PL") => return self.decode_pure_list(&a[1]),
                Some("MA") => {
                    if let Some(class) = a.get(1).and_then(Value::as_u64).map(|c| c as u32) {
                        let type_field = self.cx.vm.type_field;
                        let heap = self.cx.frame.heap();
                        let class_tag = self.cx.frame.world.class_tags.get(class as usize).copied().unwrap_or(0x0d);
                        let id = heap.alloc(class, &[(type_field, Val { tag: class_tag, data: class })]);
                        self.cx.frame.world.dir_set.init_image_family(id, class);
                        let target = Val::object(id);
                        let mut frame = self.cx.vm.standalone_frame(target, self.cx.depth);
                        if let Some(cfgs) = a.get(2).and_then(Value::as_array) {
                            for pair in cfgs {
                                if let Some(fid) = self.field(&pair[0]) {
                                    let fv = self.decode_coa_val(&pair[1]);
                                    frame.set_cache(target);
                                    if self.cx.vm.assign(&mut frame, Var::Field(fid), fv, self.cx.depth).is_err() {
                                        heap.set(id, fid, fv);
                                    }
                                }
                            }
                        }
                        return target;
                    }
                }
                _ => {}
            }
        }
        self.val(j)
    }

    fn val(&mut self, j: &Value) -> Val {
        match j {
            Value::Null => Val::null(),
            Value::Number(n) => Val::num(n.as_f64().unwrap_or(0.0) as f32),
            Value::Array(a) => {
                let int = |i: usize| a.get(i).and_then(Value::as_i64).unwrap_or(0);
                match a.first().and_then(Value::as_str).unwrap_or("") {
                    "o" => match self.objs.get(int(1) as usize) {
                        Some(&id) if id != NONE => Val::object(id),
                        _ => {
                            self.miss("object that was not installed");
                            Val::null()
                        }
                    },
                    "l" => match self.lists.get(int(1) as usize) {
                        Some(&id) if id != NONE => Val { tag: LIST, data: id },
                        _ => {
                            self.miss("list that was not installed");
                            Val::null()
                        }
                    },
                    "x" => self.exts.get(int(1) as usize).copied().unwrap_or_else(Val::null),
                    "T" => {
                        let (x, y, z) = self.planes[0];
                        match self.cx.vm.turf_at(x + int(1) as i32, y + int(2) as i32, z + int(3) as i32) {
                            Some(id) => Val::object(id),
                            None => {
                                self.miss("turf outside the map");
                                Val::null()
                            }
                        }
                    }
                    "k" => Val { tag: int(1) as u8, data: int(2) as u32 },
                    "s" => Val { tag: int(1) as u8, data: self.text(int(2) as usize) },
                    "b" => Val { tag: NUM, data: int(1) as u32 },
                    "a" => self.app(int(1) as usize),
                    "D" => self.dyn_res_val(int(1) as usize),
                    "I" => self.icon_pixels_val(int(1) as usize),
                    "G" => self.gen_val(int(1) as usize),
                    "V" => {
                        let dim = int(1) as u8;
                        let vec = Vector {
                            dim,
                            x: f32::from_bits(int(2) as u32),
                            y: f32::from_bits(int(3) as u32),
                            z: f32::from_bits(int(4) as u32),
                        };
                        let mut vecs = self.cx.frame.world.vectors.borrow_mut();
                        let id = vecs.len() as u32;
                        vecs.push(vec);
                        Val { tag: VEC_TAG, data: id }
                    }
                    "P" => {
                        let pl = Pixloc {
                            x: f32::from_bits(int(1) as u32),
                            y: f32::from_bits(int(2) as u32),
                            z: int(3) as i32,
                        };
                        let mut pls = self.cx.frame.world.pixlocs.borrow_mut();
                        let id = pls.len() as u32;
                        pls.push(pl);
                        Val { tag: PIXLOC_TAG, data: id }
                    }
                    "PL" => self.decode_pure_list(&a[1]),
                    "r" => {
                        let mut text = String::new();
                        for part in a.get(2).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
                            match part {
                                Value::String(s) => text.push_str(s),
                                Value::Array(e) if e.first().and_then(Value::as_str) == Some("E") => {
                                    let spelled = self.spell_ref_part(&e[1]);
                                    text.push_str("%5b");
                                    text.push_str(spelled.trim_start_matches('[').trim_end_matches(']'));
                                    text.push_str("%5d");
                                }
                                other => {
                                    text.push_str(&self.spell_ref_part(other));
                                }
                            }
                        }
                        Val { tag: int(1) as u8, data: self.cx.vm.alloc_string(text) }
                    }
                    _ => {
                        self.miss("value of an unknown kind");
                        Val::null()
                    }
                }
            }
            _ => {
                self.miss("value of an unknown kind");
                Val::null()
            }
        }
    }

    fn spell_ref_part(&mut self, part: &Value) -> String {
        if let Some(a) = part.as_array()
            && a.first().and_then(Value::as_str) == Some("S")
            && let Some(sid) = a.get(1).and_then(Value::as_u64)
            && let Some(tok) = self.stale_tokens.get(sid as usize)
        {
            return tok.clone();
        }
        let target = self.val(part);
        self.cx.vm.ref_text(target)
    }

    fn app(&mut self, i: usize) -> Val {
        if let Some(v) = self.apps.get(i).copied().flatten() {
            return v;
        }
        let doc = self.doc;
        let row = &doc["apps"][i];
        let mut fields = Vec::new();
        for pair in row["f"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            let Some(field) = self.field(&pair[0]) else {
                self.miss("look var with an unknown name");
                continue;
            };
            let v = match pair[1].as_array() {
                Some(a) if a.first().and_then(Value::as_str) == Some("L") => {
                    let mut items = Vec::new();
                    for item in a[1].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                        if let Some(fa) = item.as_array()
                            && fa.first().and_then(Value::as_str) == Some("F")
                        {
                            let mut fparams = Vec::new();
                            for fp in fa[1].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                                if let Some(fid) = self.field_or_alloc(&fp[0]) {
                                    let fv = self.val(&fp[1]);
                                    fparams.push((fid, fv));
                                }
                            }
                            items.push(self.cx.vm.restore_filter_object(self.cx.frame, fparams, false));
                        } else {
                            items.push(self.val(item));
                        }
                    }
                    Val { tag: LIST, data: self.cx.frame.lists().create(items, false) }
                }
                _ => self.val(&pair[1]),
            };
            fields.push((field, v));
        }
        let transform = row["t"].as_array().and_then(|t| {
            let m: Vec<f32> = t.iter().filter_map(|c| c.as_f64().map(|c| c as f32)).collect();
            <[f32; 6]>::try_from(m).ok()
        });
        let word = row["b"].as_u64().unwrap_or(0);
        let bits = AppearanceBits {
            visible: word & 0x4 != 0,
            dir_valid: word & 0x200 != 0,
            preserve_dir: word & 0x20000 != 0,
        };
        let v = self.cx.vm.intern_foreign_appearance(self.cx.frame, fields, transform, bits);
        self.apps[i] = Some(v);
        v
    }

    /// Resolve a slice of recorded steps in this world (without mutating live state).
    fn resolve_steps(
        &mut self,
        steps: &[Value],
        anchors: &HashMap<String, Val>,
        globals: &HashMap<String, usize>,
    ) -> Val {
        let cx = self.cx;
        let heap = cx.frame.heap();
        let lists = cx.frame.lists();
        let mut at = Val::null();
        for step in steps {
            let kind = step[0].as_str().unwrap_or("");
            at = match kind {
                "g" => {
                    let slot = match step[2].as_u64() {
                        Some(slot) => slot as usize,
                        None => match step[1].as_str().and_then(|name| globals.get(name)) {
                            Some(&slot) => slot,
                            None => return Val::null(),
                        },
                    };
                    cx.frame.world.globals.borrow().get(slot).copied().unwrap_or_else(Val::null)
                }
                "n" => step[1].as_str().and_then(|name| anchors.get(name)).copied().unwrap_or_else(Val::null),
                "t" => {
                    let (x, y, z) = self.planes[0];
                    let dx = step[1].as_i64().unwrap_or(0) as i32;
                    let dy = step[2].as_i64().unwrap_or(0) as i32;
                    let dz = step[3].as_i64().unwrap_or(0) as i32;
                    cx.vm.turf_at(x + dx, y + dy, z + dz).map(Val::object).unwrap_or_else(Val::null)
                }
                "f" if at.tag == OBJ => {
                    let found = match &step[1] {
                        Value::Number(n) => heap.own(at.data, n.as_u64().unwrap_or(0) as u32),
                        Value::String(name) => cx.vm.string_ids(name).into_iter().find_map(|id| heap.own(at.data, id)),
                        _ => None,
                    };
                    found.unwrap_or_else(Val::null)
                }
                "i" if at.tag == LIST => {
                    let index = step[1].as_u64().unwrap_or(0) as usize;
                    lists.with_positions(at.data, |items| items.get(index).copied()).unwrap_or_else(Val::null)
                }
                "k" if at.tag == LIST => {
                    // Do not evaluate key if it depends on an unresolved ext!
                    if !self.key_deps_ready(&step[1]) {
                        return Val::null();
                    }
                    let key = self.val(&step[1]);
                    lists.get(at.data, key).unwrap_or_else(Val::null)
                }
                _ => return Val::null(),
            };
            if at.tag == 0 {
                return at;
            }
        }
        at
    }

    fn key_deps_ready(&self, j: &Value) -> bool {
        let Some(a) = j.as_array() else { return true };
        match a.first().and_then(Value::as_str) {
            Some("x") => a
                .get(1)
                .and_then(Value::as_u64)
                .and_then(|i| self.exts.get(i as usize))
                .is_some_and(|v| v.tag != 0),
            Some("r") => a
                .get(2)
                .and_then(Value::as_array)
                .is_none_or(|parts| parts.iter().all(|p| self.key_deps_ready(p))),
            Some("E") => a.get(1).is_none_or(|p| self.key_deps_ready(p)),
            _ => true,
        }
    }

    fn resolve(&mut self, row: &Value, anchors: &HashMap<String, Val>, globals: &HashMap<String, usize>) -> Val {
        let Some(steps) = row["p"].as_array() else { return Val::null() };
        let at = self.resolve_steps(steps, anchors, globals);
        if at.tag == 0 {
            return at;
        }
        let heap = self.cx.frame.heap();
        let icon = row["icon"].as_bool() == Some(true);
        let is_coord_turf = steps.len() == 1 && steps[0][0].as_str() == Some("t");
        let is_ground_area = steps.len() == 1
            && steps[0][0].as_str() == Some("n")
            && steps[0][1].as_str() == Some("ground_area");
        match (&row["c"], at.tag) {
            (Value::Number(class), OBJ) if heap.class_of(at.data).map(u64::from) == class.as_u64() => at,
            (Value::Number(_), OBJ) if is_coord_turf && is_tile(at.data) => at,
            (Value::Number(_), OBJ) if is_ground_area && heap.kind_of(at.data) == 0x01 => at,
            (Value::Null, LIST) if !icon => at,
            (Value::Null, 0x0c) if icon => at,
            _ => Val::null(),
        }
    }
}

fn path_text(cx: &BridgeCx, row: &Value) -> String {
    let Some(steps) = row["p"].as_array() else { return "(no path)".to_string() };
    let mut out = String::new();
    for step in steps {
        if !out.is_empty() {
            out.push('/');
        }
        let kind = step[0].as_str().unwrap_or("?");
        out.push_str(kind);
        match &step[1] {
            Value::String(name) if kind != "k" => {
                out.push(':');
                out.push_str(name);
            }
            Value::Number(n) if kind == "f" => {
                out.push(':');
                out.push_str(&cx.vm.string_of(n.as_u64().unwrap_or(0) as u32));
            }
            Value::Number(n) if kind == "t" => {
                let dy = step[2].as_i64().unwrap_or(0);
                let dz = step[3].as_i64().unwrap_or(0);
                out.push_str(&format!(":{n},{dy},{dz}"));
            }
            _ => {}
        }
    }
    out
}

/// Check game compatibility and plane dimensions.
fn check_header(cx: &BridgeCx, doc: &Value, area: &super::Area) -> Result<Vec<(i32, i32, i32)>, String> {
    let game = &doc["game"];
    if game["strings"].as_u64() != Some(cx.vm.strings.len() as u64)
        || game["classes"].as_u64() != Some(cx.vm.class_paths.len() as u64)
        || game["procs"].as_u64() != Some(cx.vm.proc_paths.len() as u64)
    {
        return Err("the capture was made by another compiled game".into());
    }
    let planes: Vec<(i32, i32, i32)> = area.0.iter().map(|r| (i32::from(r.x0), i32::from(r.y0), i32::from(r.z))).collect();
    let sizes: Vec<Value> = area.0.iter().map(|r| json!([r.x1 - r.x0 + 1, r.y1 - r.y0 + 1])).collect();
    if doc["planes"].as_array() != Some(&sizes) {
        return Err(format!("the target planes {sizes:?} differ from the captured {}", doc["planes"]));
    }
    Ok(planes)
}

fn parse_anchors(cx: &BridgeCx, spec: &[(String, Val)]) -> Result<HashMap<String, Val>, String> {
    match spec.iter().find(|(k, _)| k == "anchors") {
        Some((_, v)) => Ok(api::assoc_items(cx, *v)?
            .into_iter()
            .filter(|(k, _)| k.tag == 0x06)
            .map(|(k, v)| (cx.vm.string_of(k.data), v))
            .collect()),
        None => Ok(HashMap::new()),
    }
}

/// Run the complete fail-closed validation pass over a capture document.
/// When `materialize_safe_coa` is true (ONLY after all non-COA refusals are checked, or during
/// `install` commit), pure-data `static_global` and `cache_list` COA entries are created.
/// In `prepare` (`dry_run = true`), NOTHING in the live world is mutated unless a pure-data
/// `static_global` is needed to spell an element key — instead `prepare` reports missing
/// DM singletons and any refusals cleanly.
fn validate_and_resolve(
    inst: &mut Inst,
    rules: &RuleSet,
    anchors: &HashMap<String, Val>,
    globals: &HashMap<String, usize>,
    allow_dm_coa_pending: bool,
) -> (
    ValidationSummary,
    Vec<Option<RuleAction>>,
    Vec<Option<(RuleAction, bool)>>,
    Vec<Option<RuleAction>>,
    Vec<Option<RuleAction>>,
    Vec<Option<RuleAction>>,
    HashSet<usize>,
    HashSet<usize>,
) {
    let cx = inst.cx;
    let doc = inst.doc;
    let empty = Vec::new();
    let ext_rows = doc["ext"].as_array().unwrap_or(&empty);
    let in_fields = doc["in_fields"].as_array().unwrap_or(&empty);
    let in_lists = doc["in_lists"].as_array().unwrap_or(&empty);
    let in_listen = doc["in_listen"].as_array().unwrap_or(&empty);
    let in_sig_procs = doc["in_sig_procs"].as_array().unwrap_or(&empty);
    let in_globals = doc["in_globals"].as_array().unwrap_or(&empty);
    let origin_z = doc["origin_z"].as_i64().unwrap_or(1);

    let mut summary = ValidationSummary::default();

    // 1. Check capture-time not_carried & sleeping tasks.
    if let Some(nc) = doc["not_carried"].as_object() {
        for (k, v) in nc {
            let n = v.as_u64().unwrap_or(0);
            if n > 0 {
                summary.refuse(format!("not_carried: {k}"));
            }
        }
    }
    if doc["sleeping_tasks"].as_u64().unwrap_or(0) > 0 {
        let procs: Vec<&str> = doc["sleeping_procs"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if procs.is_empty() {
            summary.refuse("sleeping_task: <unknown>");
        } else {
            for p in procs {
                summary.refuse(format!("sleeping_task: {p}"));
            }
        }
    }

    // 2. Match every IN registration against the rule table FIRST so we know which ext holders
    // are skipped by semantic rules vs actively needed (and which use z-indexed parent resolution).
    let mut field_actions = Vec::with_capacity(in_fields.len());
    let mut list_actions = Vec::with_capacity(in_lists.len());
    let mut listen_actions = Vec::with_capacity(in_listen.len());
    let mut sig_proc_actions = Vec::with_capacity(in_sig_procs.len());
    let mut global_actions = Vec::with_capacity(in_globals.len());

    let value_exts: HashSet<usize> = doc["value_exts"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_u64().map(|n| n as usize)).collect())
        .unwrap_or_default();
    let mut active_exts: HashSet<usize> = value_exts.clone();
    let mut z_indexed_exts: HashSet<usize> = HashSet::new();
    let mut in_list_rule_exts: HashSet<usize> = HashSet::new();
    let mut auto_vivify_exts: HashSet<usize> = HashSet::new();

    // in_fields
    for row in in_fields {
        let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
        let erow = ext_rows.get(at);
        let base_path = erow.map_or_else(|| "(missing)".to_string(), |r| path_text(cx, r));
        let fname = inst.field(&row[1]).map(|id| cx.vm.string_of(id)).unwrap_or_default();
        let full_path = format!("{base_path}.{fname}");
        let (hc, _, hg) = erow.map(|r| ext_holder_meta(cx, r)).unwrap_or((None, None, None));
        let matched = rules.match_in("field", hc.as_deref(), Some(fname.as_str()), &full_path, hg.as_deref());
        match matched {
            Some(r) if r.action == RuleAction::Refuse => {
                summary.refuse(format!("explicit_refuse_field: {} ({})", r.name, full_path));
                field_actions.push(None);
            }
            Some(r) => {
                if !r.action.is_skip() {
                    active_exts.insert(at);
                }
                field_actions.push(Some(r.action));
            }
            None => {
                if rules.strict {
                    let hdesc = hc.as_deref().unwrap_or("<no class>");
                    summary.refuse(format!("unruled_in_field: {hdesc}.{fname} ({full_path})"));
                } else {
                    active_exts.insert(at);
                }
                field_actions.push(None);
            }
        }
    }

    // in_lists
    for row in in_lists {
        let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
        let erow = ext_rows.get(at);
        let path = erow.map_or_else(|| "(missing)".to_string(), |r| path_text(cx, r));
        let (hc, hf, hg) = erow.map(|r| ext_holder_meta(cx, r)).unwrap_or((None, None, None));
        let matched = rules.match_in("list", hc.as_deref(), hf.as_deref(), &path, hg.as_deref());
        match matched {
            Some(r) if r.action == RuleAction::Refuse => {
                summary.refuse(format!("explicit_refuse_list: {} ({})", r.name, path));
                list_actions.push(None);
            }
            Some(r) => {
                if r.action.is_z_indexed() {
                    z_indexed_exts.insert(at);
                    active_exts.insert(at);
                } else if !r.action.is_skip() {
                    active_exts.insert(at);
                    if !value_exts.contains(&at) {
                        in_list_rule_exts.insert(at);
                    }
                }
                list_actions.push(Some((r.action, r.shift_time_value)));
            }
            None => {
                if rules.strict {
                    let hdesc = match (&hc, &hf, &hg) {
                        (Some(c), Some(f), _) => format!("{c}.{f}"),
                        (None, None, Some(g)) => format!("global.{g}"),
                        _ => path.clone(),
                    };
                    summary.refuse(format!("unruled_in_list: {hdesc} ({path})"));
                } else {
                    active_exts.insert(at);
                }
                list_actions.push(None);
            }
        }
    }

    // in_listen
    for row in in_listen {
        let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
        let erow = ext_rows.get(at);
        let path = erow.map_or_else(|| "(missing)".to_string(), |r| path_text(cx, r));
        let (hc, _, hg) = erow.map(|r| ext_holder_meta(cx, r)).unwrap_or((None, None, None));
        let matched = rules.match_in("listen", hc.as_deref(), Some("_listen_lookup"), &path, hg.as_deref());
        match matched {
            Some(r) if r.action == RuleAction::Refuse => {
                summary.refuse(format!("explicit_refuse_listen: {} ({})", r.name, path));
                listen_actions.push(None);
            }
            Some(r) => {
                if !r.action.is_skip() {
                    active_exts.insert(at);
                }
                listen_actions.push(Some(r.action));
            }
            None => {
                if rules.strict {
                    let hdesc = hc.as_deref().unwrap_or("<no class>");
                    summary.refuse(format!("unruled_in_listen: {hdesc}._listen_lookup ({path})"));
                } else {
                    active_exts.insert(at);
                }
                listen_actions.push(None);
            }
        }
    }

    // in_sig_procs
    for row in in_sig_procs {
        let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
        let erow = ext_rows.get(at);
        let path = erow.map_or_else(|| "(missing)".to_string(), |r| path_text(cx, r));
        let (hc, _, hg) = erow.map(|r| ext_holder_meta(cx, r)).unwrap_or((None, None, None));
        let matched = rules.match_in("sig_procs", hc.as_deref(), Some("_signal_procs"), &path, hg.as_deref());
        match matched {
            Some(r) if r.action == RuleAction::Refuse => {
                summary.refuse(format!("explicit_refuse_sig_procs: {} ({})", r.name, path));
                sig_proc_actions.push(None);
            }
            Some(r) => {
                if !r.action.is_skip() {
                    active_exts.insert(at);
                }
                sig_proc_actions.push(Some(r.action));
            }
            None => {
                if rules.strict {
                    let hdesc = hc.as_deref().unwrap_or("<no class>");
                    summary.refuse(format!("unruled_in_sig_procs: {hdesc}._signal_procs ({path})"));
                } else {
                    active_exts.insert(at);
                }
                sig_proc_actions.push(None);
            }
        }
    }

    // in_globals
    for row in in_globals {
        let gname = row[0].as_str().unwrap_or("");
        let gpath = format!("g:{gname}");
        let matched = rules.match_in("global", None, None, &gpath, Some(gname));
        match matched {
            Some(r) if r.action == RuleAction::Refuse => {
                summary.refuse(format!("explicit_refuse_global: {} ({})", r.name, gname));
                global_actions.push(None);
            }
            Some(r) => global_actions.push(Some(r.action)),
            None => {
                if rules.strict {
                    summary.refuse(format!("unruled_in_global: {gname}"));
                }
                global_actions.push(None);
            }
        }
    }

    // Propagate active_exts transitively through any `["x", dep]` inside key steps of active ext paths
    // and inside `noop_deltas`.
    fn collect_x_deps(j: &Value, out: &mut Vec<usize>) {
        if let Some(a) = j.as_array() {
            if a.first().and_then(Value::as_str) == Some("x") {
                if let Some(idx) = a.get(1).and_then(Value::as_u64) {
                    out.push(idx as usize);
                }
                return;
            }
            for item in a {
                collect_x_deps(item, out);
            }
        }
    }
    if let Some(nd) = doc["noop_deltas"].as_array() {
        let mut nd_deps = Vec::new();
        for row in nd {
            collect_x_deps(row, &mut nd_deps);
        }
        for dep in nd_deps {
            active_exts.insert(dep);
        }
    }
    let mut dep_q: Vec<usize> = active_exts.iter().copied().collect();
    while let Some(idx) = dep_q.pop() {
        if let Some(row) = ext_rows.get(idx) {
            if let Some(steps) = row["p"].as_array() {
                let mut found_deps = Vec::new();
                for step in steps {
                    collect_x_deps(step, &mut found_deps);
                }
                for dep in found_deps {
                    if active_exts.insert(dep) {
                        dep_q.push(dep);
                    }
                }
            }
            if let Some(eext) = row.get("coa").and_then(|c| c.get("element_ext")).and_then(Value::as_u64) {
                let dep = eext as usize;
                if active_exts.insert(dep) {
                    dep_q.push(dep);
                }
            }
        }
    }

    // 3. Resolve all ext rows (iteratively, since element keys can depend on earlier exts).
    inst.exts = vec![Val::null(); ext_rows.len()];
    for (&i, &lid) in &*inst.cached_pure_lists.borrow() {
        if i < inst.exts.len() && cx.frame.lists().is_live(lid) {
            inst.exts[i] = Val { tag: LIST, data: lid };
        }
    }
    loop {
        let mut progress = false;
        for (i, row) in ext_rows.iter().enumerate() {
            if inst.exts[i].tag != 0 {
                continue;
            }
            let v = inst.resolve(row, anchors, globals);
            if v.tag != 0 {
                inst.exts[i] = v;
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }

    // 4a. First scan unresolved active_exts with COA descriptors so we know which DM singletons
    // (areas, materials, shared_particles, elements) are pending creation during `prepare`.
    let mut pending_coa_prefixes: Vec<Vec<Value>> = Vec::new();
    let mut coa_handled: HashSet<usize> = HashSet::new();
    for &i in &active_exts {
        let Some(row) = ext_rows.get(i) else { continue };
        if row.get("copy").is_some() || inst.exts[i].tag != 0 {
            continue;
        }
        let path = path_text(cx, row);
        let is_z = z_indexed_exts.contains(&i) && is_trailing_z_index(row, origin_z);
        if is_z {
            continue;
        }
        if rules.strict && row["i"].as_bool() == Some(true) && !rules.positional_allowed(&path) {
            continue;
        }
        if let Some(coa) = row.get("coa") {
            match coa["kind"].as_str() {
                Some("static_global") => {
                    summary.auto_static_globals += 1;
                    coa_handled.insert(i);
                }
                Some("cache_list") | Some("pure_list") => {
                    summary.auto_cache_entries += 1;
                    coa_handled.insert(i);
                }
                Some("human_npc_singleton") => {
                    if let Some(cname) = coa["class_name"].as_str() {
                        summary.missing_human_npc_singletons.insert(cname.to_owned());
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_human_npc_singleton: {cname}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("area_singleton") => {
                    if let Some(cname) = coa["class_name"].as_str() {
                        summary.missing_areas.insert(cname.to_owned());
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_area_singleton: {cname}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("material_type") => {
                    if let Some(cname) = coa["class_name"].as_str() {
                        summary.missing_materials.insert(cname.to_owned());
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_material_singleton: {cname}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("material_combo") => {
                    if let Some(key) = coa["key"].as_str() {
                        summary
                            .missing_material_combos
                            .entry(key.to_owned())
                            .or_insert_with(|| json!({"key": key, "entries": coa["entries"]}));
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_material_combo: {key}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("fantasy_affixes") => {
                    summary.missing_fantasy_affixes = true;
                    if let Some(steps) = row["p"].as_array() {
                        pending_coa_prefixes.push(steps.clone());
                    }
                    if !allow_dm_coa_pending && rules.strict {
                        summary.refuse("missing_fantasy_affixes");
                    }
                    coa_handled.insert(i);
                }
                Some("orion_events") => {
                    summary.missing_orion_events = true;
                    if let Some(steps) = row["p"].as_array() {
                        pending_coa_prefixes.push(steps.clone());
                    }
                    if !allow_dm_coa_pending && rules.strict {
                        summary.refuse("missing_orion_events");
                    }
                    coa_handled.insert(i);
                }
                Some("chameleon_outfits") => {
                    summary.missing_chameleon_outfits = true;
                    if let Some(steps) = row["p"].as_array() {
                        pending_coa_prefixes.push(steps.clone());
                    }
                    if !allow_dm_coa_pending && rules.strict {
                        summary.refuse("missing_chameleon_outfits");
                    }
                    coa_handled.insert(i);
                }
                Some("rpd_pipe_recipes") => {
                    summary.missing_rpd_pipe_recipes = true;
                    if let Some(steps) = row["p"].as_array() {
                        pending_coa_prefixes.push(steps.clone());
                    }
                    if !allow_dm_coa_pending && rules.strict {
                        summary.refuse("missing_rpd_pipe_recipes");
                    }
                    coa_handled.insert(i);
                }
                Some("radio_frequency") => {
                    if let Some(freq) = coa["freq"].as_str() {
                        summary.missing_radio_frequencies.insert(freq.to_owned());
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_radio_frequency: {freq}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("immerse_overlay") => {
                    if let Some(okey) = coa["overlay_key"].as_str()
                        && let Some(eext) = coa["element_ext"].as_u64()
                    {
                        let elem_val = inst.exts.get(eext as usize).copied().unwrap_or_else(Val::null);
                        if elem_val.tag == OBJ {
                            let ekey_json = ext_rows
                                .get(eext as usize)
                                .and_then(|er| er.get("coa"))
                                .and_then(|ec| ec.get("key"))
                                .and_then(|kv| {
                                    inst.key_deps_ready(kv).then(|| {
                                        let v = inst.val(kv);
                                        if matches!(v.tag, 0x06 | 0x0d) {
                                            Value::String(cx.vm.string_of(v.data))
                                        } else {
                                            Value::Null
                                        }
                                    })
                                });
                            summary
                                .missing_immerse_overlays
                                .push((elem_val, okey.to_owned(), ekey_json));
                        } else {
                            // Parent /datum/element/immerse is being created in this COA round;
                            // request a follow-up COA round once the element is populated.
                            summary.pending_immerse_overlays += 1;
                        }
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_immerse_overlay: {okey}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("shared_particle") => {
                    if let Some(key) = coa["key"].as_str() {
                        let need_pool = coa["pool_idx"].as_u64().unwrap_or(0) + 1;
                        let entry = summary
                            .missing_shared_particles
                            .entry(key.to_owned())
                            .or_insert_with(|| {
                                json!({
                                    "key": key,
                                    "particle_type": coa["particle_type"],
                                    "particle_flags": coa["particle_flags"],
                                    "pool_size": need_pool,
                                })
                            });
                        if let Some(cur) = entry["pool_size"].as_u64()
                            && need_pool > cur
                        {
                            entry["pool_size"] = json!(need_pool);
                        }
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_shared_particle: {key}"));
                        }
                        coa_handled.insert(i);
                    }
                }
                Some("element") => {
                    if let Some(cname) = coa["class_name"].as_str() {
                        let key_ready = inst.key_deps_ready(&coa["key"]);
                        let live_key = if key_ready {
                            let kv = inst.val(&coa["key"]);
                            if matches!(kv.tag, 0x06 | 0x0d) {
                                Some(Value::String(cx.vm.string_of(kv.data)))
                            } else if kv.tag == 0x20 {
                                Some(json!({"type": class_name(cx, kv.data)}))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        summary.missing_elements.push(json!({
                            "ext": i,
                            "class": cname,
                            "key": live_key,
                            "key_pending_static": !key_ready,
                        }));
                        if let Some(steps) = row["p"].as_array() {
                            pending_coa_prefixes.push(steps.clone());
                        }
                        if !allow_dm_coa_pending && rules.strict {
                            summary.refuse(format!("missing_element_singleton: {cname} ({path})"));
                        }
                        coa_handled.insert(i);
                    }
                }
                _ => {}
            }
        }
    }

    let is_under_pending_coa = |steps: &[Value]| -> bool {
        allow_dm_coa_pending
            && pending_coa_prefixes
                .iter()
                .any(|pref| steps.len() > pref.len() && steps[..pref.len()] == pref[..])
    };

    // 4b. Validate every active ext row: positional paths, z-indexed parents, pending COA children,
    // auto-vivifiable lazy in_list containers, and unresolved exts.
    for &i in &active_exts {
        let Some(row) = ext_rows.get(i) else { continue };
        if row.get("copy").is_some() || coa_handled.contains(&i) {
            continue;
        }
        let path = path_text(cx, row);
        let is_z = z_indexed_exts.contains(&i) && is_trailing_z_index(row, origin_z);

        if rules.strict && row["i"].as_bool() == Some(true) && !is_z && !rules.positional_allowed(&path) {
            let what = row["c"]
                .as_u64()
                .map(|c| class_name(cx, c as u32))
                .unwrap_or_else(|| "<list>".to_string());
            summary.refuse(format!("positional_ext: {path} ({what})"));
            continue;
        }

        if is_z {
            if let Some(steps) = row["p"].as_array() {
                let parent = inst.resolve_steps(&steps[..steps.len() - 1], anchors, globals);
                if parent.tag != LIST && !is_under_pending_coa(steps) {
                    summary.refuse(format!("unresolved_z_parent: {path}"));
                }
            }
            continue;
        }

        if inst.exts[i].tag != 0 {
            continue;
        }

        if let Some(steps) = row["p"].as_array() {
            // Child of a DM singleton about to be constructed in prepare (e.g. element.beauty_counter, decal.pic.color).
            if is_under_pending_coa(steps) {
                continue;
            }
            // Auto-vivifiable lazy container for a ruled in_list (global null list, parent_list[key], or parent_obj.field).
            if in_list_rule_exts.contains(&i) && row["c"].is_null() && row["icon"].as_bool() != Some(true) {
                let can_vivify = match steps.last().and_then(Value::as_array).and_then(|s| s.first()).and_then(Value::as_str) {
                    Some("g") if steps.len() == 1 => {
                        let slot = steps[0].get(2).and_then(Value::as_u64).map(|n| n as usize)
                            .or_else(|| steps[0].get(1).and_then(Value::as_str).and_then(|name| globals.get(name).copied()));
                        slot.is_some_and(|s| cx.frame.world.globals.borrow().get(s).is_some_and(|v| v.tag == 0))
                    }
                    Some("k") if steps.len() >= 2 => {
                        let key_ok = steps.last().and_then(|s| s.get(1)).is_some_and(|k| inst.key_deps_ready(k));
                        let parent = inst.resolve_steps(&steps[..steps.len() - 1], anchors, globals);
                        key_ok && parent.tag == LIST
                    }
                    Some("f") if steps.len() >= 2 => {
                        let parent = inst.resolve_steps(&steps[..steps.len() - 1], anchors, globals);
                        parent.tag == OBJ
                    }
                    _ => false,
                };
                if can_vivify {
                    auto_vivify_exts.insert(i);
                    continue;
                }
            }
        }

        if rules.strict {
            let what = row["c"]
                .as_u64()
                .map(|c| class_name(cx, c as u32))
                .unwrap_or_else(|| "<list>".to_string());
            summary.refuse(format!("unresolved_ext: {what} at {path}"));
        }
    }

    // 5. Pre-flight conflict check on `in_fields` (`SetIfEmpty`), `in_lists` (assoc keys that do
    // not depend on newly-created objects), and `in_globals` (`SetIfEmpty`).
    if rules.strict {
        let heap = cx.frame.heap();
        let lists = cx.frame.lists();
        for (idx, row) in in_fields.iter().enumerate() {
            let Some(action) = field_actions[idx] else { continue };
            if action != RuleAction::SetIfEmpty {
                continue;
            }
            let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
            let holder = inst.exts.get(at).copied().unwrap_or_else(Val::null);
            if holder.tag != OBJ {
                continue;
            }
            let Some(field) = inst.field(&row[1]) else { continue };
            if let Some(cur) = heap.own(holder.data, field)
                && cur.tag != 0
            {
                let path = ext_rows.get(at).map_or_else(String::new, |r| path_text(cx, r));
                summary.refuse(format!("conflict_in_field: {path}.{}", cx.vm.string_of(field)));
            }
        }
        for (idx, row) in in_lists.iter().enumerate() {
            let Some((action, _)) = list_actions[idx] else { continue };
            if matches!(
                action,
                RuleAction::SkipSemantic
                    | RuleAction::MergeAssocList
                    | RuleAction::KeepIfPresent
                    | RuleAction::ZIndexedAppend { .. }
            ) {
                continue;
            }
            let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
            let holder = inst.exts.get(at).copied().unwrap_or_else(Val::null);
            if holder.tag != LIST {
                continue;
            }
            let entries = row[1].as_array().unwrap_or(&empty);
            for entry in entries {
                if entry[0].as_str() != Some("a") {
                    continue;
                }
                // Only static/ext keys can collide with existing live entries (new owned objects
                // or lists cannot already exist in the live world).
                let key_is_new = entry[1]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .is_some_and(|t| matches!(t, "o" | "l" | "r"));
                if key_is_new || !inst.key_deps_ready(&entry[1]) {
                    continue;
                }
                let k = inst.val(&entry[1]);
                if let Some(cur) = lists.get(holder.data, k)
                    && cur.tag != 0
                {
                    let path = ext_rows.get(at).map_or_else(String::new, |r| path_text(cx, r));
                    let kstr = cx.vm.render_val(&k);
                    summary.refuse(format!("conflict_in_list: {path}[{kstr}]"));
                }
            }
        }
        for (idx, row) in in_globals.iter().enumerate() {
            let Some(action) = global_actions[idx] else { continue };
            if action != RuleAction::SetIfEmpty {
                continue;
            }
            if let Some(slot) = row[1].as_u64()
                && let Some(&cur) = cx.frame.world.globals.borrow().get(slot as usize)
                && cur.tag != 0
            {
                summary.refuse(format!("conflict_in_global: {}", row[0].as_str().unwrap_or("?")));
            }
        }
    }

    (
        summary,
        field_actions,
        list_actions,
        listen_actions,
        sig_proc_actions,
        global_actions,
        z_indexed_exts,
        auto_vivify_exts,
    )
}

fn new_inst<'c, 'v, 'a>(
    cx: &'c BridgeCx<'v, 'a>,
    doc: &'c Value,
    planes: Vec<(i32, i32, i32)>,
    stale_tokens: Vec<String>,
    cached_pure_lists: Rc<RefCell<HashMap<usize, u32>>>,
) -> Inst<'c, 'v, 'a> {
    let empty = Vec::new();
    let len_of = |key: &str| doc[key].as_array().unwrap_or(&empty).len();
    Inst {
        cx,
        doc,
        planes,
        strings: vec![None; len_of("strings")],
        objs: vec![NONE; len_of("objs")],
        lists: vec![NONE; len_of("lists")],
        apps: vec![None; len_of("apps")],
        dyn_res: vec![None; len_of("dyn_res")],
        icon_pixels: vec![None; len_of("icon_pixels")],
        gens: vec![None; len_of("gens")],
        stale_tokens,
        cached_pure_lists,
        exts: Vec::new(),
        problems: BTreeMap::new(),
    }
}

/// Extract the sequence of `/turf` class IDs from a turf's `baseturfs` field (bare typepath or list).
fn extract_baseturf_classes(cx: &BridgeCx, val: Val) -> Vec<u32> {
    match val.tag {
        0x0a | 0x20 => vec![val.data],
        LIST if val.data != NONE && cx.frame.lists().is_live(val.data) => {
            cx.frame.lists().with_positions(val.data, |items| {
                items
                    .iter()
                    .filter(|v| matches!(v.tag, 0x0a | 0x20))
                    .map(|v| v.data)
                    .collect()
            })
        }
        _ => Vec::new(),
    }
}

fn is_closed_turf_class(cx: &BridgeCx, class: u32) -> bool {
    super::rules::class_matches(&class_name(cx, class), "/turf/closed")
}

fn is_blacklisted_baseturf(cx: &BridgeCx, class: u32) -> bool {
    let cname = class_name(cx, class);
    super::rules::class_matches(&cname, "/turf/open/space")
        || super::rules::class_matches(&cname, "/turf/baseturf_bottom")
}

fn doc_class_vec(doc: &Value, key: &str) -> Vec<u32> {
    doc[key]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_u64().map(|n| n as u32)).collect())
        .unwrap_or_default()
}

/// Intern a baseturf class chain in `GLOB.string_lists[paths.join("-")]`, matching
/// `code/__HELPERS/string_lists.dm:baseturfs_string_list()`.
fn intern_baseturfs_list(cx: &BridgeCx, globals: &HashMap<String, usize>, classes: &[u32]) -> Val {
    let lists = cx.frame.lists();
    let vals: Vec<Val> = classes
        .iter()
        .map(|&c| Val {
            tag: cx.frame.world.class_tags.get(c as usize).copied().unwrap_or(0x0a),
            data: c,
        })
        .collect();
    if let Some(&sl_slot) = globals.get("string_lists") {
        let sl_val = cx.frame.world.globals.borrow().get(sl_slot).copied().unwrap_or_else(Val::null);
        if sl_val.tag == LIST && sl_val.data != NONE && lists.is_live(sl_val.data) {
            let key_str: String = classes
                .iter()
                .map(|&c| class_name(cx, c))
                .collect::<Vec<_>>()
                .join("-");
            let key_val = api::make_text(cx, &key_str);
            if let Some(existing) = lists.get(sl_val.data, key_val)
                && existing.tag == LIST
                && existing.data != NONE
                && lists.is_live(existing.data)
            {
                return existing;
            }
            let lid = lists.create(vals, false);
            let lv = Val { tag: LIST, data: lid };
            lists.set(sl_val.data, key_val, lv);
            return lv;
        }
    }
    Val { tag: LIST, data: lists.create(vals, false) }
}

/// Rebase a captured turf's `baseturfs` list from the builder scratch pad's prefix onto the live
/// turf's ground stack (`old_bt` + `old_class` when open), preserving `baseturf_helper` bottom
/// inserts and explicit `.dmm` overrides identically to normal `load_on_top()`.
pub(super) fn rebase_baseturfs_val(
    cx: &BridgeCx,
    globals: &HashMap<String, usize>,
    old_class: Option<u32>,
    old_bt: Val,
    cap_bt: Val,
    pad_prefix: &[u32],
    is_noop: bool,
) -> Val {
    let lists = cx.frame.lists();
    if pad_prefix.is_empty() || cap_bt.tag != LIST || cap_bt.data == NONE || !lists.is_live(cap_bt.data) {
        return cap_bt;
    }
    let cap_classes = extract_baseturf_classes(cx, cap_bt);
    if cap_classes.len() < pad_prefix.len() {
        return cap_bt;
    }
    let Some(k) = (0..=cap_classes.len() - pad_prefix.len())
        .find(|&pos| cap_classes[pos..pos + pad_prefix.len()] == *pad_prefix)
    else {
        return cap_bt;
    };
    let mut live_prefix = extract_baseturf_classes(cx, old_bt);
    if !is_noop
        && let Some(oc) = old_class
        && !is_closed_turf_class(cx, oc)
    {
        live_prefix.push(oc);
    }
    if live_prefix.is_empty() {
        return cap_bt;
    }
    let suffix = &cap_classes[k + pad_prefix.len()..];
    let mut out = Vec::with_capacity(k + live_prefix.len() + suffix.len());
    if k == 0 {
        out.extend_from_slice(&live_prefix);
        out.extend_from_slice(suffix);
    } else {
        // A baseturf_helper stripped blacklisted space/baseturf_bottom and prepended `head` at bottom.
        let filtered_live: Vec<u32> = live_prefix
            .into_iter()
            .filter(|&c| !is_blacklisted_baseturf(cx, c))
            .collect();
        if !filtered_live.is_empty() && filtered_live[0] == cap_classes[k - 1] {
            out.extend_from_slice(&filtered_live);
        } else {
            out.extend_from_slice(&cap_classes[..k]);
            out.extend_from_slice(&filtered_live);
        }
        out.extend_from_slice(suffix);
    }
    if out == cap_classes {
        return cap_bt;
    }
    intern_baseturfs_list(cx, globals, &out)
}

/// Merge a captured assoc-list-of-lists field (such as `/datum/radio_frequency.devices`) into an
/// existing live list without clobbering existing buckets under the same key.
fn merge_assoc_list_field(cx: &BridgeCx, cur_id: u32, src_id: u32) {
    let lists = cx.frame.lists();
    let items = lists.with_positions(src_id, <[Val]>::to_vec);
    for k in items {
        if let Some(val) = lists.get(src_id, k) {
            match lists.get(cur_id, k) {
                Some(existing) if existing == val => {}
                Some(existing) if existing.tag == LIST && val.tag == LIST => {
                    let inner = lists.with_positions(val.data, <[Val]>::to_vec);
                    lists.append(existing.data, &inner, &lists.values_of(val.data));
                }
                Some(existing) if existing.tag != 0 => {}
                _ => {
                    lists.set(cur_id, k, val);
                }
            }
        } else {
            lists.append(cur_id, &[k], &[]);
        }
    }
}

/// Write a global variable slot with full refcount and dirty-guard barriers.
fn set_global_tracked(cx: &BridgeCx, slot: usize, value: Val) -> bool {
    let world = &cx.frame.world;
    let old = {
        let mut globs = world.globals.borrow_mut();
        let Some(cell) = globs.get_mut(slot) else { return false };
        let prev = *cell;
        *cell = value;
        prev
    };
    crate::runtime::refcount::counted::track_replace(&world.ref_counts, Some(old), Some(value));
    crate::runtime::refcount::RefCounts::guard_dirty_global(&world.ref_counts, slot);
    true
}

fn apply_coa_new_elements(inst: &mut Inst, coa_new_elements: &HashSet<u32>) {
    if coa_new_elements.is_empty() {
        return;
    }
    let empty = Vec::new();
    let ext_rows = inst.doc["ext"].as_array().unwrap_or(&empty);
    let heap = inst.cx.frame.heap();
    let lists = inst.cx.frame.lists();
    for (i, row) in ext_rows.iter().enumerate() {
        let v = inst.exts.get(i).copied().unwrap_or_else(Val::null);
        if v.tag != OBJ || !coa_new_elements.contains(&v.data) {
            continue;
        }
        if let Some(coa) = row.get("coa")
            && coa["kind"].as_str() == Some("element")
            && let Some(cfgs) = coa["fields"].as_array()
        {
            for pair in cfgs {
                if let Some(fid) = inst.field(&pair[0]) {
                    // Never replace an already-live list field (keeps inst.exts in sync if called after prep2).
                    if heap.own(v.data, fid).is_some_and(|cur| cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data)) {
                        continue;
                    }
                    let fv = inst.decode_coa_val(&pair[1]);
                    heap.set(v.data, fid, fv);
                }
            }
        }
    }
}

fn resolve_compiled_rules(cx: &BridgeCx, spec: &[(String, Val)]) -> Result<Arc<CompiledRules>, String> {
    let has_inline_rules = spec.iter().any(|(k, _)| matches!(k.as_str(), "rules" | "allow_positional" | "strict"));
    if !has_inline_rules {
        if let Some(cached) = cx.vm.engine.handover.compiled_rules.borrow().as_ref() {
            return Ok(Arc::clone(cached));
        }
    }
    let rules = RuleSet::parse(cx, spec)?;
    let time_fields: HashSet<u32> = text_list(cx, spec, "time_fields")
        .iter()
        .flat_map(|n| cx.vm.string_ids(n))
        .collect();
    let skip_fields: HashSet<u32> = text_list(cx, spec, "skip_fields")
        .iter()
        .flat_map(|n| cx.vm.string_ids(n))
        .collect();
    Ok(Arc::new(CompiledRules { rules, time_fields, skip_fields }))
}

fn fixup_one_lighting_object_layer(
    cx: &BridgeCx,
    id: u32,
    affected_id: u32,
    underlay_id: u32,
    layer_id: u32,
    underlays_id: u32,
    target_layer: Val,
) {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let Some(turf_v) = heap.own(id, affected_id) else { return };
    if turf_v.tag != OBJ || !is_tile(turf_v.data) {
        return;
    }
    let Some(mask_v) = heap.own(id, underlay_id) else { return };
    if mask_v.tag != OBJ || is_tile(mask_v.data) {
        return;
    }
    let tid = turf_v.data;
    let underlays_list = heap
        .get(tid, underlays_id)
        .filter(|v| v.tag == LIST && v.data != NONE && lists.is_live(v.data))
        .map(|v| v.data);
    if let Some(ulist) = underlays_list
        && cx.vm.overlay_list_owner(ulist) == Some((tid, true))
    {
        let _ = cx.vm.overlay_list_method("Remove", ulist, &[mask_v], cx.frame);
    }
    let mut mf = cx.vm.standalone_frame(mask_v, cx.depth);
    mf.set_cache(mask_v);
    let _ = cx.vm.assign(&mut mf, Var::Field(layer_id), target_layer, cx.depth);
    if let Some(ulist) = underlays_list
        && cx.vm.overlay_list_owner(ulist) == Some((tid, true))
    {
        let _ = cx.vm.overlay_list_method("Add", ulist, &[mask_v], cx.frame);
    }
}

/// Rewrite installed `/datum/lighting_object.current_underlay.layer` (and its matching turf
/// underlay entry) when a ruin captured on `origin_z` is installed onto a different `target_z`.
fn fixup_lighting_object_layers(cx: &BridgeCx, objs: &[u32], origin_z: i32, target_z: i32) {
    if origin_z == target_z || target_z < 1 {
        return;
    }
    let Some(affected_id) = cx.vm.string_ids("affected_turf").first().copied() else { return };
    let Some(underlay_id) = cx.vm.string_ids("current_underlay").first().copied() else { return };
    let Some(layer_id) = cx.vm.string_ids("layer").first().copied() else { return };
    let underlays_id = cx.vm.special_list_ids()[1];
    let target_layer = Val::num((target_z as f32) * 0.01);
    let heap = cx.frame.heap();
    for &id in objs {
        if id == NONE || is_tile(id) {
            continue;
        }
        let Some(class) = heap.class_of(id) else { continue };
        if (cx.vm.engine.handover.semantic_mask_for(cx, class) & SEM_LIGHTING_OBJECT) == 0 {
            continue;
        }
        fixup_one_lighting_object_layer(cx, id, affected_id, underlay_id, layer_id, underlays_id, target_layer);
    }
}

/// `rd_ho_prepare(spec)`: parse & cache capture, run full fail-closed validation, materialize
/// any pure-constant `static_global` needed to spell missing element keys (ONLY when zero
/// non-singleton refusals exist), and report refusals + missing DM singletons.
pub(super) fn prepare(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let (area, spec) = super::area_of(cx, args[0])?;
    let text = |name: &str| {
        spec.iter()
            .find(|(k, _)| k == name)
            .filter(|(_, v)| v.tag == 0x06)
            .map(|(_, v)| cx.vm.string_of(v.data))
    };
    let file = text("file").ok_or("spec needs file")?;
    let compiled = resolve_compiled_rules(cx, &spec)?;
    let rules = &compiled.rules;
    let anchors = parse_anchors(cx, &spec)?;
    let coa_new_elements: HashSet<u32> = spec
        .iter()
        .find(|(k, _)| k == "coa_new_elements")
        .and_then(|(_, v)| api::list_items(cx, *v).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.tag == OBJ)
        .map(|v| v.data)
        .collect();
    let (doc, stale_tokens, pure_lists, bytes_len, read_ms, parse_ms) = load_capture_doc(cx, &file)?;
    let planes = check_header(cx, &doc, &area)?;
    let globals = cx.vm.engine.handover.globals_map(cx);

    let mut inst = new_inst(cx, &doc, planes, stale_tokens, pure_lists);
    let (mut summary, ..) = validate_and_resolve(&mut inst, rules, &anchors, &globals, true);

    if !coa_new_elements.is_empty() {
        apply_coa_new_elements(&mut inst, &coa_new_elements);
        let (s2, ..) = validate_and_resolve(&mut inst, rules, &anchors, &globals, true);
        summary = s2;
    }

    // If there are zero refusals AND some missing elements depend on an uninitialized pure-constant
    // `static_global` or `cache_list` (e.g. `string_list(...)`), materialize those safe pure
    // constants now and re-compute element keys so DM can construct the missing elements before
    // calling `rd_ho_install`.
    if !summary.has_refusals()
        && (summary.auto_static_globals > 0 || summary.auto_cache_entries > 0)
        && summary.missing_elements.iter().any(|e| e["key_pending_static"] == true)
    {
        materialize_auto_coa(&mut inst, &anchors, &globals);
        let (s2, ..) = validate_and_resolve(&mut inst, rules, &anchors, &globals, true);
        summary = s2;
    }

    let mut out = summary.to_json();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("bytes".into(), json!(bytes_len));
        obj.insert("ms".into(), json!({"read": read_ms, "parse": parse_ms, "total": ms(started)}));
    }
    let s = serde_json::to_string(&out).map_err(|e| e.to_string())?;
    Ok(BridgeOut::Value(api::make_text(cx, &s)))
}

/// Materialize pure-constant `static_global` and `cache_list` COA singletons into the live world.
fn materialize_auto_coa(
    inst: &mut Inst,
    anchors: &HashMap<String, Val>,
    globals: &HashMap<String, usize>,
) {
    let empty = Vec::new();
    let ext_rows = inst.doc["ext"].as_array().unwrap_or(&empty);
    let lists = inst.cx.frame.lists();

    // Pass 0: pure_list entries (e.g. decal.pic.color referenced by element key) cached per capture.
    for (i, row) in ext_rows.iter().enumerate() {
        if inst.exts[i].tag != 0 {
            continue;
        }
        let Some(coa) = row.get("coa") else { continue };
        if coa["kind"].as_str() == Some("pure_list") {
            let existing = inst
                .cached_pure_lists
                .borrow()
                .get(&i)
                .copied()
                .filter(|&lid| lists.is_live(lid))
                .map(|lid| Val { tag: LIST, data: lid });
            let lv = existing.unwrap_or_else(|| {
                let fresh = inst.decode_pure_list(&coa["val"]);
                inst.cached_pure_lists.borrow_mut().insert(i, fresh.data);
                fresh
            });
            inst.exts[i] = lv;
        }
    }

    // Pass 1: pure-data static_global slots that are currently null.
    for (i, row) in ext_rows.iter().enumerate() {
        if inst.exts[i].tag != 0 {
            continue;
        }
        let Some(coa) = row.get("coa") else { continue };
        if coa["kind"].as_str() == Some("static_global")
            && let Some(slot) = coa["slot"].as_u64()
        {
            let cur = inst.cx.frame.world.globals.borrow().get(slot as usize).copied().unwrap_or_else(Val::null);
            if cur.tag == 0 {
                let raw = &coa["val"];
                let val = if raw.as_array().and_then(|a| a.first()).and_then(Value::as_str).is_some() {
                    inst.decode_coa_val(raw)
                } else {
                    inst.decode_pure_list(raw)
                };
                if val.tag != 0 && set_global_tracked(inst.cx, slot as usize, val) {
                    inst.exts[i] = val;
                }
            }
        }
    }

    // Pass 2: cache_list entries (SSspatial_grid.spatial_grid_categories + interned pure-value global caches).
    // Process shorter paths first and auto-create intermediate nested containers (e.g. GLOB.typelists[type]).
    let mut cache_indices: Vec<(usize, usize)> = ext_rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            if inst.exts[i].tag == 0
                && row.get("coa").and_then(|c| c["kind"].as_str()) == Some("cache_list")
                && let Some(steps) = row["p"].as_array()
                && steps.len() >= 2
            {
                Some((steps.len(), i))
            } else {
                None
            }
        })
        .collect();
    cache_indices.sort_unstable();
    for (_, i) in cache_indices {
        let row = &ext_rows[i];
        let Some(coa) = row.get("coa") else { continue };
        let Some(steps) = row["p"].as_array() else { continue };
        let mut parent = inst.resolve_steps(&steps[..steps.len() - 1], anchors, globals);
        if parent.tag != LIST
            && steps.len() == 3
            && steps[1].as_array().and_then(|a| a.first()).and_then(Value::as_str) == Some("k")
        {
            let gp = inst.resolve_steps(&steps[..1], anchors, globals);
            if gp.tag == LIST
                && let Some(mid_k) = steps[1].as_array().and_then(|a| a.get(1))
                && inst.key_deps_ready(mid_k)
            {
                let mk = inst.val(mid_k);
                parent = lists.get(gp.data, mk).filter(|v| v.tag == LIST).unwrap_or_else(|| {
                    let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                    lists.set(gp.data, mk, fresh);
                    fresh
                });
            }
        }
        if parent.tag == LIST && inst.key_deps_ready(&coa["key"]) {
            let k = inst.val(&coa["key"]);
            let existing = lists.get(parent.data, k).filter(|v| v.tag == LIST);
            let v = existing.unwrap_or_else(|| {
                let lv = if let Some(val_spec) = coa.get("val") {
                    inst.decode_pure_list(val_spec)
                } else {
                    Val { tag: LIST, data: lists.create(Vec::new(), false) }
                };
                lists.set(parent.data, k, lv);
                lv
            });
            inst.exts[i] = v;
        }
    }
}

/// Apply a single signal registration onto `target._listen_lookup[sig]` using DM's exact 0/1/N
/// representation (`code/datums/signals.dm:48-53`).
fn apply_listen_merge(cx: &BridgeCx, target: u32, listen_lookup_id: u32, sig: Val, listener: Val) {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let lookup_id = match heap.own(target, listen_lookup_id) {
        Some(v) if v.tag == LIST && v.data != NONE && lists.is_live(v.data) => v.data,
        _ => {
            let l = lists.create(Vec::new(), false);
            heap.set(target, listen_lookup_id, Val { tag: LIST, data: l });
            l
        }
    };
    match lists.get(lookup_id, sig) {
        None => {
            lists.set(lookup_id, sig, listener);
        }
        Some(cur) if cur.tag == 0 => {
            lists.set(lookup_id, sig, listener);
        }
        Some(cur) if cur == listener => {}
        Some(cur) if cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data) => {
            let exists = lists.with_positions(cur.data, |items| items.contains(&listener));
            if !exists {
                lists.append(cur.data, &[listener], &[]);
            }
        }
        Some(cur) => {
            let promoted = lists.create(vec![cur, listener], false);
            lists.set(lookup_id, sig, Val { tag: LIST, data: promoted });
        }
    }
}

/// Apply `_signal_procs[target][sig] = proc` on an outside listener.
fn apply_sig_procs_merge(
    cx: &BridgeCx,
    listener: u32,
    signal_procs_id: u32,
    target: Val,
    pairs: &[(Val, Val)],
) {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let procs_id = match heap.own(listener, signal_procs_id) {
        Some(v) if v.tag == LIST && v.data != NONE && lists.is_live(v.data) => v.data,
        _ => {
            let l = lists.create(Vec::new(), false);
            heap.set(listener, signal_procs_id, Val { tag: LIST, data: l });
            l
        }
    };
    let tp_id = match lists.get(procs_id, target) {
        Some(v) if v.tag == LIST && v.data != NONE && lists.is_live(v.data) => v.data,
        _ => {
            let l = lists.create(Vec::new(), false);
            lists.set(procs_id, target, Val { tag: LIST, data: l });
            l
        }
    };
    for &(sig, proc_val) in pairs {
        lists.set(tp_id, sig, proc_val);
    }
}

/// Ensure a z-level indexed outer list has a sublist at `target_z - 1` and return its list id.
fn ensure_z_sublist(cx: &BridgeCx, outer_list: u32, target_z: i32) -> Option<u32> {
    if target_z < 1 {
        return None;
    }
    let lists = cx.frame.lists();
    let wanted_len = target_z as usize;
    let cur_len = lists.len(outer_list);
    if cur_len < wanted_len {
        let mut pad = Vec::with_capacity(wanted_len - cur_len);
        for _ in cur_len..wanted_len {
            pad.push(Val { tag: LIST, data: lists.create(Vec::new(), false) });
        }
        lists.append(outer_list, &pad, &[]);
    }
    let idx = wanted_len - 1;
    let cur = lists.with_positions(outer_list, |items| items.get(idx).copied()).unwrap_or_else(Val::null);
    if cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data) {
        return Some(cur.data);
    }
    let fresh = lists.create(Vec::new(), false);
    let mut items = lists.with_positions(outer_list, <[Val]>::to_vec);
    if idx < items.len() {
        items[idx] = Val { tag: LIST, data: fresh };
        lists.replace_items(outer_list, items);
        return Some(fresh);
    }
    None
}

/// `rd_ho_install(spec)`: fail-closed install of a captured ruin.
pub(super) fn install(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let (area, spec) = super::area_of(cx, args[0])?;
    let text = |name: &str| {
        spec.iter()
            .find(|(k, _)| k == name)
            .filter(|(_, v)| v.tag == 0x06)
            .map(|(_, v)| cx.vm.string_of(v.data))
    };
    let file = text("file").ok_or("spec needs file")?;
    let now = spec.iter().find(|(k, _)| k == "time").map_or(0.0, |(_, v)| f64::from(v.as_f32()));
    let compiled = resolve_compiled_rules(cx, &spec)?;
    let rules = &compiled.rules;
    let inline_time = spec.iter().any(|(k, _)| k == "time_fields");
    let inline_skip = spec.iter().any(|(k, _)| k == "skip_fields");
    let owned_time: HashSet<u32> = if inline_time {
        text_list(cx, &spec, "time_fields").iter().flat_map(|n| cx.vm.string_ids(n)).collect()
    } else {
        HashSet::new()
    };
    let owned_skip: HashSet<u32> = if inline_skip {
        text_list(cx, &spec, "skip_fields").iter().flat_map(|n| cx.vm.string_ids(n)).collect()
    } else {
        HashSet::new()
    };
    let time_fields = if inline_time { &owned_time } else { &compiled.time_fields };
    let skip_fields = if inline_skip { &owned_skip } else { &compiled.skip_fields };
    let skip_holders = text_list(cx, &spec, "skip_holders");
    let return_assoc = spec.iter().find(|(k, _)| k == "return_assoc").is_some_and(|(_, v)| v.truthy());
    let area_noop_keep_existing = spec
        .iter()
        .find(|(k, _)| k == "area_noop_keep_existing")
        .is_some_and(|(_, v)| v.truthy());
    let coa_new_elements: HashSet<u32> = spec
        .iter()
        .find(|(k, _)| k == "coa_new_elements")
        .and_then(|(_, v)| api::list_items(cx, *v).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.tag == OBJ)
        .map(|v| v.data)
        .collect();
    let anchors = parse_anchors(cx, &spec)?;

    let (doc, stale_tokens, pure_lists, bytes_len, read_ms, parse_ms) = load_capture_doc(cx, &file)?;
    let planes = check_header(cx, &doc, &area)?;
    let empty = Vec::new();
    let rows = |key: &str| doc[key].as_array().unwrap_or(&empty);
    let objects = rows("objs");
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let f = cx.frame;
    let globals = cx.vm.engine.handover.globals_map(cx);
    let time_shift = (now - doc["time"].as_f64().unwrap_or(0.0)) as f32;

    let mut inst = new_inst(cx, &doc, planes, stale_tokens, pure_lists);

    // 1. Pre-flight fail-closed resolution & rule validation (ZERO mutations if refused!).
    let (mut validation, mut field_actions, mut list_actions, mut listen_actions, mut sig_proc_actions, mut global_actions, mut z_indexed_exts, mut auto_vivify_exts) =
        validate_and_resolve(&mut inst, rules, &anchors, &globals, false);

    // If strict mode passed all checks except auto-materializable static globals / cache lists,
    // materialize them now and re-resolve once before final pre-flight refusal check.
    if !validation.has_refusals()
        && (validation.auto_static_globals > 0 || validation.auto_cache_entries > 0)
    {
        materialize_auto_coa(&mut inst, &anchors, &globals);
        let re = validate_and_resolve(&mut inst, rules, &anchors, &globals, false);
        validation = re.0;
        field_actions = re.1;
        list_actions = re.2;
        listen_actions = re.3;
        sig_proc_actions = re.4;
        global_actions = re.5;
        z_indexed_exts = re.6;
        auto_vivify_exts = re.7;
    }

    if rules.strict && validation.has_refusals() {
        let mut rep = validation.to_json();
        if let Some(m) = rep.as_object_mut() {
            m.insert("label".into(), doc["label"].clone());
            m.insert("bytes".into(), json!(bytes_len));
            m.insert("ms".into(), json!({"read": read_ms, "parse": parse_ms, "total": ms(started)}));
        }
        let text_rep = serde_json::to_string(&rep).map_err(|e| e.to_string())?;
        if return_assoc {
            let refusals_dm: Vec<Val> = validation
                .refusals
                .keys()
                .map(|k| api::make_text(cx, k))
                .collect();
            return Ok(BridgeOut::Value(api::make_assoc(
                cx,
                &[
                    ("ok", api::make_num(0.0)),
                    ("refused", api::make_num(1.0)),
                    ("report", api::make_text(cx, &text_rep)),
                    ("refusals", api::make_list(cx, &refusals_dm)),
                ],
            )));
        }
        return Ok(BridgeOut::Value(api::make_text(cx, &text_rep)));
    }

    // Apply config fields to any newly DM-constructed elements (cold world COA).
    let ext_rows = rows("ext");
    apply_coa_new_elements(&mut inst, &coa_new_elements);

    // Allocate value-copied lists for non-global lists (e.g. old turf underlays) and tally unresolved (legacy mode).
    let mut unresolved: BTreeMap<String, u64> = BTreeMap::new();
    let mut copies: Vec<(u32, &Value)> = Vec::new();
    for (i, row) in ext_rows.iter().enumerate() {
        if inst.exts[i].tag != 0 {
            continue;
        }
        if let Some(copy) = row.get("copy") {
            let id = lists.create(Vec::new(), copy[0].as_u64() == Some(1));
            copies.push((id, copy));
            inst.exts[i] = Val { tag: LIST, data: id };
            continue;
        }
        if z_indexed_exts.contains(&i) || auto_vivify_exts.contains(&i) {
            continue;
        }
        let what = match row["c"].as_u64() {
            Some(class) => class_name(cx, class as u32),
            None if row["icon"].as_bool() == Some(true) => "<icon file made at run time>".to_string(),
            None => "<list>".to_string(),
        };
        *unresolved.entry(what).or_default() += 1;
    }
    let resolved = ms(started);

    // 2. Allocate objects and lists.
    let type_field = cx.vm.type_field;
    let loc_field = f.world.loc_id_spatial;
    let verbs_id = cx.vm.special_list_ids()[2];
    let filters_id = cx.vm.special_list_ids()[3];
    let mut turfs = Vec::new();
    let mut filter_owners_to_link: Vec<(u32, u32)> = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        let Some(class) = o[0].as_u64().map(|c| c as u32) else { continue };
        if let Some(place) = o[1].as_array() {
            let cell = |n: usize| place[n].as_u64().unwrap_or(0);
            let (x, y, z) = inst.planes[cell(0) as usize];
            let id = tile_id((x as u64 + cell(1)) as u16, (y as u64 + cell(2)) as u16, z as u16);
            if heap.class_of(id).is_none() {
                return Err(format!("target turf {x},{y},{z} + {},{} does not exist", cell(1), cell(2)));
            }
            inst.objs[i] = id;
            turfs.push((i, id, class));
            continue;
        }
        let mut kind = inst.val(&o[2]);
        if o[6].as_str() == Some(FILTER_PATH) {
            let detached = o.get(7).and_then(|e| e.get("fd")).and_then(Value::as_bool) == Some(true);
            let made = cx.vm.restore_filter_object(f, vec![(type_field, kind)], detached);
            inst.objs[i] = made.data;
            if let Some(oix) = o.get(7).and_then(|e| e.get("fo")).and_then(Value::as_u64) {
                filter_owners_to_link.push((made.data, oix as u32));
            }
            continue;
        }
        if kind.tag == 0 {
            kind = Val { tag: f.world.class_tags.get(class as usize).copied().unwrap_or(0x20), data: class };
        }
        let id = heap.alloc(class, &[(type_field, kind)]);
        f.world.dir_set.init_image_family(id, class);
        if let Some(path) = o[6].as_str() {
            cx.vm.register_builtin(id, path);
        }
        if matches!(f.world.class_tags.get(class as usize), Some(0x08 | 0x09)) {
            f.world.note_mutation(MapMutation::Created(id));
        }
        inst.objs[i] = id;
    }
    for (i, l) in rows("lists").iter().enumerate() {
        inst.lists[i] = lists.create(Vec::new(), l[0].as_u64() == Some(1));
    }
    let created = ms(started);

    // 3. Turfs take their class and area, retiring stale snapshots/filters/vertical/lighting cleanly.
    let ground_area_name = doc["ground_area"].as_str().unwrap_or("ground_area");
    let ground_area_anchor = anchors.get(ground_area_name).copied();
    let pad_baseturfs_prefix = doc_class_vec(&doc, "pad_baseturfs_prefix");
    let pad_baseturfs_raw = doc_class_vec(&doc, "pad_baseturfs_raw");
    let baseturfs_field_id = cx.vm.string_ids("baseturfs").first().copied();
    let mut old_turf_base: HashMap<u32, (Option<u32>, Val)> = HashMap::with_capacity(turfs.len());
    let mut area_changes: Vec<(u32, Val, Val)> = Vec::new();
    let mut replaced_turfs: Vec<u32> = Vec::with_capacity(turfs.len());
    for &(i, id, class) in &turfs {
        let o = &objects[i];
        let old_area = heap.own(id, loc_field).unwrap_or_else(Val::null);
        let old_class = heap.class_of(id);
        let old_bt = baseturfs_field_id
            .and_then(|fid| heap.get(id, fid))
            .unwrap_or_else(Val::null);
        old_turf_base.insert(id, (old_class, old_bt));
        let mut area_value = Val::null();
        for pair in o[3].as_array().unwrap_or(&empty) {
            if inst.field(&pair[0]) == Some(loc_field) {
                area_value = inst.val(&pair[1]);
            }
        }
        if area_noop_keep_existing
            && ground_area_anchor.is_some()
            && Some(area_value) == ground_area_anchor
            && old_area.tag == OBJ
        {
            area_value = old_area;
        }
        if area_value.tag != OBJ {
            inst.miss("turf without an area");
            continue;
        }
        if let Some(tiles) = cx.vm.world.tiles.as_deref() {
            crate::engine::level::vertical::retire_air(cx.vm, tiles, id);
        }
        cx.vm.appearances.borrow_mut().forget_snapshot(id);
        cx.vm.forget_animation_target(id);
        cx.vm.forget_owned_filters(id);
        cx.vm.world.ref_counts.borrow_mut().forget_finalizer(id);
        cx.vm.vis_forget(id);
        if area_value != old_area {
            set_loc(f, id, area_value);
            if old_area.tag == OBJ {
                area_changes.push((id, old_area, area_value));
            }
        }
        let kind = inst.val(&o[2]);
        heap.replace(id, class, &[(type_field, kind), (loc_field, area_value)]);
        f.world.dir_set.init_image_family(id, class);
        f.world.light_turf_replaced(id);
        f.world.liquid_turf_replaced(id);
        f.world.note_mutation(MapMutation::Visual(id));
        replaced_turfs.push(id);
    }

    // Apply area overrides for template_noop turfs whose area changed.
    for row in rows("area_overrides") {
        let plane = row[0].as_u64().unwrap_or(0) as usize;
        let dx = row[1].as_i64().unwrap_or(0) as i32;
        let dy = row[2].as_i64().unwrap_or(0) as i32;
        let Some(&(px, py, pz)) = inst.planes.get(plane) else { continue };
        let Some(tid) = cx.vm.turf_at(px + dx, py + dy, pz) else { continue };
        let new_area = inst.val(&row[3]);
        let old_area = heap.own(tid, loc_field).unwrap_or_else(Val::null);
        if new_area.tag == OBJ && new_area != old_area {
            set_loc(f, tid, new_area);
            if old_area.tag == OBJ {
                area_changes.push((tid, old_area, new_area));
            }
        }
    }

    // Apply lazy class/proc `var/static/` globals initialized during build (only if still null in live).
    for row in rows("init_static_globals") {
        if let Some(slot) = row[0].as_u64() {
            let slot = slot as usize;
            let is_null = f.world.globals.borrow().get(slot).is_some_and(|v| v.tag == 0);
            if is_null {
                let raw = &row[1];
                let lv = if raw.as_array().and_then(|a| a.first()).and_then(Value::as_str).is_some() {
                    inst.decode_coa_val(raw)
                } else {
                    inst.decode_pure_list(raw)
                };
                if lv.tag != 0 {
                    set_global_tracked(cx, slot, lv);
                }
            }
        }
    }

    // Apply overlay, managed_overlays, baseturfs, dynamic_lumcount, _status_traits, and light deltas
    // added to /turf/template_noop tiles during build.
    if !rows("noop_deltas").is_empty() {
        let overlays_id = cx.vm.special_list_ids()[0];
        let managed_id = cx.vm.string_ids("managed_overlays").first().copied();
        let baseturfs_id = cx.vm.string_ids("baseturfs").first().copied();
        let dyn_lum_id = cx.vm.string_ids("dynamic_lumcount").first().copied();
        let traits_id = cx.vm.string_ids("_status_traits").first().copied();
        let light_on_id = cx.vm.string_ids("light_on").first().copied();
        let light_range_id = cx.vm.string_ids("light_range").first().copied();
        let light_power_id = cx.vm.string_ids("light_power").first().copied();
        let light_color_id = cx.vm.string_ids("light_color").first().copied();
        let light_changed_id = cx.vm.string_ids("rd_light_changed_at").first().copied();
        let turf_flags_id = cx.vm.string_ids("turf_flags").first().copied();
        let exp_res_id = cx.vm.string_ids("explosive_resistance").first().copied();
        for row in rows("noop_deltas") {
            let plane = row[0].as_u64().unwrap_or(0) as usize;
            let dx = row[1].as_i64().unwrap_or(0) as i32;
            let dy = row[2].as_i64().unwrap_or(0) as i32;
            let Some(&(px, py, pz)) = inst.planes.get(plane) else { continue };
            let Some(tid) = cx.vm.turf_at(px + dx, py + dy, pz) else { continue };
            let new_ovs: Vec<Val> = row[3]
                .as_array()
                .map(|arr| arr.iter().map(|v| inst.val(v)).collect())
                .unwrap_or_default();
            if !new_ovs.is_empty() {
                let mut merged = heap
                    .own(tid, overlays_id)
                    .filter(|v| v.tag == LIST && v.data != NONE && lists.is_live(v.data))
                    .map(|v| lists.with_positions(v.data, <[Val]>::to_vec))
                    .unwrap_or_default();
                merged.extend(new_ovs);
                let tmp_list = lists.create(merged, false);
                let target = Val::object(tid);
                let mut frame = cx.vm.standalone_frame(target, cx.depth);
                frame.set_cache(target);
                let _ = cx.vm.assign(&mut frame, Var::Field(overlays_id), Val { tag: LIST, data: tmp_list }, cx.depth);
            }
            if !row[4].is_null()
                && let Some(mid) = managed_id
            {
                let nm = if let Some(a) = row[4].as_array()
                    && a.first().and_then(Value::as_str) == Some("OVL")
                {
                    let items: Vec<Val> = a
                        .get(1)
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().map(|v| inst.val(v)).collect())
                        .unwrap_or_default();
                    Val { tag: LIST, data: lists.create(items, false) }
                } else {
                    inst.val(&row[4])
                };
                if nm.tag != 0 {
                    match heap.own(tid, mid) {
                        Some(cur) if cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data) => {
                            if nm.tag == LIST && nm.data != NONE && lists.is_live(nm.data) {
                                let items = lists.with_positions(nm.data, <[Val]>::to_vec);
                                lists.append(cur.data, &items, &lists.values_of(nm.data));
                            } else {
                                lists.append(cur.data, &[nm], &[]);
                            }
                        }
                        Some(cur) if cur.tag != 0 => {
                            let mut items = vec![cur];
                            if nm.tag == LIST && nm.data != NONE && lists.is_live(nm.data) {
                                items.extend(lists.with_positions(nm.data, <[Val]>::to_vec));
                            } else {
                                items.push(nm);
                            }
                            let combined = lists.create(items, false);
                            heap.set(tid, mid, Val { tag: LIST, data: combined });
                        }
                        _ => {
                            heap.set(tid, mid, nm);
                        }
                    }
                }
            }
            if let Some(bt_val) = row.get(5)
                && !bt_val.is_null()
                && let Some(btid) = baseturfs_id
            {
                let old_bt = heap.get(tid, btid).unwrap_or_else(Val::null);
                let nb = rebase_baseturfs_val(
                    cx,
                    &globals,
                    heap.class_of(tid),
                    old_bt,
                    inst.decode_coa_val(bt_val),
                    &pad_baseturfs_raw,
                    true,
                );
                if nb.tag != 0 {
                    heap.set(tid, btid, nb);
                }
            }
            if let Some(dyn_val) = row.get(6).and_then(Value::as_f64)
                && let Some(dlid) = dyn_lum_id
            {
                let cur = heap.own(tid, dlid).filter(|v| v.tag == NUM).map_or(0.0, |v| v.as_f32());
                heap.set(tid, dlid, Val::num(cur + dyn_val as f32));
            }
            if let Some(tr_arr) = row.get(7).and_then(Value::as_array)
                && let Some(tfid) = traits_id
            {
                let tmap = match heap.own(tid, tfid) {
                    Some(v) if v.tag == LIST && v.data != NONE && lists.is_live(v.data) => v.data,
                    _ => {
                        let l = lists.create(Vec::new(), false);
                        heap.set(tid, tfid, Val { tag: LIST, data: l });
                        l
                    }
                };
                for pair in tr_arr {
                    let Some(pa) = pair.as_array() else { continue };
                    let k = inst.val(&pa[0]);
                    let srcs: Vec<Val> = pa
                        .get(1)
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().map(|v| inst.val(v)).collect())
                        .unwrap_or_default();
                    match lists.get(tmap, k) {
                        Some(cur) if cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data) => {
                            let existing = lists.with_positions(cur.data, <[Val]>::to_vec);
                            let add: Vec<Val> = srcs.into_iter().filter(|s| !existing.contains(s)).collect();
                            if !add.is_empty() {
                                lists.append(cur.data, &add, &[]);
                            }
                        }
                        _ => {
                            let sl = lists.create(srcs, false);
                            lists.set(tmap, k, Val { tag: LIST, data: sl });
                        }
                    }
                }
            }
            if let Some(la) = row.get(8).and_then(Value::as_array)
                && la.len() >= 5
            {
                if let Some(fid) = light_on_id {
                    let lv = inst.val(&la[0]);
                    heap.set(tid, fid, lv);
                    if !lv.truthy() {
                        f.world.light_deleted(tid);
                    }
                }
                if let Some(fid) = light_range_id {
                    heap.set(tid, fid, inst.val(&la[1]));
                }
                if let Some(fid) = light_power_id {
                    heap.set(tid, fid, inst.val(&la[2]));
                }
                if let Some(fid) = light_color_id {
                    heap.set(tid, fid, inst.val(&la[3]));
                }
                if let Some(fid) = light_changed_id {
                    let mut lv = inst.val(&la[4]);
                    if lv.tag == NUM && lv.as_f32() > 0.0 {
                        lv = Val::num(lv.as_f32() + time_shift);
                    }
                    heap.set(tid, fid, lv);
                }
            }
            if let Some(add_flags) = row.get(9).and_then(Value::as_u64)
                && add_flags != 0
                && let Some(fid) = turf_flags_id
            {
                let cur = heap.get(tid, fid).filter(|v| v.tag == NUM).map_or(0, |v| v.as_f32() as u32);
                heap.set(tid, fid, Val::num((cur | (add_flags as u32)) as f32));
            }
            if let Some(delta_er) = row.get(11).and_then(Value::as_f64)
                && let Some(fid) = exp_res_id
            {
                let cur = heap.get(tid, fid).filter(|v| v.tag == NUM).map_or(0.0, |v| v.as_f32());
                heap.set(tid, fid, Val::num(cur + delta_er as f32));
            }
        }
    }
    let grounded = ms(started);

    // 4. List contents.
    let mut list_items = 0u64;
    let made: Vec<(u32, &Value)> = rows("lists")
        .iter()
        .enumerate()
        .map(|(i, l)| (inst.lists[i], l))
        .chain(copies.iter().copied())
        .collect();
    for (id, l) in made {
        let items: Vec<Val> = l[1].as_array().unwrap_or(&empty).iter().map(|v| inst.val(v)).collect();
        let pairs: Vec<(Val, Val)> = l[2]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .map(|p| (inst.val(&p[0]), inst.val(&p[1])))
            .collect();
        list_items += (items.len() + pairs.len()) as u64;
        if l[0].as_u64() == Some(1) {
            for (k, v) in pairs {
                lists.set(id, k, v);
            }
        } else if !items.is_empty() {
            lists.append(id, &items, &pairs);
        } else if !pairs.is_empty() {
            for (k, v) in pairs {
                lists.set(id, k, v);
            }
        }
    }
    let filled = ms(started);

    // 5. Contents in builder order.
    let mut placed: HashSet<u32> = HashSet::new();
    for (i, o) in objects.iter().enumerate() {
        let holder = inst.objs[i];
        if holder == NONE {
            continue;
        }
        for child in o[4].as_array().unwrap_or(&empty) {
            if let Some(&id) = child.as_u64().and_then(|c| inst.objs.get(c as usize))
                && id != NONE
                && !is_tile(id)
            {
                set_loc(f, id, Val::object(holder));
                placed.insert(id);
            }
        }
    }
    let moved = ms(started);

    // 6. Fields (rank 0: filters & plain datums, rank 1: images/mutable_appearances, rank 2: atoms).
    let ranks: Vec<u8> = inst
        .objs
        .iter()
        .map(|&id| {
            if id == NONE {
                0
            } else if is_tile(id) || matches!(heap.kind_of(id), 0x08..=0x0b) {
                2
            } else {
                u8::from(heap.class_of(id).is_some_and(|class| cx.vm.is_image_family(class)))
            }
        })
        .collect();
    let mut write_order: Vec<usize> = (0..objects.len()).collect();
    write_order.sort_by_key(|&i| ranks.get(i).copied().unwrap_or(0));
    let mut writes = 0u64;
    let mut write_errors: BTreeMap<String, u64> = BTreeMap::new();
    for i in write_order {
        let o = &objects[i];
        let id = inst.objs[i];
        if id == NONE {
            continue;
        }
        let target = Val::object(id);
        let movable = !is_tile(id) && matches!(heap.kind_of(id), 0x08 | 0x09);
        let filter = o[6].as_str() == Some(FILTER_PATH);
        let has_appearance = !filter && cx.vm.has_appearance_var(f, target);
        let mut frame = cx.vm.standalone_frame(target, cx.depth);
        for pair in o[3].as_array().unwrap_or(&empty) {
            if filter {
                let Some(field) = inst.field_or_alloc(&pair[0]) else {
                    inst.miss("filter field with an unknown name");
                    continue;
                };
                let v = inst.val(&pair[1]);
                heap.set(id, field, v);
                writes += 1;
                continue;
            }
            let Some(field) = inst.field(&pair[0]) else {
                inst.miss("field with an unknown name");
                continue;
            };
            if field == loc_field {
                if movable && !placed.contains(&id) {
                    let loc = inst.val(&pair[1]);
                    set_loc(f, id, loc);
                }
                continue;
            }
            if skip_fields.contains(&field) {
                continue;
            }
            let mut v = inst.val(&pair[1]);
            if is_tile(id)
                && baseturfs_field_id == Some(field)
                && !pad_baseturfs_prefix.is_empty()
                && let Some(&(old_class, old_bt)) = old_turf_base.get(&id)
            {
                v = rebase_baseturfs_val(cx, &globals, old_class, old_bt, v, &pad_baseturfs_prefix, false);
            }
            if v.tag == NUM && time_fields.contains(&field) && v.as_f32() > 0.0 {
                v = Val::num(v.as_f32() + time_shift);
            }
            // Attach restored `filters` lists directly so filter objects keep exact identity with vars.
            if has_appearance && field == filters_id && v.tag == LIST {
                cx.vm.attach_restored_filter_list(f, id, v);
                writes += 1;
                continue;
            }
            frame.set_cache(target);
            writes += 1;
            if let Err(e) = cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth) {
                *write_errors.entry(format!("{}: {e}", cx.vm.string_of(field))).or_default() += 1;
            }
        }
        // Restore runtime-added `verbs` list if present.
        if let Some(v_arr) = o.get(7).and_then(|e| e.get("verbs")).and_then(Value::as_array) {
            let items: Vec<Val> = v_arr.iter().map(|v| inst.val(v)).collect();
            let list_id = f.push_list(items);
            f.world.verb_lists.borrow_mut().insert(list_id);
            heap.set(id, verbs_id, Val { tag: LIST, data: list_id });
        }
        let word = o[5].as_u64().unwrap_or(0);
        if !is_tile(id) {
            f.world.dir_set.set_bits(
                id,
                AppearanceBits {
                    visible: word & 0x4 != 0,
                    dir_valid: word & 0x200 != 0,
                    preserve_dir: word & 0x20000 != 0,
                },
            );
        }
    }
    // Wire filter owner links for proxies held in vars (e.g. pipe gas filter references).
    for (fid, owner_ix) in filter_owners_to_link {
        if let Some(&owner_id) = inst.objs.get(owner_ix as usize)
            && owner_id != NONE
        {
            cx.vm.attach_filter_owner(fid, owner_id);
        }
    }
    // Notify vertical/tile subsystem for replaced turfs after fields are populated.
    let origin_z = doc["origin_z"].as_i64().unwrap_or(0) as i32;
    let target_z_val = inst.planes[0].2;
    fixup_lighting_object_layers(cx, &inst.objs, origin_z, target_z_val);
    if let Some(tiles) = cx.vm.world.tiles.as_deref() {
        for &id in &replaced_turfs {
            crate::engine::level::vertical::replaced(cx.vm, tiles, id);
        }
    }

    // Native lighting registry.
    let light_receivers: Vec<u32> = doc["light"]["receivers"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|i| inst.objs.get(i.as_u64()? as usize).copied())
        .filter(|&id| id != NONE && is_tile(id))
        .collect();
    let light_sources: Vec<(u32, [f32; 10])> = doc["light"]["sources"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|row| {
            let id = inst.objs.get(row[0].as_u64()? as usize).copied().filter(|&id| id != NONE)?;
            let mut numbers = [0f32; 10];
            for (slot, n) in numbers.iter_mut().zip(row[1].as_array()?) {
                *slot = n.as_f64()? as f32;
            }
            Some((id, numbers))
        })
        .collect();
    lighting::handover_install(cx, &replaced_turfs, &light_receivers, &light_sources);
    let written = ms(started);

    // 7. Ruled IN registrations (fields, lists, z-indexed lists, signals, globals).
    let (mut reg_done, mut reg_same, mut reg_conflict, mut reg_lost) = (0u64, 0u64, 0u64, 0u64);
    let mut by_holder: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    let mut by_rule: BTreeMap<String, u64> = BTreeMap::new();
    let legacy_skipped = |path: &str| skip_holders.iter().any(|part| path.contains(part.as_str()));
    let ext_values = inst.exts.clone();
    let holder_of = |row: &Value| {
        let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
        (
            at,
            ext_values.get(at).copied().unwrap_or_else(Val::null),
            ext_rows.get(at).map_or_else(String::new, |r| path_text(cx, r)),
        )
    };

    // 7a. in_fields
    for (idx, row) in rows("in_fields").iter().enumerate() {
        let (_, holder, path) = holder_of(row);
        let Some(field) = inst.field(&row[1]) else { continue };
        let path = format!("{path}.{}", cx.vm.string_of(field));
        let action = field_actions[idx];
        if action.is_some_and(RuleAction::is_skip) || (!rules.strict && action.is_none() && legacy_skipped(&path)) {
            *by_rule.entry(path).or_default() += 1;
            continue;
        }
        let tally = by_holder.entry(path).or_default();
        if holder.tag != OBJ {
            reg_lost += 1;
            tally[3] += 1;
            continue;
        }
        let v = inst.val(&row[2]);
        match heap.own(holder.data, field) {
            Some(cur) if cur == v => {
                reg_same += 1;
                tally[1] += 1;
            }
            Some(cur) if cur.tag == LIST && v.tag == LIST => {
                if action == Some(RuleAction::MergeAssocList) {
                    merge_assoc_list_field(cx, cur.data, v.data);
                } else {
                    let items = lists.with_positions(v.data, <[Val]>::to_vec);
                    lists.append(cur.data, &items, &lists.values_of(v.data));
                }
                reg_done += 1;
                tally[0] += 1;
            }
            Some(cur) if cur.tag != 0 && action != Some(RuleAction::Overwrite) => {
                reg_conflict += 1;
                tally[2] += 1;
            }
            _ => {
                let mut frame = cx.vm.standalone_frame(holder, cx.depth);
                frame.set_cache(holder);
                match cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth) {
                    Ok(()) => {
                        reg_done += 1;
                        tally[0] += 1;
                    }
                    Err(_) => {
                        reg_conflict += 1;
                        tally[2] += 1;
                    }
                }
            }
        }
    }

    // 7b. in_lists (including z-indexed lists and merge_assoc_list)
    let fresh_objs: HashSet<u32> = inst
        .objs
        .iter()
        .copied()
        .filter(|&id| id != NONE && !is_tile(id))
        .collect();
    let fresh_lists: HashSet<u32> = inst.lists.iter().copied().filter(|&id| id != NONE).collect();
    let target_z = inst.planes[0].2;
    for (idx, row) in rows("in_lists").iter().enumerate() {
        let (at, mut holder, path) = holder_of(row);
        let entries = row[1].as_array().unwrap_or(&empty);
        let (action, shift_time) = match list_actions[idx] {
            Some((a, st)) => (Some(a), st),
            None => (None, false),
        };
        if action.is_some_and(RuleAction::is_skip) || (!rules.strict && action.is_none() && legacy_skipped(&path)) {
            *by_rule.entry(path).or_default() += entries.len() as u64;
            continue;
        }
        if action.is_some_and(RuleAction::is_z_indexed)
            && let Some(erow) = ext_rows.get(at)
            && let Some(steps) = erow["p"].as_array()
            && steps.len() >= 2
        {
            let parent = inst.resolve_steps(&steps[..steps.len() - 1], &anchors, &globals);
            if parent.tag == LIST
                && let Some(sub) = ensure_z_sublist(cx, parent.data, target_z)
            {
                holder = Val { tag: LIST, data: sub };
            }
        }
        if holder.tag != LIST
            && auto_vivify_exts.contains(&at)
            && let Some(erow) = ext_rows.get(at)
            && let Some(steps) = erow["p"].as_array()
            && !steps.is_empty()
        {
            let last = &steps[steps.len() - 1];
            match last[0].as_str() {
                Some("g") if steps.len() == 1 => {
                    let slot = last[2].as_u64().map(|n| n as usize)
                        .or_else(|| last[1].as_str().and_then(|name| globals.get(name).copied()));
                    if let Some(slot) = slot {
                        let cur = cx.frame.world.globals.borrow().get(slot).copied().unwrap_or_else(Val::null);
                        let lv = if cur.tag == LIST {
                            cur
                        } else {
                            let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                            set_global_tracked(cx, slot, fresh);
                            fresh
                        };
                        holder = lv;
                        if at < inst.exts.len() {
                            inst.exts[at] = lv;
                        }
                    }
                }
                Some("k") if steps.len() >= 2 => {
                    let parent = inst.resolve_steps(&steps[..steps.len() - 1], &anchors, &globals);
                    if parent.tag == LIST && inst.key_deps_ready(&last[1]) {
                        let k = inst.val(&last[1]);
                        let lv = lists.get(parent.data, k).filter(|v| v.tag == LIST).unwrap_or_else(|| {
                            let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                            lists.set(parent.data, k, fresh);
                            fresh
                        });
                        holder = lv;
                        if at < inst.exts.len() {
                            inst.exts[at] = lv;
                        }
                    }
                }
                Some("f") if steps.len() >= 2 => {
                    let parent = inst.resolve_steps(&steps[..steps.len() - 1], &anchors, &globals);
                    if parent.tag == OBJ
                        && let Some(fid) = inst.field(&last[1])
                    {
                        let lv = heap.own(parent.data, fid).filter(|v| v.tag == LIST).unwrap_or_else(|| {
                            let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                            heap.set(parent.data, fid, fresh);
                            fresh
                        });
                        holder = lv;
                        if at < inst.exts.len() {
                            inst.exts[at] = lv;
                        }
                    }
                }
                _ => {}
            }
        }
        let tally = by_holder.entry(path).or_default();
        if holder.tag != LIST {
            reg_lost += entries.len() as u64;
            tally[3] += entries.len() as u64;
            continue;
        }
        let unique = matches!(
            action,
            Some(RuleAction::AppendUnique | RuleAction::ZIndexedAppend { unique: true })
        );
        let merge_assoc = matches!(action, Some(RuleAction::MergeAssocList));
        let keep_if_present = matches!(action, Some(RuleAction::KeepIfPresent));
        let mut batch_appended: HashSet<(u8, u32)> = HashSet::new();
        for entry in entries {
            if entry[0].as_str() == Some("i") {
                let v = inst.val(&entry[1]);
                let is_fresh = (v.tag == OBJ && fresh_objs.contains(&v.data))
                    || (v.tag == LIST && fresh_lists.contains(&v.data));
                let already = if !unique {
                    false
                } else if is_fresh {
                    !batch_appended.insert((v.tag, v.data))
                } else {
                    lists.with_positions(holder.data, |items| items.contains(&v))
                };
                if already {
                    reg_same += 1;
                    tally[1] += 1;
                } else {
                    lists.append(holder.data, &[v], &[]);
                    reg_done += 1;
                    tally[0] += 1;
                }
            } else {
                let k = inst.val(&entry[1]);
                let mut v = inst.val(&entry[2]);
                if shift_time && v.tag == NUM && v.as_f32() > 0.0 {
                    v = Val::num(v.as_f32() + time_shift);
                }
                match lists.get(holder.data, k) {
                    Some(cur) if cur == v => {
                        reg_same += 1;
                        tally[1] += 1;
                    }
                    Some(cur) if merge_assoc && cur.tag == LIST && v.tag == LIST => {
                        let items = lists.with_positions(v.data, <[Val]>::to_vec);
                        lists.append(cur.data, &items, &lists.values_of(v.data));
                        reg_done += 1;
                        tally[0] += 1;
                    }
                    Some(cur) if keep_if_present && cur.tag != 0 => {
                        reg_same += 1;
                        tally[1] += 1;
                    }
                    Some(cur) if cur.tag != 0 => {
                        reg_conflict += 1;
                        tally[2] += 1;
                    }
                    _ => {
                        lists.set(holder.data, k, v);
                        reg_done += 1;
                        tally[0] += 1;
                    }
                }
            }
        }
    }

    // 7c. in_listen (`_listen_lookup` 0/1/N merge)
    let listen_lookup_id = cx.vm.string_ids("_listen_lookup").first().copied().unwrap_or(0);
    let signal_procs_id = cx.vm.string_ids("_signal_procs").first().copied().unwrap_or(0);
    for (idx, row) in rows("in_listen").iter().enumerate() {
        let (_, holder, path) = holder_of(row);
        let full_path = format!("{path}._listen_lookup");
        let action = listen_actions[idx];
        if action.is_some_and(RuleAction::is_skip) {
            *by_rule.entry(full_path).or_default() += 1;
            continue;
        }
        let tally = by_holder.entry(full_path).or_default();
        if holder.tag != OBJ || listen_lookup_id == 0 {
            reg_lost += 1;
            tally[3] += 1;
            continue;
        }
        let sig = inst.val(&row[1]);
        let listener = inst.val(&row[2]);
        apply_listen_merge(cx, holder.data, listen_lookup_id, sig, listener);
        reg_done += 1;
        tally[0] += 1;
    }

    // 7d. in_sig_procs (`_signal_procs` merge)
    for (idx, row) in rows("in_sig_procs").iter().enumerate() {
        let (_, holder, path) = holder_of(row);
        let full_path = format!("{path}._signal_procs");
        let action = sig_proc_actions[idx];
        if action.is_some_and(RuleAction::is_skip) {
            *by_rule.entry(full_path).or_default() += 1;
            continue;
        }
        let tally = by_holder.entry(full_path).or_default();
        if holder.tag != OBJ || signal_procs_id == 0 {
            reg_lost += 1;
            tally[3] += 1;
            continue;
        }
        let target = inst.val(&row[1]);
        let pairs: Vec<(Val, Val)> = row[2]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .map(|p| (inst.val(&p[0]), inst.val(&p[1])))
            .collect();
        apply_sig_procs_merge(cx, holder.data, signal_procs_id, target, &pairs);
        reg_done += 1;
        tally[0] += 1;
    }

    // 7e. in_globals
    for (idx, row) in rows("in_globals").iter().enumerate() {
        let gname = row[0].as_str().unwrap_or("");
        let action = global_actions[idx];
        if action.is_some_and(RuleAction::is_skip) || (!rules.strict && action.is_none()) {
            *by_rule.entry(format!("g:{gname}")).or_default() += 1;
            continue;
        }
        if let Some(slot) = row[1].as_u64() {
            let v = inst.val(&row[2]);
            let cur = f.world.globals.borrow().get(slot as usize).copied();
            if let Some(cell) = cur {
                if cell.tag == 0 || cell == v {
                    set_global_tracked(cx, slot as usize, v);
                    reg_done += 1;
                } else if action == Some(RuleAction::KeepIfPresent) {
                    reg_same += 1;
                } else {
                    reg_conflict += 1;
                }
            }
        }
    }
    let registered = ms(started);

    // 8. Collect installed object lists for DM semantic joins (when requested).
    let semantic_refs = if return_assoc {
        let spatial_key_id = cx.vm.string_ids("spatial_grid_key").first().copied();
        let vis_contents_id = cx.vm.special_list_ids()[4];
        let mut shared_holder_to_key: HashMap<u32, String> = HashMap::new();
        for (i, row) in ext_rows.iter().enumerate() {
            if let Some(coa) = row.get("coa")
                && coa["kind"].as_str() == Some("shared_particle")
                && coa["is_holder"].as_bool() == Some(true)
                && inst.exts[i].tag == OBJ
                && let Some(key) = coa["key"].as_str()
            {
                shared_holder_to_key.insert(inst.exts[i].data, key.to_owned());
            }
        }

        let mut timers = Vec::new();
        let mut move_loops = Vec::new();
        let mut alarm_listeners = Vec::new();
        let mut ai_controllers = Vec::new();
        let mut spatial_movables = Vec::new();
        let mut cameras = Vec::new();
        let mut telecomms = Vec::new();
        let mut areas = Vec::new();
        let mut bespoke_materials = Vec::new();
        let mut material_containers = Vec::new();
        let mut air_sensors = Vec::new();
        let mut overlay_lights = Vec::new();
        let mut shared_particle_counts: HashMap<String, u64> = HashMap::new();

        for &id in &inst.objs {
            if id == NONE {
                continue;
            }
            let Some(class) = heap.class_of(id) else { continue };
            let mask = cx.vm.engine.handover.semantic_mask_for(cx, class);
            if mask & SEM_TIMEDEVENT != 0 {
                timers.push(Val::object(id));
            } else if mask & SEM_MOVE_LOOP != 0 {
                move_loops.push(Val::object(id));
            } else if mask & SEM_ALARM_LISTENER != 0 {
                alarm_listeners.push(Val::object(id));
            } else if mask & SEM_AI_CONTROLLER != 0 {
                ai_controllers.push(Val::object(id));
            } else if mask & SEM_CAMERA != 0 {
                cameras.push(Val::object(id));
            } else if mask & SEM_TELECOMMS != 0 {
                telecomms.push(Val::object(id));
            } else if mask & SEM_AREA != 0 {
                areas.push(Val::object(id));
            } else if mask & SEM_MATERIAL != 0 {
                bespoke_materials.push(Val::object(id));
            } else if mask & SEM_MATERIAL_CONTAINER != 0 {
                material_containers.push(Val::object(id));
            } else if mask & SEM_AIR_SENSOR != 0 {
                air_sensors.push(Val::object(id));
            } else if mask & SEM_OVERLAY_LIGHT != 0 {
                overlay_lights.push(Val::object(id));
            }
            if !is_tile(id)
                && matches!(heap.kind_of(id), 0x08 | 0x09)
                && let Some(sk_id) = spatial_key_id
                && heap.get(id, sk_id).is_some_and(|v| v.tag != 0)
            {
                spatial_movables.push(Val::object(id));
            }
            if !shared_holder_to_key.is_empty()
                && let Some(vc) = heap.own(id, vis_contents_id)
                && vc.tag == LIST
                && vc.data != NONE
                && lists.is_live(vc.data)
            {
                for item in lists.with_positions(vc.data, <[Val]>::to_vec) {
                    if item.tag == OBJ
                        && let Some(key) = shared_holder_to_key.get(&item.data)
                    {
                        *shared_particle_counts.entry(key.clone()).or_default() += 1;
                    }
                }
            }
        }

        let area_ov_dm: Vec<Val> = area_changes
            .iter()
            .map(|&(tid, old_a, new_a)| api::make_list(cx, &[Val::object(tid), old_a, new_a]))
            .collect();
        let replaced_dm: Vec<Val> = replaced_turfs.iter().map(|&id| Val::object(id)).collect();
        let sp_list_id = lists.create(Vec::new(), false);
        for (key, count) in shared_particle_counts {
            lists.set(sp_list_id, api::make_text(cx, &key), Val::num(count as f32));
        }

        Some((
            timers,
            move_loops,
            alarm_listeners,
            ai_controllers,
            spatial_movables,
            cameras,
            telecomms,
            areas,
            area_ov_dm,
            replaced_dm,
            Val { tag: LIST, data: sp_list_id },
            bespoke_materials,
            material_containers,
            air_sensors,
            overlay_lights,
        ))
    } else {
        None
    };

    let by_holder: Map<String, Value> = by_holder.into_iter().map(|(k, n)| (k, json!(n))).collect();
    let total = ms(started);
    let to_map = |m: &BTreeMap<String, u64>| m.iter().map(|(k, &n)| (k.clone(), json!(n))).collect::<Map<String, Value>>();
    let report = json!({
        "ok": true,
        "refused": false,
        "label": doc["label"],
        "objects": objects.len(),
        "turfs": turfs.len(),
        "area_overrides": area_changes.len(),
        "lists": inst.lists.len(),
        "list_items": list_items,
        "looks": inst.apps.iter().filter(|a| a.is_some()).count(),
        "dyn_res": inst.dyn_res.iter().filter(|a| a.is_some()).count(),
        "icon_pixels": inst.icon_pixels.iter().filter(|a| a.is_some()).count(),
        "gens": inst.gens.iter().filter(|a| a.is_some()).count(),
        "field_writes": writes,
        "outside": {
            "wanted": inst.exts.len(),
            "lists_by_value": copies.len(),
            "not_found": unresolved.values().sum::<u64>(),
            "not_found_by_type": to_map(&unresolved),
        },
        "registrations": {
            "replayed": reg_done,
            "already_there": reg_same,
            "conflict": reg_conflict,
            "holder_not_found": reg_lost,
            "globals_skipped": rows("in_globals").len(),
            "by_holder": by_holder,
            "left_to_caller": by_rule.values().sum::<u64>(),
            "left_to_caller_by_holder": to_map(&by_rule),
        },
        "light": {"sources": light_sources.len(), "receivers": light_receivers.len()},
        "write_errors": to_map(&write_errors),
        "problems": to_map(&inst.problems),
        "time_shift": time_shift,
        "bytes": bytes_len,
        "ms": {
            "read": read_ms,
            "parse": parse_ms,
            "resolve": resolved - read_ms - parse_ms,
            "create": created - resolved,
            "turfs": grounded - created,
            "lists": filled - grounded,
            "contents": moved - filled,
            "fields": written - moved,
            "registrations": registered - written,
            "install": total - read_ms - parse_ms,
            "total": total,
        },
    });
    let text_rep = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    if let Some((timers, move_loops, alarm_listeners, ai_controllers, spatial_movables, cameras, telecomms, areas, area_ov_dm, replaced_dm, sp_uses, bespoke_materials, material_containers, air_sensors, overlay_lights)) = semantic_refs {
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("ok", api::make_num(1.0)),
                ("refused", api::make_num(0.0)),
                ("report", api::make_text(cx, &text_rep)),
                ("timers", api::make_list(cx, &timers)),
                ("move_loops", api::make_list(cx, &move_loops)),
                ("alarm_listeners", api::make_list(cx, &alarm_listeners)),
                ("ai_controllers", api::make_list(cx, &ai_controllers)),
                ("spatial_movables", api::make_list(cx, &spatial_movables)),
                ("cameras", api::make_list(cx, &cameras)),
                ("telecomms", api::make_list(cx, &telecomms)),
                ("areas", api::make_list(cx, &areas)),
                ("area_overrides", api::make_list(cx, &area_ov_dm)),
                ("replaced_turfs", api::make_list(cx, &replaced_dm)),
                ("shared_particle_uses", sp_uses),
                ("bespoke_materials", api::make_list(cx, &bespoke_materials)),
                ("material_containers", api::make_list(cx, &material_containers)),
                ("air_sensors", api::make_list(cx, &air_sensors)),
                ("overlay_lights", api::make_list(cx, &overlay_lights)),
            ],
        )));
    }
    Ok(BridgeOut::Value(api::make_text(cx, &text_rep)))
}


// ============================================================================
// Stage 2: Tick-respecting sliced install sessions (v4)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionPhase {
    AwaitingCoa,
    AllocObjects,
    AllocLists,
    FillLists,
    DetachedContents,
    DetachedFields,
    ReadyToCommit,
    CommitTurfs,
    CommitPostTurfs,
    CommitRegs,
    CommitSemantics,
}

impl SessionPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingCoa => "awaiting_coa",
            Self::AllocObjects => "alloc_objects",
            Self::AllocLists => "alloc_lists",
            Self::FillLists => "fill_lists",
            Self::DetachedContents => "detached_contents",
            Self::DetachedFields => "detached_fields",
            Self::ReadyToCommit => "ready_to_commit",
            Self::CommitTurfs => "commit_turfs",
            Self::CommitPostTurfs => "commit_post_turfs",
            Self::CommitRegs => "commit_regs",
            Self::CommitSemantics => "commit_semantics",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PostTurfStage {
    Prepare,
    Movables,
    DeferredLocs,
    DeferredLiveFields,
    FreshCreated,
    AreaOverrides,
    StaticGlobals,
    NoopDeltas,
    FilterOwners,
    LightingFixup,
    LightingPrepare,
    LightingClearSpans,
    LightingRecvSpans,
    LightingSources,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegStage {
    InSigProcs,
    InListen,
    InFields,
    InGlobals,
    InLists,
    SharedHolders,
}

pub(crate) struct InstallSession {
    from_pool: bool,
    pool_entry: Option<Arc<pool::PoolEntry>>,
    doc: Arc<Value>,
    compiled: Arc<CompiledRules>,
    anchors: HashMap<String, Val>,
    area_noop_keep_existing: bool,
    time_shift: f32,
    origin_z: i32,
    target_z: i32,
    pad_baseturfs_prefix: Vec<u32>,
    pad_baseturfs_raw: Vec<u32>,
    field_actions: Vec<Option<RuleAction>>,
    list_actions: Vec<Option<(RuleAction, bool)>>,
    listen_actions: Vec<Option<RuleAction>>,
    sig_proc_actions: Vec<Option<RuleAction>>,
    global_actions: Vec<Option<RuleAction>>,
    z_indexed_exts: HashSet<usize>,
    auto_vivify_exts: HashSet<usize>,
    state: InstState,
    copies: Vec<(u32, usize)>,
    turfs: Vec<(usize, u32, u32)>,
    fresh_objs: HashSet<u32>,
    fresh_lists: HashSet<u32>,
    lighting_objs: Vec<u32>,
    filter_owners_to_link: Vec<(u32, u32)>,
    detached_placed: HashSet<u32>,
    deferred_turf_locs: Vec<(u32, u32)>,
    deferred_loc_vals: Vec<(u32, Val)>,
    deferred_live_fields: Vec<(u32, u32, Val)>,
    non_turf_write_order: Vec<usize>,
    turf_write_order: Vec<usize>,
    // Incremental commit state (sliced across ticks via rd_ho_session_commit_step).
    turf_movables: HashMap<u32, Vec<u32>>,
    pending_turf_movables: Vec<(u32, u32)>,
    pending_fresh_created: Vec<u32>,
    pending_light_clear_spans: Vec<(i32, i32, i32, i32)>,
    pending_light_recv_spans: Vec<(i32, i32, i32, i32)>,
    pending_light_sources: Vec<(u32, [f32; 10])>,
    post_turf_stage: PostTurfStage,
    reg_stage: RegStage,
    area_changes: Vec<(u32, Val, Val)>,
    replaced_turfs: Vec<u32>,
    commit_sub_cursor: usize,
    commit_batch_appended: HashSet<(u8, u32)>,
    shared_holder_to_key: HashMap<u32, String>,
    sem_timers: Vec<Val>,
    sem_move_loops: Vec<Val>,
    sem_alarm_listeners: Vec<Val>,
    sem_ai_controllers: Vec<Val>,
    sem_spatial_movables: Vec<Val>,
    sem_cameras: Vec<Val>,
    sem_telecomms: Vec<Val>,
    sem_areas: Vec<Val>,
    sem_bespoke_materials: Vec<Val>,
    sem_material_containers: Vec<Val>,
    sem_air_sensors: Vec<Val>,
    sem_overlay_lights: Vec<Val>,
    sem_shared_particle_counts: HashMap<String, u64>,
    commit_total_ms: f64,
    phase: SessionPhase,
    cursor: usize,
    total_step_ms: f64,
    max_slice_ms: f64,
    slices: u32,
    writes: u64,
    list_items: u64,
    write_errors: BTreeMap<String, u64>,
}

impl InstallSession {
    pub(crate) fn visit_roots(&self, visit: &mut impl FnMut(Val)) {
        for &id in &self.state.objs {
            if id != NONE && !is_tile(id) {
                visit(Val::object(id));
            }
        }
        for &lid in &self.state.lists {
            if lid != NONE {
                visit(Val { tag: LIST, data: lid });
            }
        }
        for &(lid, _) in &self.copies {
            if lid != NONE {
                visit(Val { tag: LIST, data: lid });
            }
        }
        for &v in &self.state.exts {
            if v.tag != 0 {
                visit(v);
            }
        }
        for &v in self.anchors.values() {
            if v.tag != 0 {
                visit(v);
            }
        }
        for &(_, old_a, new_a) in &self.area_changes {
            if old_a.tag != 0 {
                visit(old_a);
            }
            if new_a.tag != 0 {
                visit(new_a);
            }
        }
        for &lid in self.state.cached_pure_lists.borrow().values() {
            if lid != NONE {
                visit(Val { tag: LIST, data: lid });
            }
        }
        for &sid in &self.state.strings {
            if let Some(id) = sid {
                visit(Val { tag: 0x06, data: id });
            }
        }
        for &app in &self.state.apps {
            if let Some(v) = app
                && v.tag != 0
            {
                visit(v);
            }
        }
        for &(id, loc) in &self.deferred_loc_vals {
            if id != NONE && !is_tile(id) {
                visit(Val::object(id));
            }
            if loc.tag != 0 {
                visit(loc);
            }
        }
        for &(id, _, v) in &self.deferred_live_fields {
            if id != NONE && !is_tile(id) {
                visit(Val::object(id));
            }
            if v.tag != 0 {
                visit(v);
            }
        }
        for &(cid, _) in &self.pending_turf_movables {
            if cid != NONE && !is_tile(cid) {
                visit(Val::object(cid));
            }
        }
        for &id in &self.lighting_objs {
            if id != NONE && !is_tile(id) {
                visit(Val::object(id));
            }
        }
        for &(id, _) in &self.pending_light_sources {
            if id != NONE && !is_tile(id) {
                visit(Val::object(id));
            }
        }
    }

    fn record_slice(&mut self, slice_ms: f64) {
        self.slices += 1;
        self.total_step_ms += slice_ms;
        if slice_ms > self.max_slice_ms {
            self.max_slice_ms = slice_ms;
        }
    }
}

fn alloc_stale_tokens(cx: &BridgeCx, doc: &Value) -> Vec<String> {
    let stale_n = doc["stale_refs"].as_u64().unwrap_or(0) as usize;
    let mut stale_tokens = Vec::with_capacity(stale_n);
    for _ in 0..stale_n {
        let seq = cx.vm.engine.handover.stale_ref_seq.get().wrapping_add(1);
        cx.vm.engine.handover.stale_ref_seq.set(seq);
        stale_tokens.push(format!("[ho_dead_{seq}]"));
    }
    stale_tokens
}

fn refusals_dm_list(cx: &BridgeCx, validation: &ValidationSummary) -> Val {
    let items: Vec<Val> = validation.refusals.keys().map(|k| api::make_text(cx, k)).collect();
    api::make_list(cx, &items)
}

fn noop_offsets_dm_list(cx: &BridgeCx, offsets: &[(i32, i32)]) -> Val {
    let items: Vec<Val> = offsets
        .iter()
        .map(|&(dx, dy)| api::make_list(cx, &[api::make_num(f64::from(dx)), api::make_num(f64::from(dy))]))
        .collect();
    api::make_list(cx, &items)
}

/// `rd_ho_session_begin(spec)`: pop a single-use capture from the in-memory pool (or load `file`),
/// run fail-closed validation, and open a GC-rooted sliced install session.
pub(crate) fn session_begin(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    // Claim any pre-parsed async job handle up front so early validation errors return its
    // pool entry and defer-drop the parsed JSON off the game thread instead of leaking the job.
    let pre_parsed: Option<(Arc<pool::PoolEntry>, Arc<Value>)> = api::assoc_items(cx, args[0])
        .ok()
        .and_then(|pairs| {
            pairs.into_iter().find_map(|(k, v)| {
                (k.tag == 0x06 && cx.vm.string_of(k.data) == "parsed_job" && v.tag == NUM)
                    .then(|| v.as_f32() as i32)
                    .filter(|&h| h > 0)
                    .map(|h| JobHandle(h as u32))
            })
        })
        .map(|jh| {
            let taken = cx.vm.engine.jobs.take_output::<pool::ParsedPoolEntry>(jh);
            let _ = cx.vm.engine.jobs.free(jh);
            taken.map(|p| p.take_parts())
        })
        .transpose()?;

    let release_pre = |pre: Option<(Arc<pool::PoolEntry>, Arc<Value>)>| {
        if let Some((entry, doc)) = pre {
            pool::return_entry(entry);
            cx.vm.engine.jobs.defer_drop(doc);
        }
    };

    let (area, spec) = match super::area_of(cx, args[0]) {
        Ok(v) => v,
        Err(e) => {
            release_pre(pre_parsed);
            return Err(e);
        }
    };
    let text = |name: &str| {
        spec.iter()
            .find(|(k, _)| k == name)
            .filter(|(_, v)| v.tag == 0x06)
            .map(|(_, v)| cx.vm.string_of(v.data))
    };
    let pool_key = text("pool_key");
    let file = text("file");
    if pre_parsed.is_none() && pool_key.is_none() && file.is_none() {
        release_pre(pre_parsed);
        return Err("spec needs parsed_job, pool_key, or file".into());
    }
    let now = spec.iter().find(|(k, _)| k == "time").map_or(0.0, |(_, v)| f64::from(v.as_f32()));
    let area_noop_keep_existing = spec
        .iter()
        .find(|(k, _)| k == "area_noop_keep_existing")
        .is_some_and(|(_, v)| v.truthy());
    let compiled = match resolve_compiled_rules(cx, &spec) {
        Ok(v) => v,
        Err(e) => {
            release_pre(pre_parsed);
            return Err(e);
        }
    };
    let anchors = match parse_anchors(cx, &spec) {
        Ok(v) => v,
        Err(e) => {
            release_pre(pre_parsed);
            return Err(e);
        }
    };

    let (from_pool, pool_entry, doc, stale_tokens, pure_lists, noop_offsets) = if let Some((entry, doc)) = pre_parsed {
        let stale = alloc_stale_tokens(cx, &doc);
        let noop_offsets = entry.noop_offsets.clone();
        (true, Some(entry), doc, stale, Rc::new(RefCell::new(HashMap::new())), noop_offsets)
    } else if let Some(pkey) = pool_key {
        let Some(entry) = pool::take_entry(&pkey) else {
            return Ok(BridgeOut::Value(api::make_assoc(
                cx,
                &[
                    ("ok", api::make_num(0.0)),
                    ("empty", api::make_num(1.0)),
                    ("refused", api::make_num(0.0)),
                ],
            )));
        };
        let parsed: Value = match serde_json::from_slice(&entry.doc_json) {
            Ok(v) => v,
            Err(e) => {
                pool::return_entry(entry);
                return Err(e.to_string());
            }
        };
        let doc = Arc::new(parsed);
        let stale = alloc_stale_tokens(cx, &doc);
        let noop_offsets = entry.noop_offsets.clone();
        (true, Some(entry), doc, stale, Rc::new(RefCell::new(HashMap::new())), noop_offsets)
    } else {
        let (doc, stale, pure_lists, _, _, _) = load_capture_doc(cx, file.as_deref().unwrap())?;
        (false, None, doc, stale, pure_lists, Vec::new())
    };

    let planes = match check_header(cx, &doc, &area) {
        Ok(v) => v,
        Err(e) => {
            if let Some(entry) = pool_entry {
                pool::return_entry(entry);
            }
            cx.vm.engine.jobs.defer_drop(doc);
            return Err(e);
        }
    };
    let origin_z = doc["origin_z"].as_i64().unwrap_or(0) as i32;
    let target_z = planes[0].2;
    let pad_baseturfs_prefix = doc_class_vec(&doc, "pad_baseturfs_prefix");
    let pad_baseturfs_raw = doc_class_vec(&doc, "pad_baseturfs_raw");
    let time_shift = (now - doc["time"].as_f64().unwrap_or(0.0)) as f32;
    let globals = cx.vm.engine.handover.globals_map(cx);

    let state = InstState::new(&doc, planes, stale_tokens, pure_lists);
    let mut inst = Inst::from_state(cx, &doc, state);
    let (mut summary, mut fa, mut la, mut lia, mut spa, mut ga, mut zexts, mut avexts) =
        validate_and_resolve(&mut inst, &compiled.rules, &anchors, &globals, true);

    if summary.has_refusals() {
        if from_pool {
            pool::record_refusal();
        }
        let refusals = refusals_dm_list(cx, &summary);
        drop(inst);
        cx.vm.engine.jobs.defer_drop(doc);
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("ok", api::make_num(0.0)),
                ("empty", api::make_num(0.0)),
                ("refused", api::make_num(1.0)),
                ("refusals", refusals),
                ("begin_ms", api::make_num(ms(started))),
            ],
        )));
    }

    // If missing elements depend on uninitialized pure constants, materialize those safe pure
    // constants now so DM receives ready element keys.
    if (summary.auto_static_globals > 0 || summary.auto_cache_entries > 0)
        && (!summary.has_dm_singletons()
            || summary.missing_elements.iter().any(|e| e["key_pending_static"] == true))
    {
        materialize_auto_coa(&mut inst, &anchors, &globals);
        let allow_pending = summary.has_dm_singletons();
        let re = validate_and_resolve(&mut inst, &compiled.rules, &anchors, &globals, allow_pending);
        summary = re.0;
        fa = re.1;
        la = re.2;
        lia = re.3;
        spa = re.4;
        ga = re.5;
        zexts = re.6;
        avexts = re.7;
    }

    if summary.has_refusals() {
        if from_pool {
            pool::record_refusal();
        }
        let refusals = refusals_dm_list(cx, &summary);
        drop(inst);
        cx.vm.engine.jobs.defer_drop(doc);
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("ok", api::make_num(0.0)),
                ("empty", api::make_num(0.0)),
                ("refused", api::make_num(1.0)),
                ("refusals", refusals),
                ("begin_ms", api::make_num(ms(started))),
            ],
        )));
    }

    let needs_dm = summary.has_dm_singletons();
    let missing_dm = if needs_dm { summary.missing_singletons_dm(cx) } else { Val::null() };
    let noop_dm = noop_offsets_dm_list(cx, &noop_offsets);
    let obj_count = doc["objs"].as_array().map_or(0, Vec::len);
    let list_count = doc["lists"].as_array().map_or(0, Vec::len);
    let begin_ms = ms(started);

    let handle = cx.vm.engine.handover.next_session.get().wrapping_add(1).max(1);
    cx.vm.engine.handover.next_session.set(handle);
    let inst_state = inst.into_state();
    let mut session = InstallSession {
        from_pool,
        pool_entry,
        doc,
        compiled,
        anchors,
        area_noop_keep_existing,
        time_shift,
        origin_z,
        target_z,
        pad_baseturfs_prefix,
        pad_baseturfs_raw,
        field_actions: fa,
        list_actions: la,
        listen_actions: lia,
        sig_proc_actions: spa,
        global_actions: ga,
        z_indexed_exts: zexts,
        auto_vivify_exts: avexts,
        state: inst_state,
        copies: Vec::new(),
        turfs: Vec::new(),
        fresh_objs: HashSet::new(),
        fresh_lists: HashSet::new(),
        lighting_objs: Vec::new(),
        filter_owners_to_link: Vec::new(),
        detached_placed: HashSet::new(),
        deferred_turf_locs: Vec::new(),
        deferred_loc_vals: Vec::new(),
        deferred_live_fields: Vec::new(),
        non_turf_write_order: Vec::new(),
        turf_write_order: Vec::new(),
        turf_movables: HashMap::new(),
        pending_turf_movables: Vec::new(),
        pending_fresh_created: Vec::new(),
        pending_light_clear_spans: Vec::new(),
        pending_light_recv_spans: Vec::new(),
        pending_light_sources: Vec::new(),
        post_turf_stage: PostTurfStage::Prepare,
        reg_stage: RegStage::InSigProcs,
        area_changes: Vec::new(),
        replaced_turfs: Vec::new(),
        commit_sub_cursor: 0,
        commit_batch_appended: HashSet::new(),
        shared_holder_to_key: HashMap::new(),
        sem_timers: Vec::new(),
        sem_move_loops: Vec::new(),
        sem_alarm_listeners: Vec::new(),
        sem_ai_controllers: Vec::new(),
        sem_spatial_movables: Vec::new(),
        sem_cameras: Vec::new(),
        sem_telecomms: Vec::new(),
        sem_areas: Vec::new(),
        sem_bespoke_materials: Vec::new(),
        sem_material_containers: Vec::new(),
        sem_air_sensors: Vec::new(),
        sem_overlay_lights: Vec::new(),
        sem_shared_particle_counts: HashMap::new(),
        commit_total_ms: 0.0,
        phase: if needs_dm { SessionPhase::AwaitingCoa } else { SessionPhase::AllocObjects },
        cursor: 0,
        total_step_ms: 0.0,
        max_slice_ms: 0.0,
        slices: 0,
        writes: 0,
        list_items: 0,
        write_errors: BTreeMap::new(),
    };
    session.record_slice(begin_ms);
    cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);

    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("ok", api::make_num(1.0)),
            ("empty", api::make_num(0.0)),
            ("refused", api::make_num(0.0)),
            ("handle", api::make_num(f64::from(handle))),
            ("needs_dm_singletons", api::make_num(if needs_dm { 1.0 } else { 0.0 })),
            ("missing_singletons", missing_dm),
            ("noop_offsets", noop_dm),
            ("objects", api::make_num(obj_count as f64)),
            ("lists", api::make_num(list_count as f64)),
            ("begin_ms", api::make_num(begin_ms)),
        ],
    )))
}

/// `rd_ho_session_coa_done(handle, created_elements)`: re-validate a session after DM created
/// requested singletons (areas, materials, elements, shared particles).
pub(super) fn session_coa_done(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let handle = args[0].as_f32() as u32;
    let coa_new_elements: HashSet<u32> = api::list_items(cx, args[1])
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.tag == OBJ)
        .map(|v| v.data)
        .collect();

    let Some(mut session) = cx.vm.engine.handover.sessions.borrow_mut().remove(&handle) else {
        return Err(format!("unknown handover session {handle}"));
    };
    if session.phase != SessionPhase::AwaitingCoa {
        cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);
        return Err("handover session is not awaiting COA".into());
    }

    let globals = cx.vm.engine.handover.globals_map(cx);
    let doc = Arc::clone(&session.doc);
    let mut inst = Inst::from_state(cx, &doc, std::mem::take(&mut session.state));

    let (mut summary, mut fa, mut la, mut lia, mut spa, mut ga, mut zexts, mut avexts) =
        validate_and_resolve(&mut inst, &session.compiled.rules, &session.anchors, &globals, true);

    if !coa_new_elements.is_empty() {
        apply_coa_new_elements(&mut inst, &coa_new_elements);
        let re = validate_and_resolve(&mut inst, &session.compiled.rules, &session.anchors, &globals, true);
        summary = re.0;
        fa = re.1;
        la = re.2;
        lia = re.3;
        spa = re.4;
        ga = re.5;
        zexts = re.6;
        avexts = re.7;
    }

    if !summary.has_refusals()
        && (summary.auto_static_globals > 0 || summary.auto_cache_entries > 0)
        && (!summary.has_dm_singletons()
            || summary.missing_elements.iter().any(|e| e["key_pending_static"] == true))
    {
        materialize_auto_coa(&mut inst, &session.anchors, &globals);
        let allow_pending = summary.has_dm_singletons();
        let re = validate_and_resolve(&mut inst, &session.compiled.rules, &session.anchors, &globals, allow_pending);
        summary = re.0;
        fa = re.1;
        la = re.2;
        lia = re.3;
        spa = re.4;
        ga = re.5;
        zexts = re.6;
        avexts = re.7;
    }

    if summary.has_refusals() {
        if session.from_pool {
            pool::record_refusal();
        }
        let refusals = refusals_dm_list(cx, &summary);
        drop(inst);
        let doc_to_drop = std::mem::replace(&mut session.doc, Arc::new(Value::Null));
        drop(doc);
        cx.vm.engine.jobs.defer_drop(doc_to_drop);
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("ok", api::make_num(0.0)),
                ("refused", api::make_num(1.0)),
                ("refusals", refusals),
            ],
        )));
    }

    let needs_dm = summary.has_dm_singletons();
    let missing_dm = if needs_dm { summary.missing_singletons_dm(cx) } else { Val::null() };
    session.state = inst.into_state();
    session.field_actions = fa;
    session.list_actions = la;
    session.listen_actions = lia;
    session.sig_proc_actions = spa;
    session.global_actions = ga;
    session.z_indexed_exts = zexts;
    session.auto_vivify_exts = avexts;
    session.phase = if needs_dm { SessionPhase::AwaitingCoa } else { SessionPhase::AllocObjects };
    session.cursor = 0;
    let slice_ms = ms(started);
    session.record_slice(slice_ms);
    cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);

    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("ok", api::make_num(1.0)),
            ("refused", api::make_num(0.0)),
            ("needs_dm_singletons", api::make_num(if needs_dm { 1.0 } else { 0.0 })),
            ("missing_singletons", missing_dm),
            ("slice_ms", api::make_num(slice_ms)),
        ],
    )))
}

/// `rd_ho_session_step(handle, budget_ms)`: execute bounded detached allocation, list population,
/// detached container placement, and non-turf field writes without mutating any live turf or registry.
pub(crate) fn session_step(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let handle = args[0].as_f32() as u32;
    let budget_ms = f64::from(args[1].as_f32()).clamp(0.5, 50.0);

    let Some(mut session) = cx.vm.engine.handover.sessions.borrow_mut().remove(&handle) else {
        return Err(format!("unknown handover session {handle}"));
    };
    if session.phase == SessionPhase::AwaitingCoa {
        cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);
        return Err("handover session is still awaiting COA".into());
    }

    let doc = Arc::clone(&session.doc);
    let empty = Vec::new();
    let objects = doc["objs"].as_array().unwrap_or(&empty);
    let list_rows = doc["lists"].as_array().unwrap_or(&empty);
    let ext_rows = doc["ext"].as_array().unwrap_or(&empty);
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let f = cx.frame;
    let type_field = cx.vm.type_field;
    let loc_field = f.world.loc_id_spatial;
    let verbs_id = cx.vm.special_list_ids()[2];
    let filters_id = cx.vm.special_list_ids()[3];

    let mut inst = Inst::from_state(cx, &doc, std::mem::take(&mut session.state));
    let mut err: Option<String> = None;

    'outer: loop {
        match session.phase {
            SessionPhase::ReadyToCommit
            | SessionPhase::AwaitingCoa
            | SessionPhase::CommitTurfs
            | SessionPhase::CommitPostTurfs
            | SessionPhase::CommitRegs
            | SessionPhase::CommitSemantics => break,
            SessionPhase::AllocObjects => {
                while session.cursor < objects.len() {
                    let i = session.cursor;
                    session.cursor += 1;
                    let o = &objects[i];
                    let Some(class) = o[0].as_u64().map(|c| c as u32) else { continue };
                    if let Some(place) = o[1].as_array() {
                        let cell = |n: usize| place[n].as_u64().unwrap_or(0);
                        let (x, y, z) = inst.planes[cell(0) as usize];
                        let id = tile_id((x as u64 + cell(1)) as u16, (y as u64 + cell(2)) as u16, z as u16);
                        if heap.class_of(id).is_none() {
                            err = Some(format!("target turf {x},{y},{z} + {},{} does not exist", cell(1), cell(2)));
                            break 'outer;
                        }
                        inst.objs[i] = id;
                        session.turfs.push((i, id, class));
                    } else {
                        let mut kind = inst.val(&o[2]);
                        if o[6].as_str() == Some(FILTER_PATH) {
                            let detached = o.get(7).and_then(|e| e.get("fd")).and_then(Value::as_bool) == Some(true);
                            let made = cx.vm.restore_filter_object(f, vec![(type_field, kind)], detached);
                            inst.objs[i] = made.data;
                            session.fresh_objs.insert(made.data);
                            if let Some(oix) = o.get(7).and_then(|e| e.get("fo")).and_then(Value::as_u64) {
                                session.filter_owners_to_link.push((made.data, oix as u32));
                            }
                        } else {
                            if kind.tag == 0 {
                                kind = Val {
                                    tag: f.world.class_tags.get(class as usize).copied().unwrap_or(0x20),
                                    data: class,
                                };
                            }
                            let id = heap.alloc(class, &[(type_field, kind)]);
                            f.world.dir_set.init_image_family(id, class);
                            if let Some(path) = o[6].as_str() {
                                cx.vm.register_builtin(id, path);
                            }
                            if (cx.vm.engine.handover.semantic_mask_for(cx, class) & SEM_LIGHTING_OBJECT) != 0 {
                                session.lighting_objs.push(id);
                            }
                            inst.objs[i] = id;
                            session.fresh_objs.insert(id);
                        }
                    }
                    if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                        break 'outer;
                    }
                }
                session.phase = SessionPhase::AllocLists;
                session.cursor = 0;
            }
            SessionPhase::AllocLists => {
                if session.cursor == 0 {
                    for (i, row) in ext_rows.iter().enumerate() {
                        if inst.exts[i].tag == 0
                            && let Some(copy) = row.get("copy")
                        {
                            let id = lists.create(Vec::new(), copy[0].as_u64() == Some(1));
                            session.copies.push((id, i));
                            session.fresh_lists.insert(id);
                            inst.exts[i] = Val { tag: LIST, data: id };
                        }
                    }
                }
                while session.cursor < list_rows.len() {
                    let i = session.cursor;
                    session.cursor += 1;
                    let lid = lists.create(Vec::new(), list_rows[i][0].as_u64() == Some(1));
                    inst.lists[i] = lid;
                    session.fresh_lists.insert(lid);
                    if (session.cursor & 127) == 0 && ms(started) >= budget_ms {
                        break 'outer;
                    }
                }
                session.phase = SessionPhase::FillLists;
                session.cursor = 0;
            }
            SessionPhase::FillLists => {
                let total = list_rows.len() + session.copies.len();
                while session.cursor < total {
                    let idx = session.cursor;
                    session.cursor += 1;
                    let (id, l) = if idx < list_rows.len() {
                        (inst.lists[idx], &list_rows[idx])
                    } else {
                        let (cid, ext_i) = session.copies[idx - list_rows.len()];
                        (cid, &ext_rows[ext_i]["copy"])
                    };
                    let items: Vec<Val> = l[1].as_array().unwrap_or(&empty).iter().map(|v| inst.val(v)).collect();
                    let pairs: Vec<(Val, Val)> = l[2]
                        .as_array()
                        .unwrap_or(&empty)
                        .iter()
                        .map(|p| (inst.val(&p[0]), inst.val(&p[1])))
                        .collect();
                    session.list_items += (items.len() + pairs.len()) as u64;
                    if l[0].as_u64() == Some(1) {
                        for (k, v) in pairs {
                            lists.set(id, k, v);
                        }
                    } else if !items.is_empty() {
                        lists.append(id, &items, &pairs);
                    } else if !pairs.is_empty() {
                        for (k, v) in pairs {
                            lists.set(id, k, v);
                        }
                    }
                    if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                        break 'outer;
                    }
                }
                session.phase = SessionPhase::DetachedContents;
                session.cursor = 0;
            }
            SessionPhase::DetachedContents => {
                while session.cursor < objects.len() {
                    let i = session.cursor;
                    session.cursor += 1;
                    let holder = inst.objs[i];
                    if holder == NONE {
                        continue;
                    }
                    let holder_is_tile = is_tile(holder);
                    for child in objects[i][4].as_array().unwrap_or(&empty) {
                        if let Some(&cid) = child.as_u64().and_then(|c| inst.objs.get(c as usize))
                            && cid != NONE
                            && !is_tile(cid)
                        {
                            if holder_is_tile {
                                session.deferred_turf_locs.push((cid, holder));
                            } else {
                                set_loc(f, cid, Val::object(holder));
                            }
                            session.detached_placed.insert(cid);
                        }
                    }
                    if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                        break 'outer;
                    }
                }
                // Prepare rank-ordered non-turf and turf field-write lists.
                let mut non_turfs: Vec<(u8, usize)> = Vec::with_capacity(objects.len());
                let mut turf_indices: Vec<usize> = Vec::with_capacity(session.turfs.len());
                for (i, &id) in inst.objs.iter().enumerate() {
                    if id == NONE {
                        continue;
                    }
                    if is_tile(id) {
                        turf_indices.push(i);
                    } else {
                        let rank = if matches!(heap.kind_of(id), 0x08..=0x0b) {
                            2u8
                        } else {
                            u8::from(heap.class_of(id).is_some_and(|class| cx.vm.is_image_family(class)))
                        };
                        non_turfs.push((rank, i));
                    }
                }
                non_turfs.sort_by_key(|&(r, _)| r);
                session.non_turf_write_order = non_turfs.into_iter().map(|(_, i)| i).collect();
                session.turf_write_order = turf_indices;
                session.phase = SessionPhase::DetachedFields;
                session.cursor = 0;
            }
            SessionPhase::DetachedFields => {
                let time_fields = &session.compiled.time_fields;
                let skip_fields = &session.compiled.skip_fields;
                let vis_contents_id = cx.vm.special_list_ids()[4];
                let vis_locs_id = cx.vm.special_list_ids()[5];
                let particles_id = cx.vm.string_ids("particles").first().copied();
                while session.cursor < session.non_turf_write_order.len() {
                    let i = session.non_turf_write_order[session.cursor];
                    session.cursor += 1;
                    let o = &objects[i];
                    let id = inst.objs[i];
                    if id == NONE || is_tile(id) {
                        continue;
                    }
                    let target = Val::object(id);
                    let movable = matches!(heap.kind_of(id), 0x08 | 0x09);
                    let filter = o[6].as_str() == Some(FILTER_PATH);
                    let has_appearance = !filter && cx.vm.has_appearance_var(f, target);
                    let mut frame = cx.vm.standalone_frame(target, cx.depth);
                    for pair in o[3].as_array().unwrap_or(&empty) {
                        if filter {
                            let Some(field) = inst.field_or_alloc(&pair[0]) else {
                                inst.miss("filter field with an unknown name");
                                continue;
                            };
                            let v = inst.val(&pair[1]);
                            heap.set(id, field, v);
                            session.writes += 1;
                            continue;
                        }
                        let Some(field) = inst.field(&pair[0]) else {
                            inst.miss("field with an unknown name");
                            continue;
                        };
                        if field == loc_field {
                            if movable && !session.detached_placed.contains(&id) {
                                let loc = inst.val(&pair[1]);
                                if loc.tag == OBJ && !is_tile(loc.data) && session.fresh_objs.contains(&loc.data) {
                                    set_loc(f, id, loc);
                                } else {
                                    session.deferred_loc_vals.push((id, loc));
                                }
                            }
                            continue;
                        }
                        if skip_fields.contains(&field) {
                            continue;
                        }
                        let mut v = inst.val(&pair[1]);
                        if v.tag == NUM && time_fields.contains(&field) && v.as_f32() > 0.0 {
                            v = Val::num(v.as_f32() + session.time_shift);
                        }
                        if has_appearance && field == filters_id && v.tag == LIST {
                            cx.vm.attach_restored_filter_list(f, id, v);
                            session.writes += 1;
                            continue;
                        }
                        // Defer vis_contents, vis_locs, and particles until CommitPostTurfs so
                        // detached movables never mutate live vis_locs, Server::dm_vis, or
                        // world.particle_holders while yielding across ticks before commit.
                        if field == vis_contents_id
                            || field == vis_locs_id
                            || particles_id == Some(field)
                        {
                            session.deferred_live_fields.push((id, field, v));
                            session.writes += 1;
                            continue;
                        }
                        frame.set_cache(target);
                        session.writes += 1;
                        if let Err(e) = cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth) {
                            *session.write_errors.entry(format!("{}: {e}", cx.vm.string_of(field))).or_default() += 1;
                        }
                    }
                    if let Some(v_arr) = o.get(7).and_then(|e| e.get("verbs")).and_then(Value::as_array) {
                        let items: Vec<Val> = v_arr.iter().map(|v| inst.val(v)).collect();
                        let list_id = f.push_list(items);
                        f.world.verb_lists.borrow_mut().insert(list_id);
                        heap.set(id, verbs_id, Val { tag: LIST, data: list_id });
                    }
                    let word = o[5].as_u64().unwrap_or(0);
                    f.world.dir_set.set_bits(
                        id,
                        AppearanceBits {
                            visible: word & 0x4 != 0,
                            dir_valid: word & 0x200 != 0,
                            preserve_dir: word & 0x20000 != 0,
                        },
                    );
                    if (session.cursor & 7) == 7 && ms(started) >= budget_ms {
                        break 'outer;
                    }
                }
                for &(fid, owner_ix) in &session.filter_owners_to_link {
                    if let Some(&owner_id) = inst.objs.get(owner_ix as usize)
                        && owner_id != NONE
                        && !is_tile(owner_id)
                    {
                        cx.vm.attach_filter_owner(fid, owner_id);
                    }
                }
                session.phase = SessionPhase::ReadyToCommit;
                session.cursor = 0;
            }
        }
    }

    session.state = inst.into_state();
    let slice_ms = ms(started);
    session.record_slice(slice_ms);

    if let Some(msg) = err {
        cleanup_aborted_session(cx, session);
        return Err(msg);
    }

    let done = session.phase == SessionPhase::ReadyToCommit;
    let phase_name = session.phase.as_str();
    cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);

    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("ok", api::make_num(1.0)),
            ("done", api::make_num(if done { 1.0 } else { 0.0 })),
            ("phase", api::make_text(cx, phase_name)),
            ("slice_ms", api::make_num(slice_ms)),
        ],
    )))
}

fn cleanup_aborted_session(cx: &BridgeCx, session: InstallSession) {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let f = cx.frame;
    for &lid in &session.state.lists {
        if lid != NONE && lists.is_live(lid) {
            lists.clear(lid);
        }
    }
    for &(lid, _) in &session.copies {
        if lid != NONE && lists.is_live(lid) {
            lists.clear(lid);
        }
    }
    for &id in &session.state.objs {
        if id != NONE && !is_tile(id) && heap.class_of(id).is_some() {
            set_loc(f, id, Val::null());
            heap.clear(id);
        }
    }
    for &id in &session.state.objs {
        if id != NONE && !is_tile(id) && heap.class_of(id).is_some() {
            cx.vm.forget_object(id);
            heap.tombstone(id);
        }
    }
    cx.vm.engine.jobs.defer_drop(session.doc);
}

/// `rd_ho_session_abort(handle, return_to_pool = 1)`: discard a detached install session cleanly
/// with zero live map mutations and zero leaked atoms/datums/lists. Refuses to abort once commit
/// has started so partially replaced turfs/objects are never left tombstoned without Delete deltas.
pub(super) fn session_abort(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = args[0].as_f32() as u32;
    let return_to_pool = args.get(1).is_none_or(|v| v.truthy());
    let Some(mut session) = cx.vm.engine.handover.sessions.borrow_mut().remove(&handle) else {
        return Ok(BridgeOut::Value(api::make_num(0.0)));
    };
    if matches!(
        session.phase,
        SessionPhase::CommitTurfs
            | SessionPhase::CommitPostTurfs
            | SessionPhase::CommitRegs
            | SessionPhase::CommitSemantics
    ) {
        cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);
        return Err("cannot abort handover session after commit has started".into());
    }
    if return_to_pool
        && let Some(entry) = session.pool_entry.take()
    {
        pool::return_entry(entry);
    }
    cleanup_aborted_session(cx, session);
    Ok(BridgeOut::Value(api::make_num(1.0)))
}

/// `rd_ho_session_commit(handle)`: run the full commit to completion in a single call.
pub(super) fn session_commit(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = args[0].as_f32() as u32;
    session_commit_inner(cx, handle, f64::INFINITY)
}

/// `rd_ho_session_commit_step(handle, budget_ms)`: incrementally replace turfs + write turf fields,
/// install native lighting, replay ruled registrations, and collect semantic join lists within a
/// bounded wall-time budget. Returns `done = 0` until the final slice returns `done = 1` and the
/// full semantic join tables (identical to `rd_ho_session_commit`).
pub(crate) fn session_commit_step(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let handle = args[0].as_f32() as u32;
    let budget_ms = f64::from(args[1].as_f32()).clamp(0.5, 50.0);
    session_commit_inner(cx, handle, budget_ms)
}

fn session_commit_inner(cx: &BridgeCx, handle: u32, budget_ms: f64) -> BridgeResult {
    let started = Instant::now();
    let Some(mut session) = cx.vm.engine.handover.sessions.borrow_mut().remove(&handle) else {
        return Err(format!("unknown handover session {handle}"));
    };
    if !matches!(
        session.phase,
        SessionPhase::ReadyToCommit
            | SessionPhase::CommitTurfs
            | SessionPhase::CommitPostTurfs
            | SessionPhase::CommitRegs
            | SessionPhase::CommitSemantics
    ) {
        cleanup_aborted_session(cx, session);
        return Err("handover session is not ready to commit".into());
    }

    if session.phase == SessionPhase::ReadyToCommit {
        session.pool_entry = None;
        for (cid, tid) in std::mem::take(&mut session.deferred_turf_locs) {
            session.turf_movables.entry(tid).or_default().push(cid);
        }
        session.replaced_turfs.reserve(session.turfs.len());
        session.phase = SessionPhase::CommitTurfs;
        session.cursor = 0;
        session.commit_sub_cursor = 0;
        session.commit_batch_appended.clear();
    }

    let doc = Arc::clone(&session.doc);
    let empty = Vec::new();
    let rows = |key: &str| doc[key].as_array().unwrap_or(&empty);
    let objects = rows("objs");
    let ext_rows = rows("ext");
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let f = cx.frame;
    let type_field = cx.vm.type_field;
    let loc_field = f.world.loc_id_spatial;
    let verbs_id = cx.vm.special_list_ids()[2];
    let filters_id = cx.vm.special_list_ids()[3];
    let globals = cx.vm.engine.handover.globals_map(cx);
    let rules = &session.compiled.rules;
    let time_fields = &session.compiled.time_fields;
    let skip_fields = &session.compiled.skip_fields;
    let time_shift = session.time_shift;
    let ground_area_name = doc["ground_area"].as_str().unwrap_or("ground_area");
    let ground_area_anchor = session.anchors.get(ground_area_name).copied();
    let mut inst = Inst::from_state(cx, &doc, std::mem::take(&mut session.state));

    'commit: loop {
        match session.phase {
            SessionPhase::CommitTurfs => {
                let baseturfs_field_id = cx.vm.string_ids("baseturfs").first().copied();
                while session.cursor < session.turfs.len() {
                    let (i, id, class) = session.turfs[session.cursor];
                    session.cursor += 1;
                    let o = &objects[i];
                    let old_area = heap.own(id, loc_field).unwrap_or_else(Val::null);
                    let old_class = heap.class_of(id);
                    let old_bt = baseturfs_field_id
                        .and_then(|fid| heap.get(id, fid))
                        .unwrap_or_else(Val::null);
                    let mut area_value = Val::null();
                    for pair in o[3].as_array().unwrap_or(&empty) {
                        if inst.field(&pair[0]) == Some(loc_field) {
                            area_value = inst.val(&pair[1]);
                        }
                    }
                    if session.area_noop_keep_existing
                        && ground_area_anchor.is_some()
                        && Some(area_value) == ground_area_anchor
                        && old_area.tag == OBJ
                    {
                        area_value = old_area;
                    }
                    if area_value.tag != OBJ {
                        inst.miss("turf without an area");
                        continue;
                    }
                    if let Some(tiles) = cx.vm.world.tiles.as_deref() {
                        crate::engine::level::vertical::retire_air(cx.vm, tiles, id);
                    }
                    cx.vm.appearances.borrow_mut().forget_snapshot(id);
                    cx.vm.forget_animation_target(id);
                    cx.vm.forget_owned_filters(id);
                    cx.vm.world.ref_counts.borrow_mut().forget_finalizer(id);
                    cx.vm.vis_forget(id);
                    if area_value != old_area {
                        set_loc(f, id, area_value);
                        if old_area.tag == OBJ {
                            session.area_changes.push((id, old_area, area_value));
                        }
                    }
                    let kind = inst.val(&o[2]);
                    heap.replace(id, class, &[(type_field, kind), (loc_field, area_value)]);
                    f.world.dir_set.init_image_family(id, class);
                    f.world.light_turf_replaced(id);
                    f.world.liquid_turf_replaced(id);
                    f.world.note_mutation(MapMutation::Visual(id));
                    session.replaced_turfs.push(id);

                    // Immediately populate this turf's fields & verbs before any yield so
                    // no tick ever observes a half-initialized tile.
                    let target = Val::object(id);
                    let has_appearance = cx.vm.has_appearance_var(f, target);
                    let mut frame = cx.vm.standalone_frame(target, cx.depth);
                    for pair in o[3].as_array().unwrap_or(&empty) {
                        let Some(field) = inst.field(&pair[0]) else {
                            inst.miss("field with an unknown name");
                            continue;
                        };
                        if field == loc_field || skip_fields.contains(&field) {
                            continue;
                        }
                        let mut v = inst.val(&pair[1]);
                        if baseturfs_field_id == Some(field) && !session.pad_baseturfs_prefix.is_empty() {
                            v = rebase_baseturfs_val(
                                cx,
                                &globals,
                                old_class,
                                old_bt,
                                v,
                                &session.pad_baseturfs_prefix,
                                false,
                            );
                        }
                        if v.tag == NUM && time_fields.contains(&field) && v.as_f32() > 0.0 {
                            v = Val::num(v.as_f32() + time_shift);
                        }
                        if has_appearance && field == filters_id && v.tag == LIST {
                            cx.vm.attach_restored_filter_list(f, id, v);
                            session.writes += 1;
                            continue;
                        }
                        frame.set_cache(target);
                        session.writes += 1;
                        if let Err(e) = cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth) {
                            *session.write_errors.entry(format!("{}: {e}", cx.vm.string_of(field))).or_default() += 1;
                        }
                    }
                    if let Some(v_arr) = o.get(7).and_then(|e| e.get("verbs")).and_then(Value::as_array) {
                        let items: Vec<Val> = v_arr.iter().map(|v| inst.val(v)).collect();
                        let list_id = f.push_list(items);
                        f.world.verb_lists.borrow_mut().insert(list_id);
                        heap.set(id, verbs_id, Val { tag: LIST, data: list_id });
                    }
                    if let Some(tiles) = cx.vm.world.tiles.as_deref() {
                        crate::engine::level::vertical::replaced(cx.vm, tiles, id);
                    }
                    if let Some(mobs) = session.turf_movables.remove(&id) {
                        for cid in mobs {
                            set_loc(f, cid, Val::object(id));
                        }
                    }
                    if (session.cursor & 3) == 3 && ms(started) >= budget_ms {
                        break 'commit;
                    }
                }
                session.phase = SessionPhase::CommitPostTurfs;
                session.post_turf_stage = PostTurfStage::Prepare;
                session.cursor = 0;
                session.commit_sub_cursor = 0;
            }
            SessionPhase::CommitPostTurfs => {
                loop {
                    match session.post_turf_stage {
                        PostTurfStage::Prepare => {
                            session.pending_turf_movables.clear();
                            for (tid, mobs) in session.turf_movables.drain() {
                                for cid in mobs {
                                    session.pending_turf_movables.push((cid, tid));
                                }
                            }
                            session.pending_fresh_created.clear();
                            session.pending_fresh_created.reserve(session.fresh_objs.len());
                            for &id in &session.fresh_objs {
                                if matches!(heap.kind_of(id), 0x08 | 0x09) {
                                    session.pending_fresh_created.push(id);
                                }
                            }
                            session.post_turf_stage = PostTurfStage::Movables;
                            session.cursor = 0;
                        }
                        PostTurfStage::Movables => {
                            while session.cursor < session.pending_turf_movables.len() {
                                let (cid, tid) = session.pending_turf_movables[session.cursor];
                                session.cursor += 1;
                                set_loc(f, cid, Val::object(tid));
                                if (session.cursor & 31) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.pending_turf_movables.clear();
                            session.post_turf_stage = PostTurfStage::DeferredLocs;
                            session.cursor = 0;
                        }
                        PostTurfStage::DeferredLocs => {
                            while session.cursor < session.deferred_loc_vals.len() {
                                let (cid, loc) = session.deferred_loc_vals[session.cursor];
                                session.cursor += 1;
                                set_loc(f, cid, loc);
                                if (session.cursor & 31) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.deferred_loc_vals.clear();
                            session.post_turf_stage = PostTurfStage::DeferredLiveFields;
                            session.cursor = 0;
                        }
                        PostTurfStage::DeferredLiveFields => {
                            while session.cursor < session.deferred_live_fields.len() {
                                let (id, field, v) = session.deferred_live_fields[session.cursor];
                                session.cursor += 1;
                                let target = Val::object(id);
                                let mut frame = cx.vm.standalone_frame(target, cx.depth);
                                frame.set_cache(target);
                                if let Err(e) = cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth) {
                                    *session
                                        .write_errors
                                        .entry(format!("{}: {e}", cx.vm.string_of(field)))
                                        .or_default() += 1;
                                }
                                if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.deferred_live_fields.clear();
                            session.post_turf_stage = PostTurfStage::FreshCreated;
                            session.cursor = 0;
                        }
                        PostTurfStage::FreshCreated => {
                            while session.cursor < session.pending_fresh_created.len() {
                                let id = session.pending_fresh_created[session.cursor];
                                session.cursor += 1;
                                f.world.note_mutation(MapMutation::Created(id));
                                if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.pending_fresh_created.clear();
                            session.post_turf_stage = PostTurfStage::AreaOverrides;
                            session.cursor = 0;
                        }
                        PostTurfStage::AreaOverrides => {
                            let ao_rows = rows("area_overrides");
                            while session.cursor < ao_rows.len() {
                                let row = &ao_rows[session.cursor];
                                session.cursor += 1;
                                let plane = row[0].as_u64().unwrap_or(0) as usize;
                                let dx = row[1].as_i64().unwrap_or(0) as i32;
                                let dy = row[2].as_i64().unwrap_or(0) as i32;
                                let Some(&(px, py, pz)) = inst.planes.get(plane) else { continue };
                                let Some(tid) = cx.vm.turf_at(px + dx, py + dy, pz) else { continue };
                                let new_area = inst.val(&row[3]);
                                let old_area = heap.own(tid, loc_field).unwrap_or_else(Val::null);
                                if new_area.tag == OBJ && new_area != old_area {
                                    set_loc(f, tid, new_area);
                                    if old_area.tag == OBJ {
                                        session.area_changes.push((tid, old_area, new_area));
                                    }
                                }
                                if (session.cursor & 31) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.post_turf_stage = PostTurfStage::StaticGlobals;
                            session.cursor = 0;
                        }
                        PostTurfStage::StaticGlobals => {
                            let sg_rows = rows("init_static_globals");
                            while session.cursor < sg_rows.len() {
                                let row = &sg_rows[session.cursor];
                                session.cursor += 1;
                                if let Some(slot) = row[0].as_u64() {
                                    let slot = slot as usize;
                                    let is_null = f.world.globals.borrow().get(slot).is_some_and(|v| v.tag == 0);
                                    if is_null {
                                        let raw = &row[1];
                                        let lv = if raw
                                            .as_array()
                                            .and_then(|a| a.first())
                                            .and_then(Value::as_str)
                                            .is_some()
                                        {
                                            inst.decode_coa_val(raw)
                                        } else {
                                            inst.decode_pure_list(raw)
                                        };
                                        if lv.tag != 0 {
                                            set_global_tracked(cx, slot, lv);
                                        }
                                    }
                                }
                                if (session.cursor & 7) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.post_turf_stage = PostTurfStage::NoopDeltas;
                            session.cursor = 0;
                        }
                        PostTurfStage::NoopDeltas => {
                            let nd_rows = rows("noop_deltas");
                            if !nd_rows.is_empty() {
                                let overlays_id = cx.vm.special_list_ids()[0];
                                let managed_id = cx.vm.string_ids("managed_overlays").first().copied();
                                let baseturfs_id = cx.vm.string_ids("baseturfs").first().copied();
                                let dyn_lum_id = cx.vm.string_ids("dynamic_lumcount").first().copied();
                                let traits_id = cx.vm.string_ids("_status_traits").first().copied();
                                let light_on_id = cx.vm.string_ids("light_on").first().copied();
                                let light_range_id = cx.vm.string_ids("light_range").first().copied();
                                let light_power_id = cx.vm.string_ids("light_power").first().copied();
                                let light_color_id = cx.vm.string_ids("light_color").first().copied();
                                let light_changed_id = cx.vm.string_ids("rd_light_changed_at").first().copied();
                                let turf_flags_id = cx.vm.string_ids("turf_flags").first().copied();
                                let exp_res_id = cx.vm.string_ids("explosive_resistance").first().copied();
                                while session.cursor < nd_rows.len() {
                                    let row = &nd_rows[session.cursor];
                                    session.cursor += 1;
                                    let plane = row[0].as_u64().unwrap_or(0) as usize;
                                    let dx = row[1].as_i64().unwrap_or(0) as i32;
                                    let dy = row[2].as_i64().unwrap_or(0) as i32;
                                    let Some(&(px, py, pz)) = inst.planes.get(plane) else { continue };
                                    let Some(tid) = cx.vm.turf_at(px + dx, py + dy, pz) else { continue };
                                    let new_ovs: Vec<Val> = row[3]
                                        .as_array()
                                        .map(|arr| arr.iter().map(|v| inst.val(v)).collect())
                                        .unwrap_or_default();
                                    if !new_ovs.is_empty() {
                                        let mut merged = heap
                                            .own(tid, overlays_id)
                                            .filter(|v| v.tag == LIST && v.data != NONE && lists.is_live(v.data))
                                            .map(|v| lists.with_positions(v.data, <[Val]>::to_vec))
                                            .unwrap_or_default();
                                        merged.extend(new_ovs);
                                        let tmp_list = lists.create(merged, false);
                                        let target = Val::object(tid);
                                        let mut frame = cx.vm.standalone_frame(target, cx.depth);
                                        frame.set_cache(target);
                                        let _ = cx.vm.assign(
                                            &mut frame,
                                            Var::Field(overlays_id),
                                            Val { tag: LIST, data: tmp_list },
                                            cx.depth,
                                        );
                                    }
                                    if !row[4].is_null()
                                        && let Some(mid) = managed_id
                                    {
                                        let nm = if let Some(a) = row[4].as_array()
                                            && a.first().and_then(Value::as_str) == Some("OVL")
                                        {
                                            let items: Vec<Val> = a
                                                .get(1)
                                                .and_then(Value::as_array)
                                                .map(|arr| arr.iter().map(|v| inst.val(v)).collect())
                                                .unwrap_or_default();
                                            Val { tag: LIST, data: lists.create(items, false) }
                                        } else {
                                            inst.val(&row[4])
                                        };
                                        if nm.tag != 0 {
                                            match heap.own(tid, mid) {
                                                Some(cur) if cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data) => {
                                                    if nm.tag == LIST && nm.data != NONE && lists.is_live(nm.data) {
                                                        let items = lists.with_positions(nm.data, <[Val]>::to_vec);
                                                        lists.append(cur.data, &items, &lists.values_of(nm.data));
                                                    } else {
                                                        lists.append(cur.data, &[nm], &[]);
                                                    }
                                                }
                                                Some(cur) if cur.tag != 0 => {
                                                    let mut items = vec![cur];
                                                    if nm.tag == LIST && nm.data != NONE && lists.is_live(nm.data) {
                                                        items.extend(lists.with_positions(nm.data, <[Val]>::to_vec));
                                                    } else {
                                                        items.push(nm);
                                                    }
                                                    let combined = lists.create(items, false);
                                                    heap.set(tid, mid, Val { tag: LIST, data: combined });
                                                }
                                                _ => {
                                                    heap.set(tid, mid, nm);
                                                }
                                            }
                                        }
                                    }
                                    if let Some(bt_val) = row.get(5)
                                        && !bt_val.is_null()
                                        && let Some(btid) = baseturfs_id
                                    {
                                        let old_bt = heap.get(tid, btid).unwrap_or_else(Val::null);
                                        let nb = rebase_baseturfs_val(
                                            cx,
                                            &globals,
                                            heap.class_of(tid),
                                            old_bt,
                                            inst.decode_coa_val(bt_val),
                                            &session.pad_baseturfs_raw,
                                            true,
                                        );
                                        if nb.tag != 0 {
                                            heap.set(tid, btid, nb);
                                        }
                                    }
                                    if let Some(dyn_val) = row.get(6).and_then(Value::as_f64)
                                        && let Some(dlid) = dyn_lum_id
                                    {
                                        let cur = heap.own(tid, dlid).filter(|v| v.tag == NUM).map_or(0.0, |v| v.as_f32());
                                        heap.set(tid, dlid, Val::num(cur + dyn_val as f32));
                                    }
                                    if let Some(tr_arr) = row.get(7).and_then(Value::as_array)
                                        && let Some(tfid) = traits_id
                                    {
                                        let tmap = match heap.own(tid, tfid) {
                                            Some(v) if v.tag == LIST && v.data != NONE && lists.is_live(v.data) => v.data,
                                            _ => {
                                                let l = lists.create(Vec::new(), false);
                                                heap.set(tid, tfid, Val { tag: LIST, data: l });
                                                l
                                            }
                                        };
                                        for pair in tr_arr {
                                            let Some(pa) = pair.as_array() else { continue };
                                            let k = inst.val(&pa[0]);
                                            let srcs: Vec<Val> = pa
                                                .get(1)
                                                .and_then(Value::as_array)
                                                .map(|arr| arr.iter().map(|v| inst.val(v)).collect())
                                                .unwrap_or_default();
                                            match lists.get(tmap, k) {
                                                Some(cur) if cur.tag == LIST && cur.data != NONE && lists.is_live(cur.data) => {
                                                    let existing = lists.with_positions(cur.data, <[Val]>::to_vec);
                                                    let add: Vec<Val> = srcs.into_iter().filter(|s| !existing.contains(s)).collect();
                                                    if !add.is_empty() {
                                                        lists.append(cur.data, &add, &[]);
                                                    }
                                                }
                                                _ => {
                                                    let sl = lists.create(srcs, false);
                                                    lists.set(tmap, k, Val { tag: LIST, data: sl });
                                                }
                                            }
                                        }
                                    }
                                    if let Some(la) = row.get(8).and_then(Value::as_array)
                                        && la.len() >= 5
                                    {
                                        if let Some(fid) = light_on_id {
                                            let lv = inst.val(&la[0]);
                                            heap.set(tid, fid, lv);
                                            if !lv.truthy() {
                                                f.world.light_deleted(tid);
                                            }
                                        }
                                        if let Some(fid) = light_range_id { heap.set(tid, fid, inst.val(&la[1])); }
                                        if let Some(fid) = light_power_id { heap.set(tid, fid, inst.val(&la[2])); }
                                        if let Some(fid) = light_color_id { heap.set(tid, fid, inst.val(&la[3])); }
                                        if let Some(fid) = light_changed_id {
                                            let mut lv = inst.val(&la[4]);
                                            if lv.tag == NUM && lv.as_f32() > 0.0 {
                                                lv = Val::num(lv.as_f32() + time_shift);
                                            }
                                            heap.set(tid, fid, lv);
                                        }
                                    }
                                    if let Some(add_flags) = row.get(9).and_then(Value::as_u64)
                                        && add_flags != 0
                                        && let Some(fid) = turf_flags_id
                                    {
                                        let cur = heap.get(tid, fid).filter(|v| v.tag == NUM).map_or(0, |v| v.as_f32() as u32);
                                        heap.set(tid, fid, Val::num((cur | (add_flags as u32)) as f32));
                                    }
                                    if let Some(delta_er) = row.get(11).and_then(Value::as_f64)
                                        && let Some(fid) = exp_res_id
                                    {
                                        let cur = heap.get(tid, fid).filter(|v| v.tag == NUM).map_or(0.0, |v| v.as_f32());
                                        heap.set(tid, fid, Val::num(cur + delta_er as f32));
                                    }
                                    if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                        break 'commit;
                                    }
                                }
                            }
                            session.post_turf_stage = PostTurfStage::FilterOwners;
                            session.cursor = 0;
                        }
                        PostTurfStage::FilterOwners => {
                            while session.cursor < session.filter_owners_to_link.len() {
                                let (fid, owner_ix) = session.filter_owners_to_link[session.cursor];
                                session.cursor += 1;
                                if let Some(&owner_id) = inst.objs.get(owner_ix as usize)
                                    && owner_id != NONE
                                    && is_tile(owner_id)
                                {
                                    cx.vm.attach_filter_owner(fid, owner_id);
                                }
                                if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.post_turf_stage = PostTurfStage::LightingFixup;
                            session.cursor = 0;
                        }
                        PostTurfStage::LightingFixup => {
                            if session.origin_z != session.target_z
                                && session.target_z >= 1
                                && !session.lighting_objs.is_empty()
                                && let Some(affected_id) = cx.vm.string_ids("affected_turf").first().copied()
                                && let Some(underlay_id) = cx.vm.string_ids("current_underlay").first().copied()
                                && let Some(layer_id) = cx.vm.string_ids("layer").first().copied()
                            {
                                let underlays_id = cx.vm.special_list_ids()[1];
                                let target_layer = Val::num((session.target_z as f32) * 0.01);
                                while session.cursor < session.lighting_objs.len() {
                                    let id = session.lighting_objs[session.cursor];
                                    session.cursor += 1;
                                    fixup_one_lighting_object_layer(
                                        cx,
                                        id,
                                        affected_id,
                                        underlay_id,
                                        layer_id,
                                        underlays_id,
                                        target_layer,
                                    );
                                    if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                        break 'commit;
                                    }
                                }
                            }
                            session.lighting_objs.clear();
                            session.post_turf_stage = PostTurfStage::LightingPrepare;
                            session.cursor = 0;
                        }
                        PostTurfStage::LightingPrepare => {
                            let light_receivers: Vec<u32> = doc["light"]["receivers"]
                                .as_array()
                                .unwrap_or(&empty)
                                .iter()
                                .filter_map(|i| inst.objs.get(i.as_u64()? as usize).copied())
                                .filter(|&id| id != NONE && is_tile(id))
                                .collect();
                            session.pending_light_clear_spans =
                                lighting::handover_prepare_clear_spans(cx, &session.replaced_turfs, &light_receivers);
                            session.pending_light_recv_spans = lighting::handover_coalesce_spans(&light_receivers);
                            session.pending_light_sources = doc["light"]["sources"]
                                .as_array()
                                .unwrap_or(&empty)
                                .iter()
                                .filter_map(|row| {
                                    let id = inst
                                        .objs
                                        .get(row[0].as_u64()? as usize)
                                        .copied()
                                        .filter(|&id| id != NONE)?;
                                    let mut numbers = [0f32; 10];
                                    for (slot, n) in numbers.iter_mut().zip(row[1].as_array()?) {
                                        *slot = n.as_f64()? as f32;
                                    }
                                    Some((id, numbers))
                                })
                                .collect();
                            session.post_turf_stage = PostTurfStage::LightingClearSpans;
                            session.cursor = 0;
                            if ms(started) >= budget_ms {
                                break 'commit;
                            }
                        }
                        PostTurfStage::LightingClearSpans => {
                            const SPAN_CHUNK: usize = 8;
                            while session.cursor < session.pending_light_clear_spans.len() {
                                let end = (session.cursor + SPAN_CHUNK).min(session.pending_light_clear_spans.len());
                                lighting::handover_apply_receiver_spans(
                                    cx,
                                    &session.pending_light_clear_spans[session.cursor..end],
                                    false,
                                );
                                session.cursor = end;
                                if ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.pending_light_clear_spans.clear();
                            session.post_turf_stage = PostTurfStage::LightingRecvSpans;
                            session.cursor = 0;
                        }
                        PostTurfStage::LightingRecvSpans => {
                            const SPAN_CHUNK: usize = 8;
                            while session.cursor < session.pending_light_recv_spans.len() {
                                let end = (session.cursor + SPAN_CHUNK).min(session.pending_light_recv_spans.len());
                                lighting::handover_apply_receiver_spans(
                                    cx,
                                    &session.pending_light_recv_spans[session.cursor..end],
                                    true,
                                );
                                session.cursor = end;
                                if ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.pending_light_recv_spans.clear();
                            session.post_turf_stage = PostTurfStage::LightingSources;
                            session.cursor = 0;
                        }
                        PostTurfStage::LightingSources => {
                            const SRC_CHUNK: usize = 8;
                            while session.cursor < session.pending_light_sources.len() {
                                let end = (session.cursor + SRC_CHUNK).min(session.pending_light_sources.len());
                                lighting::handover_apply_sources(
                                    cx,
                                    &session.pending_light_sources[session.cursor..end],
                                );
                                session.cursor = end;
                                if ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.pending_light_sources.clear();
                            session.phase = SessionPhase::CommitRegs;
                            session.reg_stage = RegStage::InSigProcs;
                            session.cursor = 0;
                            session.commit_sub_cursor = 0;
                            session.commit_batch_appended.clear();
                            break;
                        }
                    }
                }
                if ms(started) >= budget_ms {
                    break 'commit;
                }
            }
            SessionPhase::CommitRegs => {
                // Wire external signal listeners (`InSigProcs`, then `InListen`) and field/global
                // ties BEFORE `InLists` registers mobs/machines/effects into processing subsystems,
                // so a tick yield between slices can never dispatch `_SendSignal` on a live atom
                // whose external listener does not yet have its `_signal_procs` entry merged.
                loop {
                    match session.reg_stage {
                        RegStage::InSigProcs => {
                            let signal_procs_id = cx.vm.string_ids("_signal_procs").first().copied().unwrap_or(0);
                            let sp_rows = rows("in_sig_procs");
                            while session.cursor < sp_rows.len() {
                                let idx = session.cursor;
                                session.cursor += 1;
                                let row = &sp_rows[idx];
                                let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
                                let holder = inst.exts.get(at).copied().unwrap_or_else(Val::null);
                                if session.sig_proc_actions[idx].is_some_and(RuleAction::is_skip)
                                    || holder.tag != OBJ
                                    || signal_procs_id == 0
                                {
                                    continue;
                                }
                                let target = inst.val(&row[1]);
                                let pairs: Vec<(Val, Val)> = row[2]
                                    .as_array()
                                    .unwrap_or(&empty)
                                    .iter()
                                    .map(|p| (inst.val(&p[0]), inst.val(&p[1])))
                                    .collect();
                                apply_sig_procs_merge(cx, holder.data, signal_procs_id, target, &pairs);
                                if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.reg_stage = RegStage::InListen;
                            session.cursor = 0;
                        }
                        RegStage::InListen => {
                            let listen_lookup_id = cx.vm.string_ids("_listen_lookup").first().copied().unwrap_or(0);
                            let listen_rows = rows("in_listen");
                            while session.cursor < listen_rows.len() {
                                let idx = session.cursor;
                                session.cursor += 1;
                                let row = &listen_rows[idx];
                                let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
                                let holder = inst.exts.get(at).copied().unwrap_or_else(Val::null);
                                if session.listen_actions[idx].is_some_and(RuleAction::is_skip)
                                    || holder.tag != OBJ
                                    || listen_lookup_id == 0
                                {
                                    continue;
                                }
                                apply_listen_merge(cx, holder.data, listen_lookup_id, inst.val(&row[1]), inst.val(&row[2]));
                                if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.reg_stage = RegStage::InFields;
                            session.cursor = 0;
                        }
                        RegStage::InFields => {
                            let in_fields_rows = rows("in_fields");
                            while session.cursor < in_fields_rows.len() {
                                let idx = session.cursor;
                                session.cursor += 1;
                                let row = &in_fields_rows[idx];
                                let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
                                let holder = inst.exts.get(at).copied().unwrap_or_else(Val::null);
                                let Some(field) = inst.field(&row[1]) else { continue };
                                let action = session.field_actions[idx];
                                if action.is_some_and(RuleAction::is_skip) || holder.tag != OBJ {
                                    continue;
                                }
                                let v = inst.val(&row[2]);
                                match heap.own(holder.data, field) {
                                    Some(cur) if cur == v => {}
                                    Some(cur) if cur.tag == LIST && v.tag == LIST => {
                                        if action == Some(RuleAction::MergeAssocList) {
                                            merge_assoc_list_field(cx, cur.data, v.data);
                                        } else {
                                            let items = lists.with_positions(v.data, <[Val]>::to_vec);
                                            lists.append(cur.data, &items, &lists.values_of(v.data));
                                        }
                                    }
                                    Some(cur) if cur.tag != 0 && action != Some(RuleAction::Overwrite) => {}
                                    _ => {
                                        let mut frame = cx.vm.standalone_frame(holder, cx.depth);
                                        frame.set_cache(holder);
                                        let _ = cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth);
                                    }
                                }
                                if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.reg_stage = RegStage::InGlobals;
                            session.cursor = 0;
                        }
                        RegStage::InGlobals => {
                            let g_rows = rows("in_globals");
                            while session.cursor < g_rows.len() {
                                let idx = session.cursor;
                                session.cursor += 1;
                                let row = &g_rows[idx];
                                let action = session.global_actions[idx];
                                if action.is_some_and(RuleAction::is_skip) || (!rules.strict && action.is_none()) {
                                    continue;
                                }
                                if let Some(slot) = row[1].as_u64() {
                                    let v = inst.val(&row[2]);
                                    if let Some(cell) = f.world.globals.borrow().get(slot as usize).copied()
                                        && (cell.tag == 0 || cell == v)
                                    {
                                        set_global_tracked(cx, slot as usize, v);
                                    }
                                }
                                if (session.cursor & 15) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.reg_stage = RegStage::InLists;
                            session.cursor = 0;
                            session.commit_sub_cursor = 0;
                            session.commit_batch_appended.clear();
                        }
                        RegStage::InLists => {
                            let in_lists_rows = rows("in_lists");
                            let target_z = session.target_z;
                            while session.cursor < in_lists_rows.len() {
                                let idx = session.cursor;
                                let row = &in_lists_rows[idx];
                                let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
                                let mut holder = inst.exts.get(at).copied().unwrap_or_else(Val::null);
                                let entries = row[1].as_array().unwrap_or(&empty);
                                let (action, shift_time) = match session.list_actions[idx] {
                                    Some((a, st)) => (Some(a), st),
                                    None => (None, false),
                                };
                                if action.is_some_and(RuleAction::is_skip) {
                                    session.cursor += 1;
                                    session.commit_sub_cursor = 0;
                                    session.commit_batch_appended.clear();
                                    continue;
                                }
                                if action.is_some_and(RuleAction::is_z_indexed)
                                    && let Some(erow) = ext_rows.get(at)
                                    && let Some(steps) = erow["p"].as_array()
                                    && steps.len() >= 2
                                {
                                    let parent = inst.resolve_steps(&steps[..steps.len() - 1], &session.anchors, &globals);
                                    if parent.tag == LIST
                                        && let Some(sub) = ensure_z_sublist(cx, parent.data, target_z)
                                    {
                                        holder = Val { tag: LIST, data: sub };
                                    }
                                }
                                if holder.tag != LIST
                                    && session.auto_vivify_exts.contains(&at)
                                    && let Some(erow) = ext_rows.get(at)
                                    && let Some(steps) = erow["p"].as_array()
                                    && !steps.is_empty()
                                {
                                    let last = &steps[steps.len() - 1];
                                    match last[0].as_str() {
                                        Some("g") if steps.len() == 1 => {
                                            let slot = last[2].as_u64().map(|n| n as usize)
                                                .or_else(|| last[1].as_str().and_then(|name| globals.get(name).copied()));
                                            if let Some(slot) = slot {
                                                let cur = cx.frame.world.globals.borrow().get(slot).copied().unwrap_or_else(Val::null);
                                                let lv = if cur.tag == LIST {
                                                    cur
                                                } else {
                                                    let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                                                    set_global_tracked(cx, slot, fresh);
                                                    fresh
                                                };
                                                holder = lv;
                                                if at < inst.exts.len() {
                                                    inst.exts[at] = lv;
                                                }
                                            }
                                        }
                                        Some("k") if steps.len() >= 2 => {
                                            let parent = inst.resolve_steps(&steps[..steps.len() - 1], &session.anchors, &globals);
                                            if parent.tag == LIST && inst.key_deps_ready(&last[1]) {
                                                let k = inst.val(&last[1]);
                                                let lv = lists.get(parent.data, k).filter(|v| v.tag == LIST).unwrap_or_else(|| {
                                                    let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                                                    lists.set(parent.data, k, fresh);
                                                    fresh
                                                });
                                                holder = lv;
                                                if at < inst.exts.len() {
                                                    inst.exts[at] = lv;
                                                }
                                            }
                                        }
                                        Some("f") if steps.len() >= 2 => {
                                            let parent = inst.resolve_steps(&steps[..steps.len() - 1], &session.anchors, &globals);
                                            if parent.tag == OBJ
                                                && let Some(fid) = inst.field(&last[1])
                                            {
                                                let lv = heap.own(parent.data, fid).filter(|v| v.tag == LIST).unwrap_or_else(|| {
                                                    let fresh = Val { tag: LIST, data: lists.create(Vec::new(), false) };
                                                    heap.set(parent.data, fid, fresh);
                                                    fresh
                                                });
                                                holder = lv;
                                                if at < inst.exts.len() {
                                                    inst.exts[at] = lv;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                if holder.tag != LIST {
                                    session.cursor += 1;
                                    session.commit_sub_cursor = 0;
                                    session.commit_batch_appended.clear();
                                    continue;
                                }
                                let unique = matches!(
                                    action,
                                    Some(RuleAction::AppendUnique | RuleAction::ZIndexedAppend { unique: true })
                                );
                                let merge_assoc = matches!(action, Some(RuleAction::MergeAssocList));
                                let keep_if_present = matches!(action, Some(RuleAction::KeepIfPresent));
                                while session.commit_sub_cursor < entries.len() {
                                    let entry_i = session.commit_sub_cursor;
                                    session.commit_sub_cursor += 1;
                                    let entry = &entries[entry_i];
                                    if entry[0].as_str() == Some("i") {
                                        let v = inst.val(&entry[1]);
                                        let is_fresh = (v.tag == OBJ && session.fresh_objs.contains(&v.data))
                                            || (v.tag == LIST && session.fresh_lists.contains(&v.data));
                                        let already = if !unique {
                                            false
                                        } else if is_fresh {
                                            !session.commit_batch_appended.insert((v.tag, v.data))
                                        } else {
                                            lists.contains(holder.data, v)
                                        };
                                        if !already {
                                            lists.append(holder.data, &[v], &[]);
                                        }
                                    } else {
                                        let k = inst.val(&entry[1]);
                                        let mut v = inst.val(&entry[2]);
                                        if shift_time && v.tag == NUM && v.as_f32() > 0.0 {
                                            v = Val::num(v.as_f32() + time_shift);
                                        }
                                        match lists.get(holder.data, k) {
                                            Some(cur) if cur == v => {}
                                            Some(cur) if merge_assoc && cur.tag == LIST && v.tag == LIST => {
                                                let items = lists.with_positions(v.data, <[Val]>::to_vec);
                                                lists.append(cur.data, &items, &lists.values_of(v.data));
                                            }
                                            Some(cur) if keep_if_present && cur.tag != 0 => {}
                                            Some(cur) if cur.tag != 0 => {}
                                            _ => {
                                                lists.set(holder.data, k, v);
                                            }
                                        }
                                    }
                                    if ((entry_i & 7) == 7 || (unique && entry[0].as_str() == Some("i")))
                                        && ms(started) >= budget_ms
                                    {
                                        break 'commit;
                                    }
                                }
                                session.cursor += 1;
                                session.commit_sub_cursor = 0;
                                session.commit_batch_appended.clear();
                                if (session.cursor & 7) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.shared_holder_to_key.clear();
                            session.reg_stage = RegStage::SharedHolders;
                            session.cursor = 0;
                        }
                        RegStage::SharedHolders => {
                            while session.cursor < ext_rows.len() {
                                let i = session.cursor;
                                session.cursor += 1;
                                let row = &ext_rows[i];
                                if let Some(coa) = row.get("coa")
                                    && coa["kind"].as_str() == Some("shared_particle")
                                    && coa["is_holder"].as_bool() == Some(true)
                                    && inst.exts[i].tag == OBJ
                                    && let Some(key) = coa["key"].as_str()
                                {
                                    session.shared_holder_to_key.insert(inst.exts[i].data, key.to_owned());
                                }
                                if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                                    break 'commit;
                                }
                            }
                            session.phase = SessionPhase::CommitSemantics;
                            session.cursor = 0;
                            break;
                        }
                    }
                }
                if ms(started) >= budget_ms {
                    break 'commit;
                }
            }
            SessionPhase::CommitSemantics => {
                let spatial_key_id = cx.vm.string_ids("spatial_grid_key").first().copied();
                let vis_contents_id = cx.vm.special_list_ids()[4];
                while session.cursor < inst.objs.len() {
                    let id = inst.objs[session.cursor];
                    session.cursor += 1;
                    if id == NONE {
                        continue;
                    }
                    let Some(class) = heap.class_of(id) else { continue };
                    let mask = cx.vm.engine.handover.semantic_mask_for(cx, class);
                    if mask & SEM_TIMEDEVENT != 0 {
                        session.sem_timers.push(Val::object(id));
                    } else if mask & SEM_MOVE_LOOP != 0 {
                        session.sem_move_loops.push(Val::object(id));
                    } else if mask & SEM_ALARM_LISTENER != 0 {
                        session.sem_alarm_listeners.push(Val::object(id));
                    } else if mask & SEM_AI_CONTROLLER != 0 {
                        session.sem_ai_controllers.push(Val::object(id));
                    } else if mask & SEM_CAMERA != 0 {
                        session.sem_cameras.push(Val::object(id));
                    } else if mask & SEM_TELECOMMS != 0 {
                        session.sem_telecomms.push(Val::object(id));
                    } else if mask & SEM_AREA != 0 {
                        session.sem_areas.push(Val::object(id));
                    } else if mask & SEM_MATERIAL != 0 {
                        session.sem_bespoke_materials.push(Val::object(id));
                    } else if mask & SEM_MATERIAL_CONTAINER != 0 {
                        session.sem_material_containers.push(Val::object(id));
                    } else if mask & SEM_AIR_SENSOR != 0 {
                        session.sem_air_sensors.push(Val::object(id));
                    } else if mask & SEM_OVERLAY_LIGHT != 0 {
                        session.sem_overlay_lights.push(Val::object(id));
                    }
                    if !is_tile(id)
                        && matches!(heap.kind_of(id), 0x08 | 0x09)
                        && let Some(sk_id) = spatial_key_id
                        && heap.get(id, sk_id).is_some_and(|v| v.tag != 0)
                    {
                        session.sem_spatial_movables.push(Val::object(id));
                    }
                    if !session.shared_holder_to_key.is_empty()
                        && let Some(vc) = heap.own(id, vis_contents_id)
                        && vc.tag == LIST
                        && vc.data != NONE
                        && lists.is_live(vc.data)
                    {
                        for item in lists.with_positions(vc.data, <[Val]>::to_vec) {
                            if item.tag == OBJ
                                && let Some(key) = session.shared_holder_to_key.get(&item.data)
                            {
                                *session.sem_shared_particle_counts.entry(key.clone()).or_default() += 1;
                            }
                        }
                    }
                    if (session.cursor & 63) == 0 && ms(started) >= budget_ms {
                        break 'commit;
                    }
                }
                break 'commit;
            }
            _ => break 'commit,
        }
    }

    let finished = session.phase == SessionPhase::CommitSemantics && session.cursor >= inst.objs.len();
    if !finished {
        session.state = inst.into_state();
        let slice_ms = ms(started);
        session.commit_total_ms += slice_ms;
        session.record_slice(slice_ms);
        let phase_name = session.phase.as_str();
        cx.vm.engine.handover.sessions.borrow_mut().insert(handle, session);
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("ok", api::make_num(1.0)),
                ("done", api::make_num(0.0)),
                ("phase", api::make_text(cx, phase_name)),
                ("slice_ms", api::make_num(slice_ms)),
            ],
        )));
    }

    let area_ov_dm: Vec<Val> = session
        .area_changes
        .iter()
        .map(|&(tid, old_a, new_a)| api::make_list(cx, &[Val::object(tid), old_a, new_a]))
        .collect();
    let replaced_dm: Vec<Val> = session.replaced_turfs.iter().map(|&id| Val::object(id)).collect();
    let sp_list_id = lists.create(Vec::new(), false);
    for (key, count) in &session.sem_shared_particle_counts {
        lists.set(sp_list_id, api::make_text(cx, key), Val::num(*count as f32));
    }

    if session.from_pool {
        pool::record_hit();
    }

    let slice_ms = ms(started);
    session.commit_total_ms += slice_ms;
    session.record_slice(slice_ms);

    let obj_len = objects.len();
    let list_len = inst.lists.len();
    let out = api::make_assoc(
        cx,
        &[
            ("ok", api::make_num(1.0)),
            ("done", api::make_num(1.0)),
            ("refused", api::make_num(0.0)),
            ("timers", api::make_list(cx, &session.sem_timers)),
            ("move_loops", api::make_list(cx, &session.sem_move_loops)),
            ("alarm_listeners", api::make_list(cx, &session.sem_alarm_listeners)),
            ("ai_controllers", api::make_list(cx, &session.sem_ai_controllers)),
            ("spatial_movables", api::make_list(cx, &session.sem_spatial_movables)),
            ("cameras", api::make_list(cx, &session.sem_cameras)),
            ("telecomms", api::make_list(cx, &session.sem_telecomms)),
            ("areas", api::make_list(cx, &session.sem_areas)),
            ("area_overrides", api::make_list(cx, &area_ov_dm)),
            ("replaced_turfs", api::make_list(cx, &replaced_dm)),
            ("shared_particle_uses", Val { tag: LIST, data: sp_list_id }),
            ("bespoke_materials", api::make_list(cx, &session.sem_bespoke_materials)),
            ("material_containers", api::make_list(cx, &session.sem_material_containers)),
            ("air_sensors", api::make_list(cx, &session.sem_air_sensors)),
            ("overlay_lights", api::make_list(cx, &session.sem_overlay_lights)),
            ("objects", api::make_num(obj_len as f64)),
            ("turfs", api::make_num(session.replaced_turfs.len() as f64)),
            ("lists", api::make_num(list_len as f64)),
            ("field_writes", api::make_num(session.writes as f64)),
            ("list_items", api::make_num(session.list_items as f64)),
            ("commit_ms", api::make_num(session.commit_total_ms)),
            ("slice_ms", api::make_num(slice_ms)),
            ("total_step_ms", api::make_num(session.total_step_ms)),
            ("max_slice_ms", api::make_num(session.max_slice_ms)),
            ("slices", api::make_num(session.slices as f64)),
        ],
    );

    // Offload deallocation of the large serde_json::Value capture tree from the live game thread.
    drop(inst);
    let doc_to_drop = std::mem::replace(&mut session.doc, Arc::new(Value::Null));
    drop(doc);
    cx.vm.engine.jobs.defer_drop(doc_to_drop);

    Ok(BridgeOut::Value(out))
}
