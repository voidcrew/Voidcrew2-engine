//! The hand-over spike (WP-245). `rd_ho_capture` writes a built level as a file that names
//! nothing by this world's ids: objects and lists the build made are numbered from zero,
//! text travels as text, looks by content, and everything that existed before the build is
//! named by a path from a global variable. `rd_ho_install` rebuilds the level from such a
//! file in another world of the same compiled game, without running a game proc.
//!
//! The file also carries the build's registrations: every entry of a list or field outside
//! the level that points into it. Install replays them on the same list or field of its own
//! world. Whatever the two steps cannot carry is counted by kind in the result, never hidden.
use super::{LIST, Marks, NONE, OBJ, class_name, text_list, walk};
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::lighting::bridge as lighting;
use crate::engine::tiles::{is_tile, tile_id, tile_xyz};
use crate::runtime::{APPEARANCE, AppearanceBits, FROZEN_TRANSFORM, MapMutation, Val, Var, set_loc};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Instant;

const NUM: u8 = 0x2a;

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Node {
    Obj(u32),
    List(u32),
    /// An icon file made at run time (a resource id the compiled game does not have).
    Res(u32),
}

#[derive(Clone, Copy)]
enum Step {
    Global(u32, usize),
    Anchor(u32),
    Field(u32),
    Index(u32),
    Key(Val),
}

struct Cap<'c, 'v, 'a> {
    cx: &'c BridgeCx<'v, 'a>,
    statics: u32,
    origin: (i64, i64, i64),
    obj_ix: HashMap<u32, u32>,
    list_ix: HashMap<u32, u32>,
    strings: Vec<String>,
    string_ix: HashMap<u32, u32>,
    apps: Vec<Value>,
    app_ix: HashMap<u32, u32>,
    exts: Vec<Node>,
    ext_ix: HashMap<Node, u32>,
    /// Outside lists some carried value points at (the rest only hold registrations).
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

    /// A field id is a string id. The compiled game's own strings have the same id in every
    /// world that runs it; a name made at run time travels as text.
    fn field(&mut self, id: u32) -> Value {
        if id < self.statics {
            self.used_fields.insert(id);
            json!(id)
        } else {
            json!(self.cx.vm.string_of(id))
        }
    }

    /// Text holding `[0x...]` references: each reference to something the file knows becomes
    /// a value, so install can print the reference its own world gives that thing. Game code
    /// also stores them URL-encoded (`%5b0x...%5d`, in the id of an element made with a list
    /// argument); those are carried the same way and printed encoded again.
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
            // The reference as `[0x...]` text and how many bytes it took in the source.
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
                OBJ => self.obj_ix.contains_key(&target.data) || self.cx.frame.heap().class_of(target.data).is_some(),
                LIST => target.data != NONE,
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
                plain.push_str(&from[..taken]);
                self.miss("ref text naming nothing live");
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
                    json!(["T", i64::from(x) - self.origin.0, i64::from(y) - self.origin.1, i64::from(z) - self.origin.2])
                } else if heap.class_of(v.data).is_some() {
                    json!(["x", self.ext(Node::Obj(v.data))])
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
            // Type paths (0x3f: of an image or mutable appearance) and procs are indexes into
            // the compiled game.
            0x08..=0x0b | 0x20 | 0x26 | 0x24 | 0x3b | 0x3f | 0x59 => json!(["k", v.tag, v.data]),
            0x0c => {
                if self.cx.vm.icon_store.dynamic_bytes(v.data).is_some() {
                    // Named like any other outside thing: by the cache that holds it.
                    json!(["x", self.ext(Node::Res(v.data))])
                } else {
                    json!(["k", v.tag, v.data])
                }
            }
            crate::runtime::ICON_PIXELS => {
                self.miss("pixels of an /icon object");
                Value::Null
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
        let entries: Vec<(u32, Val)> =
            self.cx.vm.appearances.borrow().entries.get(id as usize).map(|e| e.entries().collect()).unwrap_or_default();
        let bits = self.cx.vm.appearance_bits(value).word();
        let transform = self.cx.vm.appearance_transform(value);
        let mut fields = Vec::new();
        for (field, v) in entries {
            // The three highest ids are the appearance bits, read above.
            if field >= u32::MAX - 3 || v.tag == FROZEN_TRANSFORM {
                continue;
            }
            let carried = if v.tag == LIST {
                let items = self.cx.frame.lists().with_positions(v.data, <[Val]>::to_vec);
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if self.cx.vm.is_filter(item) {
                        self.miss("filter inside a look");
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

/// A key that reads the same in two worlds: a number, text, a type path or a proc.
fn stable_key(k: Val) -> bool {
    matches!(k.tag, NUM | 0x06 | 0x0d | 0x27 | 0x08..=0x0b | 0x20 | 0x26)
}

/// How to reach every object and list outside the level from a global variable (or a named
/// anchor): for each, the step that leads to it and where that step starts. Steps through
/// list positions are tried last: a position is the same in two worlds only when both filled
/// the list in the same order. Turfs are not walked through, and nothing inside the level is.
fn reach(
    cx: &BridgeCx,
    owned: &HashSet<u32>,
    owned_lists: &HashSet<u32>,
    anchors: &[(String, Val)],
) -> HashMap<Node, (Option<Node>, Step)> {
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let node_of = |v: Val| match v.tag {
        OBJ if !is_tile(v.data) && !owned.contains(&v.data) && heap.class_of(v.data).is_some() => Some(Node::Obj(v.data)),
        LIST if v.data != NONE && !owned_lists.contains(&v.data) && lists.is_live(v.data) => Some(Node::List(v.data)),
        0x0c if cx.vm.icon_store.dynamic_bytes(v.data).is_some() => Some(Node::Res(v.data)),
        _ => None,
    };
    let mut from: HashMap<Node, (Option<Node>, Step)> = HashMap::new();
    let mut sure: VecDeque<Node> = VecDeque::new();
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
        for &(name, slot, _) in &cx.frame.world.global_vars.entries {
            if let Some(n) = globals.get(slot).copied().and_then(node_of)
                && !from.contains_key(&n)
            {
                from.insert(n, (None, Step::Global(name, slot)));
                sure.push_back(n);
            }
        }
    }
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
                            from.insert(c, (Some(n), Step::Field(field)));
                            sure.push_back(c);
                        }
                    }
                }
                Node::List(l) => {
                    for (k, v) in lists.values_of(l) {
                        if stable_key(k)
                            && let Some(c) = node_of(v)
                            && !from.contains_key(&c)
                        {
                            from.insert(c, (Some(n), Step::Key(k)));
                            sure.push_back(c);
                        }
                    }
                    refs.clear();
                    lists.with_positions(l, |items| {
                        refs.extend(items.iter().copied().enumerate().filter(|(_, item)| matches!(item.tag, OBJ | LIST | 0x0c)));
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
        let mut more = false;
        while let Some((parent, index, child)) = by_position.pop_front() {
            if !from.contains_key(&child) {
                from.insert(child, (Some(parent), Step::Index(index)));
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

/// The file's row for each wanted outside thing: its class and its path, or no path.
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
            // The caller decides what a lost list means; a lost object or icon cannot be carried.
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
        found += 1;
        by_index += u64::from(positional);
        out.push(json!({"c": class, "p": steps, "i": positional, "icon": icon}));
    }
    (out, found, by_index, lost)
}

/// `rd_ho_capture(spec)`: `rects`, `file`, `label`, `no_follow`, `time`, `anchors`.
pub(super) fn capture(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let (area, spec) = super::area_of(cx, args[0])?;
    let marks: Marks = cx.vm.engine.handover.marks.get().ok_or("rd_ho_mark has not been called")?;
    let text = |name: &str| spec.iter().find(|(k, _)| k == name).filter(|(_, v)| v.tag == 0x06).map(|(_, v)| cx.vm.string_of(v.data));
    let file = text("file").ok_or("spec needs file")?;
    let label = text("label").unwrap_or_default();
    let time = spec.iter().find(|(k, _)| k == "time").map_or(0.0, |(_, v)| f64::from(v.as_f32()));
    let anchors: Vec<(String, Val)> = match spec.iter().find(|(k, _)| k == "anchors") {
        Some((_, v)) => api::assoc_items(cx, *v)?
            .into_iter()
            .filter(|(k, _)| k.tag == 0x06)
            .map(|(k, v)| (cx.vm.string_of(k.data), v))
            .collect(),
        None => Vec::new(),
    };
    let mut w = walk(cx, &area, marks, &text_list(cx, &spec, "no_follow"));
    let walked = ms(started);
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    // Everything outside the level that a global leads to. A datum or list older than the
    // build that the level points at and nothing global leads to (a turf's own underlays
    // list, the components of a body taken from a prepared pool) belongs to the level: it
    // travels with it. An atom in that position is somewhere else on the map and stays lost.
    let from = reach(cx, &w.owned, &w.owned_lists, &anchors);
    let (mut taken_objects, mut taken_lists) = (0u64, 0u64);
    {
        let mut frontier: Vec<Node> =
            w.order.iter().map(|&id| Node::Obj(id)).chain(w.list_order.iter().map(|&l| Node::List(l))).collect();
        let mut fields = Vec::new();
        let mut values: Vec<Val> = Vec::new();
        while let Some(n) = frontier.pop() {
            values.clear();
            match n {
                Node::Obj(id) => {
                    heap.own_fields(id, &mut fields);
                    values.extend(fields.iter().map(|&(_, v)| v));
                }
                Node::List(l) => {
                    lists.with_positions(l, |items| values.extend(items.iter().copied().filter(|v| matches!(v.tag, OBJ | LIST))));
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
    let first = &area.0[0];
    let mut cap = Cap {
        cx,
        statics: cx.vm.strings.len() as u32,
        origin: (i64::from(first.x0), i64::from(first.y0), i64::from(first.z)),
        obj_ix: w.order.iter().enumerate().map(|(i, &id)| (id, i as u32)).collect(),
        list_ix: w.list_order.iter().enumerate().map(|(i, &id)| (id, i as u32)).collect(),
        strings: Vec::new(),
        string_ix: HashMap::new(),
        apps: Vec::new(),
        app_ix: HashMap::new(),
        exts: Vec::new(),
        ext_ix: HashMap::new(),
        value_exts: HashSet::new(),
        used_classes: BTreeSet::new(),
        used_fields: BTreeSet::new(),
        unsupported: BTreeMap::new(),
    };

    // The objects the build made: class, place, fields, contents in order.
    let type_field = cx.vm.type_field;
    // `locs` is derived from the place and `verbs` is the engine's own list of the object's
    // verbs: the engine refuses a write to either. Verbs added at run time are not carried.
    let derived: HashSet<u32> = cx.vm.string_ids("locs").into_iter().chain(cx.vm.string_ids("verbs")).collect();
    let mut objects = Vec::with_capacity(w.order.len());
    let mut scratch = Vec::new();
    let mut field_count = 0u64;
    {
        let builtin = cx.vm.builtin_types.borrow();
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
                field_count += 1;
                fields.push(json!([cap.field(field), cap.value(v)]));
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
            objects.push(json!([class, place, kind, fields, children, bits, builtin.get(&id).map(|b| b.path.clone())]));
        }
    }
    let mut list_rows = Vec::with_capacity(w.list_order.len());
    for &l in &w.list_order {
        let items: Vec<Value> = lists.with_positions(l, <[Val]>::to_vec).into_iter().map(|v| cap.value(v)).collect();
        let pairs: Vec<Value> = lists.values_of(l).into_iter().map(|(k, v)| json!([cap.value(k), cap.value(v)])).collect();
        list_rows.push(json!([u8::from(lists.is_alist(l)), items, pairs]));
    }
    // The engine's lighting registry is outside the heap: which of the level's tiles take light
    // and which of its atoms give it.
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

    // Registrations: what outside the level points into it.
    let slots = lists.slot_count();
    let owned_value = |v: Val| match v.tag {
        OBJ => w.owned.contains(&v.data),
        LIST => w.owned_lists.contains(&v.data),
        _ => false,
    };
    let mut in_fields = Vec::new();
    let mut ids = Vec::new();
    heap.visit_live_rows(|id, _| ids.push(id));
    if let Some(tile_map) = cx.frame.world.tiles.as_deref() {
        ids.extend(tile_map.ids());
    }
    for id in ids {
        if w.owned.contains(&id) || heap.class_of(id).is_none() {
            continue;
        }
        heap.own_fields(id, &mut scratch);
        for &(field, v) in &scratch {
            if owned_value(v) {
                if is_tile(id) {
                    cap.miss("turf outside the level holding a level object");
                    continue;
                }
                in_fields.push(json!([cap.ext(Node::Obj(id)), cap.field(field), cap.value(v)]));
            }
        }
    }
    let mut in_lists = Vec::new();
    let mut entry_count = 0u64;
    for l in 0..slots as u32 {
        if !lists.is_live(l) || w.owned_lists.contains(&l) {
            continue;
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
            items.iter().copied().filter(|&item| owned_value(item) && !keyed.contains(&(item.tag, item.data))).collect()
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
                in_globals.push(json!([cx.vm.string_of(name), cap.value(v)]));
            }
        }
    }
    let mut sleeping = 0u64;
    if let Ok(pending) = cx.vm.pending.try_borrow() {
        for task in pending.iter() {
            let hit = task.frames.iter().any(|cont| {
                let f = &cont.f;
                f.locals.iter().chain(f.args.iter()).chain(cont.stack.iter()).copied().chain([f.src, f.usr, f.dot]).any(owned_value)
            });
            sleeping += u64::from(hit);
        }
    }
    let scanned = ms(started);

    // Name everything that existed before the build. Appearances and keys met while naming
    // can add more, so repeat until nothing new is asked for.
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
        // A list nothing global leads to, such as a turf's own underlays list (the tile is
        // older than the build): it travels by value. One that only holds a registration
        // cannot be found again and is counted.
        for (at, row) in rows.iter_mut().enumerate() {
            let Node::List(l) = wanted[at] else { continue };
            if !row["p"].is_null() {
                continue;
            }
            if !cap.value_exts.contains(&((base + at) as u32)) {
                cap.miss("registration in a list no global leads to");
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
    let located = ms(started);

    let doc = json!({
        "v": 1,
        "label": label,
        "game": {"strings": cap.statics, "classes": cx.vm.class_paths.len(), "procs": cx.vm.proc_paths.len()},
        "names": {"classes": class_names, "fields": field_names},
        "planes": area.0.iter().map(|r| json!([r.x1 - r.x0 + 1, r.y1 - r.y0 + 1])).collect::<Vec<_>>(),
        "time": time,
        "tick": cx.vm.now.get(),
        "anchors": anchors.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(),
        "strings": cap.strings,
        "apps": cap.apps,
        "objs": objects,
        "lists": list_rows,
        "light": {"sources": light_sources, "receivers": light_receivers},
        "ext": ext_rows,
        "in_fields": in_fields,
        "in_lists": in_lists,
        "in_globals": in_globals,
    });
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    let path = cx.vm.resolve_path(&file);
    let partial = path.with_extension("partial");
    std::fs::write(&partial, &bytes).map_err(|e| format!("{}: {e}", partial.display()))?;
    std::fs::rename(&partial, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    let unsupported: Map<String, Value> = cap.unsupported.iter().map(|(k, &n)| (k.clone(), json!(n))).collect();
    let report = json!({
        "label": doc["label"],
        "objects": w.order.len(), "turfs": w.order.iter().filter(|&&id| is_tile(id)).count(),
        "lists": w.list_order.len(), "fields": field_count,
        "strings": doc["strings"].as_array().map_or(0, Vec::len), "looks": doc["apps"].as_array().map_or(0, Vec::len),
        "outside": {"named": found, "named_by_position": by_index, "not_named": lost,
            "lists_by_value": copied, "lists_by_value_items": copied_items,
            "older_datums_taken": taken_objects, "older_lists_taken": taken_lists},
        "registrations": {"fields": doc["in_fields"].as_array().map_or(0, Vec::len),
            "lists": doc["in_lists"].as_array().map_or(0, Vec::len), "list_entries": entry_count,
            "globals": doc["in_globals"].as_array().map_or(0, Vec::len), "sleeping_tasks": sleeping},
        "light": {"sources": light_counts.0, "receivers": light_counts.1},
        "not_carried": unsupported,
        "bytes": bytes.len(),
        "ms": {"walk": walked, "reach": reached - walked, "encode": encoded - reached, "scan": scanned - encoded, "name": located - scanned,
            "write": ms(started) - located, "total": ms(started)},
    });
    let text = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    std::fs::write(path.with_extension("capture.json"), &text).map_err(|e| e.to_string())?;
    Ok(BridgeOut::Value(api::make_text(cx, &text)))
}

struct Inst<'c, 'v, 'a> {
    cx: &'c BridgeCx<'v, 'a>,
    doc: &'c Value,
    planes: Vec<(i32, i32, i32)>,
    strings: Vec<Option<u32>>,
    objs: Vec<u32>,
    lists: Vec<u32>,
    apps: Vec<Option<Val>>,
    exts: Vec<Val>,
    problems: BTreeMap<String, u64>,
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

    fn text(&mut self, i: usize) -> u32 {
        if let Some(id) = self.strings[i] {
            return id;
        }
        let text = self.doc["strings"][i].as_str().unwrap_or_default().to_string();
        let id = self.cx.vm.alloc_string(text);
        self.strings[i] = Some(id);
        id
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
                    "r" => {
                        let mut text = String::new();
                        for part in a.get(2).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
                            match part {
                                Value::String(s) => text.push_str(s),
                                Value::Array(e) if e.first().and_then(Value::as_str) == Some("E") => {
                                    let target = self.val(&e[1]);
                                    let spelled = self.cx.vm.ref_text(target);
                                    text.push_str("%5b");
                                    text.push_str(spelled.trim_start_matches('[').trim_end_matches(']'));
                                    text.push_str("%5d");
                                }
                                other => {
                                    let target = self.val(other);
                                    text.push_str(&self.cx.vm.ref_text(target));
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
                    let items: Vec<Val> =
                        a[1].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().map(|item| self.val(item)).collect();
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
        let bits = AppearanceBits { visible: word & 0x4 != 0, dir_valid: word & 0x200 != 0, preserve_dir: word & 0x20000 != 0 };
        let v = self.cx.vm.intern_foreign_appearance(self.cx.frame, fields, transform, bits);
        self.apps[i] = Some(v);
        v
    }

    /// Follow a recorded path in this world.
    fn resolve(&mut self, row: &Value, anchors: &HashMap<String, Val>, globals: &HashMap<String, usize>) -> Val {
        let Some(steps) = row["p"].as_array() else { return Val::null() };
        let cx = self.cx;
        let heap = cx.frame.heap();
        let lists = cx.frame.lists();
        let mut at = Val::null();
        for step in steps {
            let kind = step[0].as_str().unwrap_or("");
            at = match kind {
                "g" => {
                    // Two globals can share a name (statics of two procs): the slot says which.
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
                    let key = self.val(&step[1]);
                    lists.get(at.data, key).unwrap_or_else(Val::null)
                }
                _ => return Val::null(),
            };
            if at.tag == 0 {
                return at;
            }
        }
        // The same path must lead to the same kind of thing.
        let icon = row["icon"].as_bool() == Some(true);
        match (&row["c"], at.tag) {
            (Value::Number(class), OBJ) if heap.class_of(at.data).map(u64::from) == class.as_u64() => at,
            (Value::Null, LIST) if !icon => at,
            (Value::Null, 0x0c) if icon => at,
            _ => Val::null(),
        }
    }
}

/// A recorded path as text, for grouping results: `g:SSdcs/f:elements_by_type/k/f:_signal_procs`.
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
            _ => {}
        }
    }
    out
}

/// `rd_ho_install(spec)`: `file`, `rects` (the target planes), `time`, `time_fields`,
/// `anchors`, `skip_fields`, `skip_holders` (a registration whose holder's path contains one
/// of these texts is left to the caller: placement bookkeeping, registries keyed by time or place).
pub(super) fn install(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let started = Instant::now();
    let (area, spec) = super::area_of(cx, args[0])?;
    let text = |name: &str| spec.iter().find(|(k, _)| k == name).filter(|(_, v)| v.tag == 0x06).map(|(_, v)| cx.vm.string_of(v.data));
    let file = text("file").ok_or("spec needs file")?;
    let now = spec.iter().find(|(k, _)| k == "time").map_or(0.0, |(_, v)| f64::from(v.as_f32()));
    let time_fields: HashSet<u32> = text_list(cx, &spec, "time_fields").iter().flat_map(|n| cx.vm.string_ids(n)).collect();
    let skip_fields: HashSet<u32> = text_list(cx, &spec, "skip_fields").iter().flat_map(|n| cx.vm.string_ids(n)).collect();
    let skip_holders = text_list(cx, &spec, "skip_holders");
    let anchors: HashMap<String, Val> = match spec.iter().find(|(k, _)| k == "anchors") {
        Some((_, v)) => api::assoc_items(cx, *v)?
            .into_iter()
            .filter(|(k, _)| k.tag == 0x06)
            .map(|(k, v)| (cx.vm.string_of(k.data), v))
            .collect(),
        None => HashMap::new(),
    };
    let path = cx.vm.resolve_path(&file);
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let read = ms(started);
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let parsed = ms(started);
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
    let empty = Vec::new();
    let rows = |key: &str| doc[key].as_array().unwrap_or(&empty);
    let objects = rows("objs");
    let heap = cx.frame.heap();
    let lists = cx.frame.lists();
    let f = cx.frame;
    let mut inst = Inst {
        cx,
        doc: &doc,
        planes,
        strings: vec![None; rows("strings").len()],
        objs: vec![NONE; objects.len()],
        lists: vec![NONE; rows("lists").len()],
        apps: vec![None; rows("apps").len()],
        exts: Vec::new(),
        problems: BTreeMap::new(),
    };
    let time_shift = (now - doc["time"].as_f64().unwrap_or(0.0)) as f32;

    // 1. Everything that already exists here, by its recorded path.
    let globals: HashMap<String, usize> =
        f.world.global_vars.entries.iter().map(|&(name, slot, _)| (cx.vm.string_of(name), slot)).collect();
    let mut unresolved: BTreeMap<String, u64> = BTreeMap::new();
    let mut copies: Vec<(u32, &Value)> = Vec::new();
    // A path can go through another outside thing (an element's key spells a list by its
    // reference): resolve until a pass finds nothing new.
    inst.exts = vec![Val::null(); rows("ext").len()];
    loop {
        let mut progress = false;
        for (i, row) in rows("ext").iter().enumerate() {
            if inst.exts[i].tag != 0 {
                continue;
            }
            let v = inst.resolve(row, &anchors, &globals);
            if v.tag != 0 {
                inst.exts[i] = v;
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    for (i, row) in rows("ext").iter().enumerate() {
        if inst.exts[i].tag != 0 {
            continue;
        }
        if let Some(copy) = row.get("copy") {
            // A list that travelled by value.
            let id = lists.create(Vec::new(), copy[0].as_u64() == Some(1));
            copies.push((id, copy));
            inst.exts[i] = Val { tag: LIST, data: id };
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

    // 2. Rows for the objects and lists, empty.
    let type_field = cx.vm.type_field;
    let loc_field = f.world.loc_id_spatial;
    let mut turfs = Vec::new();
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
        if o[6].as_str() == Some(crate::runtime::FILTER_PATH) {
            // A filter is the engine's own kind of object: made as `filter(type = ...)` makes
            // it, its parameters written with the other fields below.
            let args = lists.create(Vec::new(), false);
            lists.set(args, Val { tag: 0x06, data: cx.vm.alloc_string("type".to_string()) }, kind);
            match cx.vm.make_filter(f, Val { tag: LIST, data: args }) {
                Ok(made) if made.tag == OBJ => inst.objs[i] = made.data,
                _ => inst.miss("filter that could not be made"),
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

    // 3. Turfs take their class and area, as the native ruin loader does.
    for &(i, id, class) in &turfs {
        let o = &objects[i];
        let mut area_value = Val::null();
        for pair in o[3].as_array().unwrap_or(&empty) {
            if inst.field(&pair[0]) == Some(loc_field) {
                area_value = inst.val(&pair[1]);
            }
        }
        if area_value.tag != OBJ {
            inst.miss("turf without an area");
            continue;
        }
        set_loc(f, id, area_value);
        let kind = inst.val(&o[2]);
        heap.replace(id, class, &[(type_field, kind), (loc_field, area_value)]);
        f.world.dir_set.init_image_family(id, class);
        f.world.note_mutation(MapMutation::Visual(id));
    }
    let grounded = ms(started);

    // 4. List contents.
    let mut list_items = 0u64;
    let made: Vec<(u32, &Value)> =
        rows("lists").iter().enumerate().map(|(i, l)| (inst.lists[i], l)).chain(copies.iter().copied()).collect();
    for (id, l) in made {
        let items: Vec<Val> = l[1].as_array().unwrap_or(&empty).iter().map(|v| inst.val(v)).collect();
        let pairs: Vec<(Val, Val)> =
            l[2].as_array().unwrap_or(&empty).iter().map(|p| (inst.val(&p[0]), inst.val(&p[1]))).collect();
        list_items += (items.len() + pairs.len()) as u64;
        if l[0].as_u64() == Some(1) {
            for (k, v) in pairs {
                lists.set(id, k, v);
            }
        } else if !items.is_empty() {
            lists.append(id, &items, &pairs);
        }
    }
    let filled = ms(started);

    // 5. Contents, in the builder's order, then anything placed outside the level.
    let mut placed: HashSet<u32> = HashSet::new();
    for (i, o) in objects.iter().enumerate() {
        let holder = inst.objs[i];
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

    // 6. Fields, through the same write a game proc's assignment takes.
    // Writing an atom's `transform` reads the matrix there and then, so what a look is made
    // of is written first: plain datums, then images, then atoms.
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
        let filter = o[6].as_str() == Some(crate::runtime::FILTER_PATH);
        let mut frame = cx.vm.standalone_frame(target, cx.depth);
        for pair in o[3].as_array().unwrap_or(&empty) {
            // A filter's hidden fields say where it sits in its owner's list; joining the
            // installed owner's list sets them again.
            if filter && pair[0].as_str().is_some_and(|name| name.starts_with("__filter_")) {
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
            if v.tag == NUM && time_fields.contains(&field) && v.as_f32() > 0.0 {
                v = Val::num(v.as_f32() + time_shift);
            }
            frame.set_cache(target);
            writes += 1;
            if let Err(e) = cx.vm.assign(&mut frame, Var::Field(field), v, cx.depth) {
                *write_errors.entry(format!("{}: {e}", cx.vm.string_of(field))).or_default() += 1;
            }
        }
        // Writing `dir` marks the direction as set by hand, which is part of the object's look.
        // The captured bits say whether the builder's object had that mark.
        let word = o[5].as_u64().unwrap_or(0);
        if !is_tile(id) {
            f.world.dir_set.set_bits(
                id,
                AppearanceBits { visible: word & 0x4 != 0, dir_valid: word & 0x200 != 0, preserve_dir: word & 0x20000 != 0 },
            );
        }
    }
    // The lighting registry: the tiles that take light and the atoms that give it.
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
    lighting::handover_install(cx, &light_receivers, &light_sources);
    let written = ms(started);

    // 7. Registrations outside the level.
    let (mut reg_done, mut reg_same, mut reg_conflict, mut reg_lost) = (0u64, 0u64, 0u64, 0u64);
    // What happened, by the holder's path: [replayed, already there, conflict, holder not found].
    let mut by_holder: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    let mut by_rule: BTreeMap<String, u64> = BTreeMap::new();
    let skipped = |path: &str| skip_holders.iter().any(|part| path.contains(part.as_str()));
    let ext_rows = rows("ext");
    let ext_values = inst.exts.clone();
    let holder_of = |row: &Value| {
        let at = row[0].as_u64().unwrap_or(u64::MAX) as usize;
        (ext_values.get(at).copied().unwrap_or_else(Val::null), ext_rows.get(at).map_or_else(String::new, |r| path_text(cx, r)))
    };
    for row in rows("in_fields") {
        let (holder, path) = holder_of(row);
        let Some(field) = inst.field(&row[1]) else { continue };
        let path = format!("{path}.{}", cx.vm.string_of(field));
        if skipped(&path) {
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
            Some(now) if now == v => {
                reg_same += 1;
                tally[1] += 1;
            }
            Some(now) if now.tag == LIST && v.tag == LIST => {
                let items = lists.with_positions(v.data, <[Val]>::to_vec);
                lists.append(now.data, &items, &lists.values_of(v.data));
                reg_done += 1;
                tally[0] += 1;
            }
            Some(now) if now.tag != 0 => {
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
    for row in rows("in_lists") {
        let (holder, path) = holder_of(row);
        let entries = row[1].as_array().unwrap_or(&empty);
        if skipped(&path) {
            *by_rule.entry(path).or_default() += entries.len() as u64;
            continue;
        }
        let tally = by_holder.entry(path).or_default();
        if holder.tag != LIST {
            reg_lost += entries.len() as u64;
            tally[3] += entries.len() as u64;
            continue;
        }
        for entry in entries {
            if entry[0].as_str() == Some("i") {
                let v = inst.val(&entry[1]);
                lists.append(holder.data, &[v], &[]);
                reg_done += 1;
                tally[0] += 1;
            } else {
                let (k, v) = (inst.val(&entry[1]), inst.val(&entry[2]));
                match lists.get(holder.data, k) {
                    Some(now) if now == v => {
                        reg_same += 1;
                        tally[1] += 1;
                    }
                    Some(now) if now.tag != 0 => {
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
    let registered = ms(started);
    let by_holder: Map<String, Value> = by_holder.into_iter().map(|(k, n)| (k, json!(n))).collect();

    let total = ms(started);
    let to_map = |m: &BTreeMap<String, u64>| m.iter().map(|(k, &n)| (k.clone(), json!(n))).collect::<Map<String, Value>>();
    let report = json!({
        "label": doc["label"],
        "objects": objects.len(), "turfs": turfs.len(), "lists": inst.lists.len(), "list_items": list_items,
        "looks": inst.apps.iter().filter(|a| a.is_some()).count(), "field_writes": writes,
        "outside": {"wanted": inst.exts.len(), "lists_by_value": copies.len(),
            "not_found": unresolved.values().sum::<u64>(), "not_found_by_type": to_map(&unresolved)},
        "registrations": {"replayed": reg_done, "already_there": reg_same, "conflict": reg_conflict, "holder_not_found": reg_lost,
            "globals_skipped": rows("in_globals").len(), "by_holder": by_holder,
            "left_to_caller": by_rule.values().sum::<u64>(), "left_to_caller_by_holder": to_map(&by_rule)},
        "light": {"sources": light_sources.len(), "receivers": light_receivers.len()},
        "write_errors": to_map(&write_errors),
        "problems": to_map(&inst.problems),
        "time_shift": time_shift,
        "bytes": bytes.len(),
        "ms": {"read": read, "parse": parsed - read, "resolve": resolved - parsed, "create": created - resolved,
            "turfs": grounded - created, "lists": filled - grounded, "contents": moved - filled,
            "fields": written - moved, "registrations": registered - written,
            "install": total - parsed, "total": total},
    });
    let text = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    Ok(BridgeOut::Value(api::make_text(cx, &text)))
}
