//! `filter()` values and atom `filters` lists, as far as server code observes them
//! (tests/probes_diff/filterprobe). Rendering filters is the client's job.
//!
//! dd.exe behaviour: `filter(type = "blur", size = 2)` is a non-null value whose vars
//! read back (`F.type` is the text "blur", `F.size` 2) and which prints as "". An
//! unknown type gives null. Adding a filter to `A.filters` stores a copy (the entry
//! is not `== F`) that prints as `name.filters[i]`, and changing that entry's vars
//! changes the atom's filter. Assigning `A.filters` (a list, one filter or null)
//! replaces the whole list with copies; `A.filters = null` leaves an empty list.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use super::state::*;

/// The `builtin_types` path that marks a filter object. It is not a type path, so
/// `istype(F, /dm_filter)` and `istype(F, /datum)` stay false as in dd.exe.
pub(crate) const FILTER_PATH: &str = "filter";

/// Hidden field holding a filter's tag byte: 0 for a `filter()` result, assigned
/// when the filter joins an atom's list and kept with it from then on.
pub(crate) const TAG_FIELD: &str = "__filter_tag";
/// Hidden field holding the name a list slot was added under. After a duplicate-name
/// `+=`, the old slot's stored name is cleared but this key stays: reads through that
/// slot resolve to the newest live filter with the name, falling back to the stub when
/// no named filter remains (filterprobe T23/T33/T38/T43).
const REF_NAME_FIELD: &str = "__filter_ref_name";
/// Hidden marker on a filter value read directly out of a duplicated filters list.
/// dd.exe's inline list-index proxy cannot be re-indexed by animate() when the name
/// has duplicate slots; assigning it to a local first normalises it (animate T49/T53).
const INLINE_REF_FIELD: &str = "__filter_inline_ref";

const TYPES: &[&str] = &[
    "alpha", "angular_blur", "bloom", "blur", "color", "displace", "drop_shadow", "layer",
    "motion_blur", "outline", "radial_blur", "rays", "ripple", "wave",
];

fn has_parameter(kind: &str, name: &str) -> bool {
    // `animate(filter, alpha = ...)` is legal for every filter kind. It is the
    // filter's post-processing alpha, not only bloom's constructor argument.
    if name == "alpha" {
        return true;
    }
    if defaults(kind).iter().any(|(field, _)| *field == name) {
        return true;
    }
    match kind {
        "alpha" | "displace" => matches!(name, "icon" | "render_source" | "flags"),
        "color" | "rays" => name == "color",
        "layer" => matches!(name, "icon" | "render_source" | "color" | "transform"),
        _ => false,
    }
}

/// A default parameter value.
enum Default {
    Num(f32),
    Text(&'static str),
    /// Rays: half the world's icon width.
    HalfIconWidth,
}

/// The engine's per-type defaults, which a new filter holds in every slot its
/// type has (FilterBase's default setter; tests/probes_diff/filterdefaults).
/// Slots with no listed default (icons, render sources, colour matrices,
/// transforms) start null, which the wire sends as the engine's empty value.
fn defaults(kind: &str) -> &'static [(&'static str, Default)] {
    use Default::*;
    match kind {
        "blur" => &[("size", Num(1.0))],
        "outline" => &[("size", Num(1.0)), ("color", Text("#000000")), ("flags", Num(0.0))],
        "drop_shadow" => &[
            ("x", Num(1.0)), ("y", Num(-1.0)), ("size", Num(0.0)), ("offset", Num(0.0)),
            ("color", Text("#00000080")),
        ],
        "motion_blur" => &[("x", Num(0.0)), ("y", Num(0.0))],
        "wave" => &[
            ("x", Num(0.0)), ("y", Num(0.0)), ("size", Num(1.0)), ("offset", Num(0.0)),
            ("flags", Num(0.0)),
        ],
        "ripple" => &[
            ("x", Num(0.0)), ("y", Num(0.0)), ("size", Num(1.0)), ("repeat", Num(2.0)),
            ("radius", Num(0.0)), ("falloff", Num(1.0)), ("flags", Num(0.0)),
        ],
        "alpha" => &[("x", Num(0.0)), ("y", Num(0.0)), ("flags", Num(0.0))],
        "displace" => &[("x", Num(0.0)), ("y", Num(0.0)), ("flags", Num(0.0)), ("size", Num(0.0))],
        "color" => &[("space", Num(0.0))],
        "radial_blur" => &[("x", Num(0.0)), ("y", Num(0.0)), ("size", Num(1.0)), ("offset", Num(0.0))],
        "angular_blur" => &[("x", Num(0.0)), ("y", Num(0.0)), ("size", Num(0.01)), ("offset", Num(0.0))],
        "rays" => &[
            ("x", Num(0.0)), ("y", Num(0.0)), ("size", HalfIconWidth), ("density", Num(20.0)),
            ("threshold", Num(0.5)), ("factor", Num(0.0)), ("flags", Num(3.0)), ("offset", Num(0.0)),
        ],
        "layer" => &[("x", Num(0.0)), ("y", Num(0.0)), ("flags", Num(0.0)), ("blend_mode", Num(0.0))],
        "bloom" => &[
            ("threshold", Text("#00000000")), ("size", Num(0.0)), ("offset", Num(0.0)),
            ("alpha", Num(0.0)),
        ],
        _ => &[],
    }
}

#[derive(Clone, Copy)]
struct FilterIds {
    alpha: u32,
    threshold: u32,
    tag: u32,
    type_id: u32,
    name: u32,
    filters: u32,
    vars: u32,
    ref_name: u32,
    inline_ref: u32,
}

#[derive(Default)]
pub(crate) struct FilterState {
    /// Attached filter object -> the atom whose `filters` holds it.
    owners: RefCell<HashMap<u32, u32>>,
    /// Filter objects that were once attached but have been removed or replaced.
    /// A held proxy to one of these is stale: dd.exe rejects further var writes
    /// with `bad filter` even though the old proxy still reads its old values.
    detached: RefCell<HashSet<u32>>,
    /// Interned ids of the fields filter code looks up on every operation.
    ids: Cell<Option<FilterIds>>,
    /// The class id filter objects carry (the built-in /datum class), once one exists.
    filter_class: Cell<Option<u32>>,
    /// Attached filter lists by list id. Every list read and write asks whether it is
    /// a filters list; without this cache an ordinary list would scan every object.
    filter_lists: RefCell<HashMap<u32, u32>>,
    non_filter_lists: RefCell<HashSet<u32>>,
}

impl FilterState {
    pub(crate) fn assert_idle(&self) {
        drop(self.owners.borrow_mut());
        drop(self.detached.borrow_mut());
        drop(self.filter_lists.borrow_mut());
        drop(self.non_filter_lists.borrow_mut());
    }

    pub(crate) fn cache_sizes(&self) -> [usize; 4] {
        [
            self.owners.borrow().len(),
            self.detached.borrow().len(),
            self.filter_lists.borrow().len(),
            self.non_filter_lists.borrow().len(),
        ]
    }

    /// Remove memoized classification only after the list has been killed.
    pub(crate) fn forget_list(&self, id: u32) {
        self.filter_lists.borrow_mut().remove(&id);
        self.non_filter_lists.borrow_mut().remove(&id);
    }

    pub(crate) fn forget_lists(&self, ids: &[u32]) {
        let mut fl = self.filter_lists.borrow_mut();
        if !fl.is_empty() {
            for &id in ids {
                fl.remove(&id);
            }
        }
        drop(fl);
        let mut nfl = self.non_filter_lists.borrow_mut();
        if !nfl.is_empty() {
            for &id in ids {
                nfl.remove(&id);
            }
        }
    }

    /// Detached status must survive while a filter value is live.
    pub(crate) fn forget_object(&self, id: u32) {
        self.owners.borrow_mut().remove(&id);
        self.detached.borrow_mut().remove(&id);
    }

    pub(crate) fn active_owners(&self) -> HashSet<u32> {
        let mut out = HashSet::new();
        for &owner in self.owners.borrow().values() {
            out.insert(owner);
        }
        for &owner in self.filter_lists.borrow().values() {
            out.insert(owner);
        }
        out
    }

    /// Forget that filter objects `ids` belong to an atom (removed or replaced).
    fn detach(&self, ids: &[Val]) {
        let mut owners = self.owners.borrow_mut();
        for v in ids {
            owners.remove(&v.data);
        }
        drop(owners);
        let mut detached = self.detached.borrow_mut();
        for v in ids {
            detached.insert(v.data);
        }
    }

    /// The atom whose `filters` holds filter object `id`, if it is attached.
    pub(crate) fn owner_of(&self, id: u32) -> Option<u32> {
        self.owners.borrow().get(&id).copied()
    }
}

/// After a var write to object `object`: a write to an attached filter's var
/// changes its owner's appearance (the engine copies the filter, re-interns it
/// and re-applies the owner's appearance), and bloom's `alpha` and `threshold`
/// share one colour slot.
pub(crate) fn after_var_write(f: &Frame, object: u32, class: u32, field: u32, changed: bool) {
    let state = &f.world.filters;
    // Called on every object var write: no filter exists yet, the value didn't
    // change, or the object isn't of the class filters use, before any hashing.
    let Some(ids) = state.ids.get() else { return };
    let (alpha, threshold, tag, type_id) = (ids.alpha, ids.threshold, ids.tag, ids.type_id);
    if !changed || field == tag {
        return;
    }
    if state.filter_class.get() != Some(class) {
        return;
    }
    if let Some(owner) = state.owner_of(object) {
        note_filters_changed(f, owner);
    }
    if field != alpha && field != threshold {
        return;
    }
    if f.heap().own(object, tag).is_none() {
        return;
    }
    let get = |id| f.heap().own(object, id).unwrap_or(Val::null());
    let (kind, colour, alpha_val) = (get(type_id), get(threshold), get(alpha));
    if !matches!(kind.tag, 0x06 | 0x0d) || frame_string(f, kind.data) != "bloom" {
        return;
    }
    let text = if matches!(colour.tag, 0x06 | 0x0d) { frame_string(f, colour.data) } else { String::new() };
    let given = (field == alpha).then_some(alpha_val);
    let (text, a) = bloom_colour(&text, given);
    let colour = Val { tag: 0x06, data: intern_text(f, text) };
    f.heap().set(object, threshold, colour);
    f.heap().set(object, alpha, Val::num(f32::from(a)));
}

fn frame_string(f: &Frame, id: u32) -> String {
    if let Some(s) = f.world.strings.get(id as usize) {
        return s.clone();
    }
    let base = f.world.strings.len() as u32;
    f.world.dyn_strings.borrow().get(id.wrapping_sub(base) as usize).map(|text| text.into_owned()).unwrap_or_default()
}

/// Bloom's threshold colour text and alpha after a write: a given `alpha`
/// replaces the colour's top byte; otherwise `alpha` reads the colour's own
/// (255 when it names none).
fn bloom_colour(colour: &str, alpha: Option<Val>) -> (String, u8) {
    let (rgb, own_alpha) = super::colors::parse(colour).unwrap_or((0, Some(0)));
    let a = match alpha {
        Some(v) if v.tag == 0x2a => v.as_f32().clamp(0.0, 255.0) as u8,
        _ => own_alpha.unwrap_or(255),
    };
    let b = rgb.to_be_bytes();
    // An opaque colour reads back without its alpha digits, as dd.exe prints it.
    let text = if a == 255 {
        format!("#{:02x}{:02x}{:02x}", b[1], b[2], b[3])
    } else {
        format!("#{:02x}{:02x}{:02x}{:02x}", b[1], b[2], b[3], a)
    };
    (text, a)
}

/// The tag a filter of one type gets on joining a list whose filters of that
/// type have `taken` tags (IdArray_NextFreeTagIndex): 1 when there are none or
/// all are above 0x10, else one past the largest, else the lowest free one.
fn next_tag(taken: &[u8]) -> u8 {
    let (Some(&min), Some(&max)) = (taken.iter().min(), taken.iter().max()) else { return 1 };
    if min > 0x10 {
        return 1;
    }
    if max < 0xff {
        return max + 1;
    }
    (1..=0xffu8).find(|t| !taken.contains(t)).unwrap_or(0xff)
}

/// The owner's appearance changed with its filters: journal it so clients get
/// the rebuilt appearance (the engine re-interns it, SetLocsAppearance).
pub(crate) fn note_filters_changed(f: &Frame, owner: u32) {
    if f.world.journal_enabled.get() {
        f.world.note_mutation(MapMutation::Visual(owner));
    }
}

impl Vm<'_> {
    fn filter_matrix(&self, f: &Frame, value: Val) -> [f32; 20] {
        use crate::net::appearance::{color_matrix, ColorValue, MatrixEntry};
        let diagonal = |rgba: [u8; 4]| {
            let mut matrix = [0.0; 20];
            for (i, channel) in rgba.into_iter().enumerate() {
                matrix[i * 5] = f32::from(channel) / 255.0;
            }
            matrix
        };
        let parsed_color = |value: Val| super::colors::parse(&self.string_of(value.data)).map(|(rgb, alpha)| {
            let [_, r, g, b] = rgb.to_be_bytes();
            ([r, g, b], alpha)
        });
        if value.tag == 0x06 {
            return parsed_color(value).map_or_else(|| diagonal([255; 4]), |(rgb, alpha)| {
                diagonal([rgb[0], rgb[1], rgb[2], alpha.unwrap_or(255)])
            });
        }
        if value.tag == 0x28 {
            let entries: Vec<_> = f.list_items(value.data).into_iter().map(|value| match value.tag {
                0x2a => MatrixEntry::Num(value.as_f32()),
                0x06 => MatrixEntry::Color(parsed_color(value)),
                0x28 => MatrixEntry::Row(f.list_items(value.data).iter().map(Val::as_f32).collect()),
                _ => MatrixEntry::Other,
            }).collect();
            return match color_matrix(&entries, [255; 4]) {
                Some(ColorValue::Matrix(matrix)) => matrix,
                Some(ColorValue::Plain(rgba)) => diagonal(rgba),
                None => diagonal([255; 4]),
            };
        }
        diagonal([255; 4])
    }

    fn filter_parameter(&self, f: &Frame, kind: &str, name: &str, value: Val) -> Result<Val, String> {
        if name == "icon" {
            // A filter holds the resource as it was when assigned. Queue the
            // snapshot before the first appearance referencing it is published.
            return Ok(self.appearance_icon(value));
        }
        if name == "color" && matches!(kind, "color" | "rays" | "layer") {
            let matrix = self.filter_matrix(f, value);
            return Ok(Val { tag: 0x28, data: f.push_list(matrix.into_iter().map(Val::num).collect()) });
        }
        if name == "color" {
            let text = if value.tag == 0 { "#ffffff".to_owned() } else { self.string_of(value.data) };
            if value.tag != 0 && value.tag != 0x06 || super::colors::parse(&text).is_none() {
                return Err("bad color".into());
            }
            let (text, _) = bloom_colour(&text, None);
            return Ok(Val { tag: 0x06, data: self.alloc_string(text) });
        }
        if name == "transform" {
            return Ok(self.matrix_components(f, value).and_then(|m| self.new_matrix(f, m)).unwrap_or_else(Val::null));
        }
        Ok(value)
    }

    pub(crate) fn filter_read(&self, f: &Frame, filter: Val, id: u32) -> Result<Val, String> {
        let name = self.string_of(id);
        let kind = self.filter_type_name(filter);
        if !matches!(name.as_str(), "type" | "name") && !has_parameter(&kind, &name) {
            return Err(format!("filter argument {name} not found\n"));
        }
        let value = self.field_by_name(filter, &name).unwrap_or_else(Val::null);
        if name == "color" && matches!(kind.as_str(), "color" | "rays" | "layer") {
            let matrix = self.filter_matrix(f, value);
            return Ok(Val { tag: 0x28, data: f.push_list(matrix.into_iter().map(Val::num).collect()) });
        }
        if name == "transform" {
            let matrix = self.matrix_components(f, value).unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
            return self.new_matrix(f, matrix).ok_or_else(|| "bad matrix".to_owned());
        }
        Ok(value)
    }

    pub(crate) fn filter_write(&self, f: &Frame, filter: Val, id: u32, value: Val) -> Result<(), String> {
        let name = self.string_of(id);
        let kind = self.filter_type_name(filter);
        if name == "type" || name != "name" && !has_parameter(&kind, &name) {
            return Err(format!("filter argument {name} not found\n"));
        }
        let value = self.filter_parameter(f, &kind, &name, value)?;
        let old = f.heap().set(filter.data, id, value);
        if let Some(class) = f.heap().allocated_class(filter.data) {
            after_var_write(f, filter.data, class, id, old != Some(value));
        }
        if name == "name" { return Err(format!("filter argument {name} not found\n")); }
        Ok(())
    }
    /// Whether `var` is the `filters` var of an atom or image-family object.
    pub(crate) fn is_filters_var(&self, f: &Frame, var: &Var) -> bool {
        let Var::Field(id) = *var else { return false };
        if self.string_of(id) != "filters" {
            return false;
        }
        field_target(f).is_some_and(|owner| self.has_appearance_var(f, Val::object(owner as u32)))
    }

    /// The atom whose `filters` holds this attached filter.
    pub(crate) fn filter_owner(&self, v: Val) -> Option<u32> {
        self.world.filters.owner_of(v.data)
    }

    /// Whether this filter value was attached and then removed or replaced. A
    /// held proxy to it still reads its old fields, but writes fail in dd.exe.
    pub(crate) fn is_detached_filter(&self, v: Val) -> bool {
        self.world.filters.detached.borrow().contains(&v.data)
    }

    /// Whether an animate() filter target still resolves through its owner's live
    /// filters list. A normalised duplicate-name target resolves by its recorded
    /// name; an unnamed target must still be the exact attached value.
    pub(crate) fn filter_target_live(&self, f: &Frame, filter: Val, owner: u32) -> bool {
        if !self.is_filter(filter) {
            return false;
        }
        if !f.heap().exists(owner) {
            return false;
        }
        let Some(list) = self.field_by_name(Val::object(owner), "filters").filter(|l| l.tag == 0x28) else {
            return false;
        };
        let name = self.filter_lookup_name(f, filter);
        f.list_items(list.data).iter().any(|item| {
            *item == filter
                || (self.is_filter(*item)
                    && !name.is_empty()
                    && self.filter_lookup_name(f, *item) == name)
        })
    }

    fn cached_id(&self, get: fn(FilterIds) -> u32, fallback: &str) -> u32 {
        self.world.filters.ids.get().map(get)
            .unwrap_or_else(|| self.alloc_string(fallback.to_owned()))
    }

    fn tag_id(&self) -> u32 { self.cached_id(|i| i.tag, TAG_FIELD) }
    fn ref_name_id(&self) -> u32 { self.cached_id(|i| i.ref_name, REF_NAME_FIELD) }
    fn inline_ref_id(&self) -> u32 { self.cached_id(|i| i.inline_ref, INLINE_REF_FIELD) }
    fn filter_name_id(&self) -> u32 { self.cached_id(|i| i.name, "name") }
    pub(crate) fn filters_id(&self) -> u32 { self.cached_id(|i| i.filters, "filters") }
    fn alpha_id(&self) -> u32 { self.cached_id(|i| i.alpha, "alpha") }
    fn threshold_id(&self) -> u32 { self.cached_id(|i| i.threshold, "threshold") }
    pub(crate) fn filter_vars_id(&self) -> u32 { self.cached_id(|i| i.vars, "vars") }

    /// Whether `var` is the unsupported `vars` pseudo-list on a filter, either as
    /// `F.vars` or through the vars proxy of a filter-valued list element.
    pub(crate) fn is_filter_vars_access(&self, f: &Frame, var: &Var) -> bool {
        let cache = f.cache.get();
        match *var {
            Var::Field(id) => cache.tag == 0x29 && self.is_filter(cache) && id == self.filter_vars_id(),
            Var::CacheIndex => cache.tag == 0x28 && f.world.vars_proxies.borrow().get(&cache.data).copied()
                .is_some_and(|proxy| matches!(proxy, VarProxy::Obj(owner) if self.is_filter(Val::object(owner)))),
            _ => false,
        }
    }

    /// The atom whose live `filters` var is this list. A copied list keeps its
    /// filters' owner records, so an entry alone is not enough.
    pub(crate) fn filter_list_owner(&self, f: &Frame, list: Val) -> Option<u32> {
        if list.tag != 0x28 {
            return None;
        }
        let state = &self.world.filters;
        if let Some(owner) = state.filter_lists.borrow().get(&list.data).copied() {
            // A reassigned `filters` var leaves the old list behind as a plain list.
            let live = self.field_by_name(Val::object(owner), "filters");
            if live.is_some_and(|l| l.tag == 0x28 && l.data == list.data) {
                return Some(owner);
            }
            state.filter_lists.borrow_mut().remove(&list.data);
        }
        if state.non_filter_lists.borrow().contains(&list.data) {
            return None;
        }
        let owner = if let Some(owner) = f
            .list_items(list.data)
            .into_iter()
            .find(|v| self.is_filter(*v))
            .and_then(|v| self.filter_owner(v))
        {
            let live = self.field_by_name(Val::object(owner), "filters");
            live.filter(|l| l.tag == 0x28 && l.data == list.data).map(|_| owner)
        } else {
            // An empty attached list has no filter to infer from.
            let filters_id = self.filters_id();
            let heap = f.heap();
            (0..heap.arena_len()).find(|&id| heap.own(id, filters_id) == Some(list))
        };
        if let Some(owner) = owner {
            state.filter_lists.borrow_mut().insert(list.data, owner);
        } else {
            state.non_filter_lists.borrow_mut().insert(list.data);
        }
        owner
    }

    /// The owner of a list already known to be attached, without discovering it
    /// by scanning every object. Hot paths such as indexed writes call this: a
    /// scan per new list made a TG boot an order of magnitude slower.
    pub(crate) fn known_filter_list_owner(&self, list: Val) -> Option<u32> {
        if list.tag != 0x28 {
            return None;
        }
        let state = &self.world.filters;
        let owner = state.filter_lists.borrow().get(&list.data).copied()?;
        let live = self.field_by_name(Val::object(owner), "filters");
        if live.is_some_and(|l| l.tag == 0x28 && l.data == list.data) {
            Some(owner)
        } else {
            state.filter_lists.borrow_mut().remove(&list.data);
            None
        }
    }

    pub(super) fn note_filter_list(&self, list: Val, owner: u32) {
        if list.tag == 0x28 {
            self.world.filters.filter_lists.borrow_mut().insert(list.data, owner);
            self.world.filters.non_filter_lists.borrow_mut().remove(&list.data);
        }
    }

    /// The special list and its proxies are views of this owner. A copied
    /// filters list, including one held by an appearance, is independent.
    pub(crate) fn forget_owned_filters(&self, owner: u32) {
        if self.world.filters.filter_lists.borrow().is_empty() { return; }
        let field = self.special_list_ids()[3];
        let Some(list) = self.heap().own(owner, field).filter(|v| v.tag == 0x28) else { return };
        if self.world.filters.filter_lists.borrow().get(&list.data) == Some(&owner) {
            self.world.filters.detach(&self.lists().positional_items(list.data));
            self.lists().clear(list.data);
            self.world.filters.forget_list(list.data);
        }
    }

    pub(super) fn forget_owned_filters_in(&self, rect: crate::engine::level::Rect) {
        let matched: Vec<(u32, u32)> = {
            let lists = self.world.filters.filter_lists.borrow();
            if lists.is_empty() {
                return;
            }
            lists.iter()
                .filter(|&(_, &owner)| rect.contains(owner))
                .map(|(&list, &owner)| (list, owner))
                .collect()
        };
        if matched.is_empty() {
            return;
        }
        let field = self.special_list_ids()[3];
        for (list, owner) in matched {
            if self.heap().own(owner, field) == Some(Val { tag: 0x28, data: list })
                && self.world.filters.filter_lists.borrow().get(&list) == Some(&owner)
            {
                self.world.filters.detach(&self.lists().positional_items(list));
                self.lists().clear(list);
                self.world.filters.forget_list(list);
            }
        }
    }

    pub(crate) fn is_filter(&self, v: Val) -> bool {
        if v.tag != 0x29 {
            return false;
        }
        // Most object values are not even of the class filters use; gate the
        // builtin-type lookup on that cheap id comparison.
        let Some(class) = self.world.filters.filter_class.get() else { return false };
        self.heap().class_of(v.data) == Some(class)
            && self.builtin_types.borrow().get(&v.data).is_some_and(|t| t.path == FILTER_PATH)
    }

    pub(crate) fn is_filter_class(&self, object: u32, class: u32) -> bool {
        self.world.filters.filter_class.get() == Some(class)
            && self.builtin_types.borrow().get(&object).is_some_and(|t| t.path == FILTER_PATH)
    }

    /// A filter's tag byte (0 until it joins an atom's list).
    pub(crate) fn filter_tag(&self, v: Val) -> u8 {
        let id = self.tag_id();
        self.heap().own(v.data, id)
            .map_or(0, |t| t.as_f32() as u8)
    }

    fn filter_type_name(&self, v: Val) -> String {
        self.field_by_name(v, "type").map(|t| self.render_val(&t)).unwrap_or_default()
    }

    fn filter_object(&self, f: &Frame, mut params: Vec<(u32, Val)>) -> Val {
        let class_id = self.builtin_class(FILTER_PATH, &mut params);
        self.world.filters.filter_class.set(Some(class_id));
        let id = f.heap().alloc_with_text_kind(class_id, &params, 0x53);
        self.register_builtin(id, FILTER_PATH);
        Val::object(id)
    }

    /// `filter(type = ..., param = ...)` from its named-argument list. Every
    /// slot the type has is filled: the given value or the engine default.
    pub(crate) fn make_filter(&self, f: &Frame, args: Val) -> Result<Val, String> {
        if args.tag != 0x28 {
            return Ok(Val::null());
        }
        let mut params: Vec<(u32, Val)> = Vec::new();
        let mut kind = None;
        let mut alpha = None;
        {
            let lists = f.lists();
            for key in lists.items(args.data) {
                let Some(value) = lists.get(args.data, key) else { continue };
                let name = self.render_val(&key);
                if name == "type" {
                    kind = Some(self.render_val(&value));
                    params.push((self.type_field, value));
                } else {
                    if name == "alpha" {
                        alpha = Some(value);
                    }
                    params.push((self.alloc_string(name), value));
                }
            }
        }
        let Some(kind) = kind.filter(|k| TYPES.contains(&k.as_str())) else {
            return Ok(Val::null());
        };
        for (id, value) in &mut params {
            let name = self.string_of(*id);
            if name != "type" && name != "name" && !has_parameter(&kind, &name) {
                return Err(format!("filter argument {name} not found\n"));
            }
            *value = self.filter_parameter(f, &kind, &name, *value)?;
        }
        for (name, default) in defaults(&kind) {
            let id = self.alloc_name(*name);
            if params.iter().any(|(k, _)| *k == id) {
                continue;
            }
            let value = match default {
                Default::Num(n) => Val::num(*n),
                Default::Text(t) => Val { tag: 0x06, data: self.alloc_string((*t).to_owned()) },
                Default::HalfIconWidth => Val::num(f32::from(self.world.tile_w) * 0.5),
            };
            params.push((id, value));
        }
        let tag_id = self.tag_id();
        params.push((tag_id, Val::num(0.0)));
        self.world.filters.ids.set(Some(FilterIds {
            alpha: self.alloc_name("alpha"),
            threshold: self.alloc_name("threshold"),
            tag: tag_id,
            type_id: self.type_field,
            name: self.alloc_name("name"),
            filters: self.alloc_name("filters"),
            vars: self.alloc_name("vars"),
            ref_name: self.alloc_string(REF_NAME_FIELD.to_owned()),
            inline_ref: self.alloc_string(INLINE_REF_FIELD.to_owned()),
        }));
        let filter = self.filter_object(f, params);
        if kind == "bloom" {
            // Bloom keeps `alpha` in the top byte of its threshold colour; a
            // call without `alpha` leaves the colour's own (the default 0).
            let current = self.field_by_name(filter, "threshold").unwrap_or(Val::null());
            self.set_bloom_pair(f, filter, current, alpha);
        }
        Ok(filter)
    }

    /// Store bloom's `threshold` colour and `alpha` after a write to either:
    /// `alpha` (when given) replaces the colour's top byte; otherwise the
    /// colour's own alpha (255 when it names none) is what `alpha` reads
    /// (FilterBase's var setter; tests/probes_diff/filterdefaults).
    pub(crate) fn set_bloom_pair(&self, f: &Frame, filter: Val, colour: Val, alpha: Option<Val>) {
        let text = if matches!(colour.tag, 0x06 | 0x0d) { self.string_of(colour.data) } else { String::new() };
        let (text, a) = bloom_colour(&text, alpha);
        let colour = Val { tag: 0x06, data: self.alloc_string(text) };
        let (threshold, alpha_id) = (self.threshold_id(), self.alpha_id());
        f.heap().set(filter.data, threshold, colour);
        f.heap().set(filter.data, alpha_id, Val::num(f32::from(a)));
    }

    /// A filter's parameters with its tag left out: what the engine interns a
    /// filter by (FilterBase::Compare covers type, name and every parameter).
    fn filter_params(&self, f: &Frame, v: Val) -> Vec<(u32, Val)> {
        let hidden = [self.tag_id(), self.ref_name_id(), self.inline_ref_id()];
        let mut params = Vec::new();
        f.heap().own_fields(v.data, &mut params);
        params.retain(|(id, _)| !hidden.contains(id));
        params
    }

    /// Filter fields for `json_encode(filter)`: `"type"`, optional non-empty
    /// `"name"`, then each parameter of that filter type in BYOND's built-in
    /// parameter order (including unset slots with their engine defaults).
    pub(crate) fn filter_json_entries(&self, f: &Frame, v: Val) -> Vec<(String, Val)> {
        let mut out = Vec::new();
        let kind = self.filter_type_name(v);
        if !kind.is_empty() {
            let ty = self.field_by_name(v, "type").unwrap_or_else(|| Val {
                tag: 0x06,
                data: self.alloc_string(kind.clone()),
            });
            out.push(("type".to_owned(), ty));
        }
        if let Some(name) = self.field_by_name(v, "name") {
            if matches!(name.tag, 0x06 | 0x0d) && !self.string_of(name.data).is_empty() {
                out.push(("name".to_owned(), name));
            }
        }
        let param_names: &[&str] = match kind.as_str() {
            "blur" => &["size"],
            "outline" => &["color", "flags", "size"],
            "drop_shadow" => &["x", "y", "color", "size", "offset"],
            "motion_blur" => &["x", "y"],
            "wave" => &["x", "y", "flags", "size", "offset"],
            "ripple" => &["x", "y", "repeat", "falloff", "flags", "size", "radius"],
            "alpha" => &["icon", "x", "y", "flags", "render_source"],
            "displace" => &["icon", "x", "y", "flags", "size", "render_source"],
            "color" => &["color", "space"],
            "radial_blur" => &["x", "y", "size", "offset"],
            "angular_blur" => &["x", "y", "size", "offset"],
            "rays" => &["density", "x", "y", "color", "flags", "size", "offset", "threshold", "factor"],
            "layer" => &["icon", "x", "y", "transform", "color", "blend_mode", "flags", "render_source"],
            "bloom" => &["size", "offset", "threshold"],
            _ => &[],
        };
        for &param in param_names {
            let id = self.alloc_string(param.to_owned());
            let mut val = self.filter_read(f, v, id).unwrap_or_else(|_| Val::null());
            if (param == "render_source" || (kind == "displace" && param == "icon")) && val.tag == 0x00 {
                val = Val { tag: 0x06, data: self.alloc_string(String::new()) };
            }
            out.push((param.to_owned(), val));
        }
        out
    }

    fn filter_name(&self, v: Val) -> String {
        self.field_by_name(v, "name").map(|n| self.render_val(&n)).unwrap_or_default()
    }

    /// The name a list slot answers to. A duplicate-name `+=` empties the old
    /// slot's own name but leaves the name it was added under in `REF_NAME_FIELD`;
    /// name lookups, removal and whole-list assignment all use that recorded name.
    fn filter_lookup_name(&self, f: &Frame, v: Val) -> String {
        let name = self.filter_name(v);
        if name.is_empty() { self.filter_ref_name(f, v) } else { name }
    }

    /// The name this filter value was looked up by, if it carries one. Unlike
    /// `filter_name`, this survives the old slot being renamed to an empty stub.
    fn filter_ref_name(&self, f: &Frame, v: Val) -> String {
        if !self.is_filter(v) {
            return String::new();
        }
        let id = self.ref_name_id();
        let Some(value) = f.heap().own(v.data, id) else {
            return String::new();
        };
        if matches!(value.tag, 0x06 | 0x0d) { frame_string(f, value.data) } else { String::new() }
    }

    fn filter_inline_ref(&self, f: &Frame, v: Val) -> bool {
        if !self.is_filter(v) {
            return false;
        }
        let id = self.inline_ref_id();
        f.heap().own(v.data, id)
            .is_some_and(|v| v.as_f32() != 0.0)
    }

    fn set_filter_hidden(&self, f: &Frame, object: u32, id: u32, value: Option<Val>) {
        f.heap().set(object, id, value.unwrap_or_else(Val::null));
    }

    /// A standalone copy of a filter value with only its inline-proxy marker changed.
    /// Assigning a duplicate-name proxy to a local turns it into this normalised value;
    /// dd.exe then animates it successfully (animate T55).
    pub(crate) fn normalise_inline_filter(&self, f: &Frame, v: Val) -> Val {
        if !self.filter_inline_ref(f, v) {
            return v;
        }
        let inline_id = self.inline_ref_id();
        let mut params = Vec::new();
        f.heap().own_fields(v.data, &mut params);
        if let Some((_, value)) = params.iter_mut().find(|(id, _)| *id == inline_id) {
            *value = Val::null();
        }
        let copy = self.filter_object(f, params);
        if let Some(owner) = self.world.filters.owner_of(v.data) {
            self.world.filters.owners.borrow_mut().insert(copy.data, owner);
        }
        copy
    }

    /// Mark a filter value that came straight from a filters list whose name has more
    /// than one slot. animate() cannot re-index it (animate T49/T53/T54).
    fn mark_inline_filter(&self, f: &Frame, v: Val) -> Val {
        if !self.is_filter(v) || self.filter_inline_ref(f, v) {
            return v;
        }
        let mut params = Vec::new();
        f.heap().own_fields(v.data, &mut params);
        let inline_id = self.inline_ref_id();
        params.retain(|(id, _)| *id != inline_id);
        params.push((inline_id, Val::num(1.0)));
        let copy = self.filter_object(f, params);
        if let Some(owner) = self.world.filters.owner_of(v.data) {
            self.world.filters.owners.borrow_mut().insert(copy.data, owner);
        }
        copy
    }

    /// Late-bind a filter reference through its recorded name: a duplicate-name slot
    /// reads the newest live filter with that name, or its own stub once the name is gone.
    pub(crate) fn resolve_filter_ref(&self, f: &Frame, v: Val) -> Val {
        if !self.is_filter(v) {
            return v;
        }
        let name = self.filter_ref_name(f, v);
        if name.is_empty() {
            return v;
        }
        let Some(owner) = self.world.filters.owner_of(v.data) else { return v };
        let live = self.field_by_name(Val::object(owner), "filters").filter(|l| l.tag == 0x28);
        let Some(live) = live else { return v };
        f.list_items(live.data).into_iter().rev()
            .find(|item| self.is_filter(*item) && self.filter_name(*item) == name)
            .unwrap_or(v)
    }

    /// A direct list read of a filter value whose lookup name has several slots is
    /// the stale inline proxy animate() cannot re-index (animate T49/T53/T54).
    /// Holding it in a local normalises it first (T55), so only the direct read marks it.
    pub(crate) fn mark_inline_from_list(&self, f: &Frame, list: Val, v: Val) -> Val {
        if list.tag != 0x28 || !self.is_filter(v) {
            return v;
        }
        let name = self.filter_ref_name(f, v);
        if name.is_empty() {
            return v;
        }
        let slots = f.list_items(list.data).into_iter()
            .filter(|item| self.is_filter(*item) && self.filter_ref_name(f, *item) == name)
            .count();
        if slots > 1 { self.mark_inline_filter(f, v) } else { v }
    }

    pub(crate) fn is_inline_filter_ref(&self, f: &Frame, v: Val) -> bool {
        self.filter_inline_ref(f, v)
    }

    /// The text tags a named lookup can arrive with. Both address the same
    /// interned name, so the name index is stored under both.
    fn filter_name_keys(&self, name: &str) -> [Val; 2] {
        let id = self.alloc_name(name);
        [Val { tag: 0x06, data: id }, Val { tag: 0x0d, data: id }]
    }

    /// Rebuild the name index of an attached filter list. dd.exe lets
    /// `filters["name"]` read an entry without adding the name to the vector, and
    /// the last entry with a name answers repeated-name lookups (filterprobe).
    fn rebuild_filter_names(&self, f: &Frame, list: Val) {
        if list.tag != 0x28 {
            return;
        }
        f.lists().remove_text_keys(list.data);
        for item in f.list_items(list.data) {
            if !self.is_filter(item) {
                continue;
            }
            let name = self.filter_lookup_name(f, item);
            if name.is_empty() {
                continue;
            }
            for key in self.filter_name_keys(&name) {
                f.lists().set_assoc(list.data, key, item);
            }
        }
    }

    /// A copy of filter `v` joining `owner`'s filters list, whose current
    /// entries are `siblings`. It keeps its tag unless that is 0 or another
    /// filter of its type there already has it (IdArray_AddFiltersFromValue).
    /// A filter equal in parameters to one already there is the same interned
    /// filter in the engine, so it carries that one's tag.
    fn attached_copy(&self, f: &Frame, owner: u32, v: Val, siblings: &[Val], ref_name: Option<&str>) -> Val {
        let mut params = Vec::new();
        f.heap().own_fields(v.data, &mut params);
        let kind = self.filter_type_name(v);
        let same_kind: Vec<Val> = siblings.iter().copied()
            .filter(|s| self.is_filter(*s) && self.filter_type_name(*s) == kind)
            .collect();
        let interned = self.filter_params(f, v);
        let tag = if let Some(twin) = same_kind.iter().find(|s| self.filter_params(f, **s) == interned) {
            self.filter_tag(*twin)
        } else {
            let taken: Vec<u8> = same_kind.iter().map(|s| self.filter_tag(*s)).collect();
            let own = self.filter_tag(v);
            if own != 0 && !taken.contains(&own) { own } else { next_tag(&taken) }
        };
        let copy = self.filter_object(f, params);
        let tag_id = self.tag_id();
        f.heap().set(copy.data, tag_id, Val::num(f32::from(tag)));
        let ref_id = self.ref_name_id();
        let ref_value = ref_name.filter(|n| !n.is_empty())
            .map(|name| Val { tag: 0x06, data: self.alloc_name(name) });
        self.set_filter_hidden(f, copy.data, ref_id, ref_value);
        let inline_id = self.inline_ref_id();
        self.set_filter_hidden(f, copy.data, inline_id, Some(Val::null()));
        self.world.filters.owners.borrow_mut().insert(copy.data, owner);
        copy
    }

    /// The old slot of a duplicate-name `+=`: a copy with the same parameters and tag
    /// but no stored name. Its reads resolve through `REF_NAME_FIELD` while a filter
    /// with that name is still live, then fall back to this stub (filterprobe T33/T38).
    fn filter_stub(&self, f: &Frame, owner: u32, old: Val, ref_name: &str) -> Val {
        let name_id = self.filter_name_id();
        let ref_id = self.ref_name_id();
        let inline_id = self.inline_ref_id();
        let mut params = Vec::new();
        f.heap().own_fields(old.data, &mut params);
        params.retain(|(id, _)| *id != name_id && *id != ref_id && *id != inline_id);
        params.push((name_id, Val { tag: 0x06, data: self.alloc_string(String::new()) }));
        params.push((ref_id, Val { tag: 0x06, data: self.alloc_string(ref_name.to_owned()) }));
        params.push((inline_id, Val::null()));
        let stub = self.filter_object(f, params);
        let tag = self.filter_tag(old);
        let tag_id = self.tag_id();
        f.heap().set(stub.data, tag_id, Val::num(f32::from(tag)));
        self.world.filters.owners.borrow_mut().insert(stub.data, owner);
        stub
    }

    /// A parameter dictionary supplies one filter. Positional lists can group
    /// entries up to two levels deep. An attached filters list has a synthetic
    /// name index, but still supplies its slots in order.
    fn collect_filter_values(
        &self,
        f: &Frame,
        value: Val,
        depth: u8,
        items: &mut Vec<Val>,
    ) -> Result<(), String> {
        if self.is_filter(value) {
            items.push(value);
        } else if value.tag == 0x28 {
            let lists = f.lists();
            if (lists.is_alist(value.data) || lists.has_associations(value.data))
                && self.known_filter_list_owner(value).is_none()
            {
                let filter = self.make_filter(f, value)?;
                if self.is_filter(filter) {
                    items.push(filter);
                }
            } else if depth < 2 {
                for entry in lists.items(value.data) {
                    self.collect_filter_values(f, entry, depth + 1, items)?;
                }
            }
        }
        Ok(())
    }

    /// Attach the supplied filters in order. Whole-list assignment removes the last same-name filter;
    /// `+=` leaves the old slot as an empty-named stub carrying the name as its
    /// lookup key, then appends the new named copy (filterprobe T23/T28/T35).
    fn join_filters(
        &self,
        f: &Frame,
        owner: u32,
        mut list: Vec<Val>,
        items: impl IntoIterator<Item = Val>,
        replace_named: bool,
    ) -> Vec<Val> {
        for item in items {
            let name = self.filter_lookup_name(f, item);
            let hits: Vec<usize> = if name.is_empty() {
                Vec::new()
            } else {
                list.iter()
                    .enumerate()
                    .filter_map(|(i, e)| (self.filter_lookup_name(f, *e) == name).then_some(i))
                    .collect()
            };
            let siblings: Vec<Val> = list
                .iter()
                .copied()
                .enumerate()
                .filter_map(|(i, e)| (!hits.contains(&i)).then_some(e))
                .collect();
            let copy = self.attached_copy(f, owner, item, &siblings, Some(&name));
            if replace_named {
                for i in hits.into_iter().rev() {
                    self.world.filters.detach(&[list.remove(i)]);
                }
            } else {
                for i in hits {
                    let stub = self.filter_stub(f, owner, list[i], &name);
                    self.world.filters.detach(&[list[i]]);
                    list[i] = stub;
                }
            }
            list.push(copy);
        }
        list
    }

    /// `filters[key] = value` on an attached filter list. A positional filter write
    /// replaces one entry, `null` removes it, and other values are rejected. A named
    /// write replaces only the last entry with that name; a missing or non-filter
    /// named write changes nothing (filterprobe T25/T29/T38/T39/T42).
    pub(crate) fn filter_list_index_set(
        &self,
        f: &Frame,
        owner: u32,
        list: Val,
        key: Val,
        value: Val,
    ) -> Result<bool, String> {
        if list.tag != 0x28 {
            return Ok(false);
        }
        let named = matches!(key.tag, 0x06 | 0x0d);
        let mut items = f.list_items(list.data);
        let indices: Vec<usize> = if key.tag == 0x2a && !f.lists().is_alist(list.data) {
            let index = key.as_f32() as i64;
            match (index >= 1).then_some(index as usize - 1) {
                Some(i) => vec![i],
                None => return Ok(true),
            }
        } else if named {
            let wanted = self.string_of(key.data);
            match items.iter().rposition(|&e| self.filter_lookup_name(f, e) == wanted) {
                Some(i) => vec![i],
                None => return Ok(true),
            }
        } else {
            return Ok(false);
        };
        if indices.iter().any(|&i| i >= items.len()) {
            return Ok(false);
        }
        if !self.is_filter(value) {
            if !named && value.tag == 0x00 {
                for &i in &indices {
                    self.world.filters.detach(&[items[i]]);
                }
                for i in indices.into_iter().rev() {
                    items.remove(i);
                }
                f.lists().replace_items(list.data, items);
                self.rebuild_filter_names(f, list);
                note_filters_changed(f, owner);
                return Ok(true);
            }
            if named {
                return Ok(true);
            }
            return Err("cannot write to indexed value in this type of list".into());
        }
        let siblings: Vec<Val> = items
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(n, v)| (!indices.contains(&n)).then_some(v))
            .collect();
        let name = self.filter_name(value);
        let copy = self.attached_copy(f, owner, value, &siblings, Some(&name));
        for &i in &indices {
            self.world.filters.detach(&[items[i]]);
            items[i] = copy;
        }
        f.lists().replace_items(list.data, items);
        self.rebuild_filter_names(f, list);
        note_filters_changed(f, owner);
        Ok(true)
    }

    /// `A.filters += x`.
    pub(crate) fn add_filters(&self, f: &Frame, owner: u32, list: Val, value: Val) {
        if list.tag != 0x28 {
            return;
        }
        self.note_filter_list(list, owner);
        let entries = if value.tag == 0x28 { f.list_items(value.data) } else { vec![value] };
        let items = entries.into_iter().filter(|v| self.is_filter(*v));
        let joined = self.join_filters(f, owner, f.list_items(list.data), items, false);
        f.lists().replace_items(list.data, joined);
        self.rebuild_filter_names(f, list);
        note_filters_changed(f, owner);
    }

    /// `A.filters -= x` (LocSub_filters), for each filter or name in `x`. Text
    /// removes the last filter with that name. One of this atom's own entries is
    /// found by its name, or by type and tag when unnamed; any other filter by
    /// the last entry with equal parameters. Other values remove nothing.
    pub(crate) fn remove_filters(&self, f: &Frame, owner: u32, list: Val, value: Val) {
        if list.tag != 0x28 {
            return;
        }
        self.note_filter_list(list, owner);
        let params = |v: Val| self.filter_params(f, v);
        let name = |v: Val| self.filter_lookup_name(f, v);
        let gone = if value.tag == 0x28 { f.list_items(value.data) } else { vec![value] };
        let mut items = f.list_items(list.data);
        let mut changed = false;
        for g in gone {
            // Every search runs from the end, so the last match goes.
            let hit = if matches!(g.tag, 0x06 | 0x0d) {
                // Text: the filter with that name.
                let wanted = self.string_of(g.data);
                items.iter().rposition(|&e| name(e) == wanted)
            } else if !self.is_filter(g) {
                None
            } else if self.world.filters.owner_of(g.data) == Some(owner) {
                // An entry of this atom's own list: by name when it has one, else
                // by type and tag. Equal unnamed filters share one interned id and
                // tag in the engine, so the last of them goes.
                let (g_name, g_kind, g_tag) = (name(g), self.filter_type_name(g), self.filter_tag(g));
                items.iter().rposition(|&e| {
                    if g_name.is_empty() {
                        name(e).is_empty() && self.filter_type_name(e) == g_kind && self.filter_tag(e) == g_tag
                    } else {
                        name(e) == g_name
                    }
                })
            } else {
                // A standalone filter or another atom's: equal type, name and
                // parameters, whatever the tag (FilterBase::Compare).
                let g_params = params(g);
                items.iter().rposition(|&e| params(e) == g_params)
            };
            if let Some(i) = hit {
                self.world.filters.detach(&[items.remove(i)]);
                changed = true;
            }
        }
        if changed {
            f.lists().replace_items(list.data, items);
            self.rebuild_filter_names(f, list);
            note_filters_changed(f, owner);
        }
    }

    pub(super) fn copy_appearance_filters(&self, f: &Frame, owner: u32, value: Val) -> Val {
        if let Some(old) = f.heap().own(owner, self.filters_id()).filter(|v| v.tag == 0x28) {
            self.world.filters.detach(&f.list_items(old.data));
        }
        if value.tag != 0x28 {
            return Val::null();
        }
        // An appearance already has its final slot ordering, including any duplicate
        // names. Give each slot a filter attached to the destination, preserving its tag.
        let items = f.list_items(value.data).into_iter().filter(|v| self.is_filter(*v)).map(|filter| {
            let copy = self.copy_filter_value(f, filter);
            self.world.filters.owners.borrow_mut().insert(copy.data, owner);
            copy
        }).collect();
        self.owned_filter_list(f, owner, items)
    }

    /// An interned appearance captures filter parameters at the time of the read.
    /// Internal runtime bookkeeping fields (`__filter_tag`, `__filter_inline_ref`,
    /// redundant `__filter_ref_name`), empty/null names, null optional params, and
    /// identity transforms are omitted so equal filters intern to one key
    /// (dd.exe FilterBase::Compare; probe overlayplanes_long T14, T31, T36).
    pub(super) fn append_filter_appearance_key(&self, f: &Frame, filter: Val, key: &mut Vec<(u32, u8, u32)>) {
        let mut params = Vec::new();
        f.heap().own_fields(filter.data, &mut params);
        params.sort_unstable_by_key(|p| p.0);
        let tag_id = self.tag_id();
        let ref_name_id = self.ref_name_id();
        let inline_ref_id = self.inline_ref_id();
        let name_id = self.filter_name_id();
        let own_name = self.filter_name(filter);
        let count_at = key.len();
        key.push((u32::MAX, filter.tag, 0));
        let mut emitted = 0u32;
        for (id, v) in params {
            if id == tag_id || id == inline_ref_id || v.tag == 0x00 {
                continue;
            }
            if id == name_id {
                if matches!(v.tag, 0x06 | 0x0d) && self.string_of(v.data).is_empty() {
                    continue;
                }
            } else if id == ref_name_id {
                if !matches!(v.tag, 0x06 | 0x0d) {
                    continue;
                }
                let ref_name = self.string_of(v.data);
                if ref_name.is_empty() || ref_name == own_name {
                    continue;
                }
            }
            if v.tag == 0x28 {
                let values = f.list_items(v.data);
                key.push((id, v.tag, values.len() as u32));
                key.extend(values.iter().map(|x| {
                    let data = if x.tag == 0x2a && x.as_f32() == 0.0 { 0.0f32.to_bits() } else { x.data };
                    (u32::MAX, x.tag, data)
                }));
                emitted += 1;
            } else if v.tag == 0x29 && let Some(matrix) = self.matrix_components(f, v) {
                if matrix == [1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
                    continue;
                }
                key.push((id, v.tag, 6));
                key.extend(matrix.iter().map(|x| (u32::MAX, 0x2a, x.to_bits())));
                emitted += 1;
            } else if v.tag == 0x2a {
                let data = if v.as_f32() == 0.0 { 0.0f32.to_bits() } else { v.data };
                key.push((id, v.tag, data));
                emitted += 1;
            } else {
                let tag = if v.tag == 0x0d { 0x06 } else { v.tag };
                key.push((id, tag, v.data));
                emitted += 1;
            }
        }
        key[count_at].2 = emitted;
    }

    pub(super) fn copy_filter_value(&self, f: &Frame, filter: Val) -> Val {
        let mut params = Vec::new();
        f.heap().own_fields(filter.data, &mut params);
        self.filter_object(f, params)
    }

    fn owned_filter_list(&self, f: &Frame, owner: u32, items: Vec<Val>) -> Val {
        let list = Val { tag: 0x28, data: f.push_list(items) };
        self.note_filter_list(list, owner);
        self.rebuild_filter_names(f, list);
        list
    }

    /// `A.filters = x`: a fresh list of copies (empty for null). The caller's
    /// var write journals the change.
    pub(crate) fn filters_list_for(&self, f: &Frame, owner: u32, value: Val) -> Result<Val, String> {
        let mut items = Vec::new();
        self.collect_filter_values(f, value, 0, &mut items)?;
        if let Some(old) = self.field_by_name(Val::object(owner), "filters").filter(|l| l.tag == 0x28) {
            self.world.filters.detach(&f.list_items(old.data));
        }
        let joined = self.join_filters(f, owner, Vec::new(), items, true);
        Ok(self.owned_filter_list(f, owner, joined))
    }

    /// How a filter prints: "" on its own, `name.filters[i]` once in a list.
    pub(crate) fn filter_text(&self, v: Val) -> String {
        let Some(owner) = self.world.filters.owner_of(v.data) else {
            return String::new();
        };
        let owner_val = Val::object(owner);
        let name = self.field_by_name(owner_val, "name").map(|n| self.render_val(&n)).unwrap_or_default();
        let list = self.field_by_name(owner_val, "filters").filter(|l| l.tag == 0x28);
        let index = list
            .map(|l| self.lists().items(l.data))
            .and_then(|items| items.iter().position(|item| *item == v))
            .map_or(0, |i| i + 1);
        format!("{name}.filters[{index}]")
    }

    pub(crate) fn ensure_filter_ids(&self) {
        if self.world.filters.ids.get().is_some() && self.world.filters.filter_class.get().is_some() {
            return;
        }
        let mut empty = Vec::new();
        let class_id = self.builtin_class(FILTER_PATH, &mut empty);
        self.world.filters.filter_class.set(Some(class_id));
        let tag_id = self.alloc_string(TAG_FIELD.to_owned());
        self.world.filters.ids.set(Some(FilterIds {
            alpha: self.alloc_name("alpha"),
            threshold: self.alloc_name("threshold"),
            tag: tag_id,
            type_id: self.type_field,
            name: self.alloc_name("name"),
            filters: self.alloc_name("filters"),
            vars: self.alloc_name("vars"),
            ref_name: self.alloc_string(REF_NAME_FIELD.to_owned()),
            inline_ref: self.alloc_string(INLINE_REF_FIELD.to_owned()),
        }));
    }

    /// Restore a filter object during hand-over without re-running `make_filter`
    /// parameter coercions (which reject already-expanded color matrices or hidden fields).
    pub(crate) fn restore_filter_object(&self, f: &Frame, params: Vec<(u32, Val)>, detached: bool) -> Val {
        self.ensure_filter_ids();
        let v = self.filter_object(f, params);
        if detached {
            self.world.filters.detached.borrow_mut().insert(v.data);
        }
        v
    }

    /// Attach a restored filter object's owner link (for proxies held in vars).
    pub(crate) fn attach_filter_owner(&self, filter_id: u32, owner: u32) {
        self.ensure_filter_ids();
        self.world.filters.owners.borrow_mut().insert(filter_id, owner);
        self.world.filters.detached.borrow_mut().remove(&filter_id);
    }

    /// Attach a restored `filters` list directly to `owner`, preserving filter object identity
    /// with any vars referencing `owner.filters[i]` while wiring owner tracking and name lookup.
    pub(crate) fn attach_restored_filter_list(&self, f: &Frame, owner: u32, list: Val) {
        self.ensure_filter_ids();
        let filters_id = self.filters_id();
        if let Some(old) = f.heap().own(owner, filters_id).filter(|v| v.tag == 0x28 && v.data != list.data) {
            self.world.filters.detach(&f.list_items(old.data));
        }
        f.heap().set(owner, filters_id, list);
        if list.tag == 0x28 {
            self.note_filter_list(list, owner);
            let mut owners = self.world.filters.owners.borrow_mut();
            let mut detached = self.world.filters.detached.borrow_mut();
            for item in f.list_items(list.data) {
                if self.is_filter(item) {
                    owners.insert(item.data, owner);
                    detached.remove(&item.data);
                }
            }
            drop(detached);
            drop(owners);
            self.rebuild_filter_names(f, list);
        }
        note_filters_changed(f, owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_filter_assignment_recognizes_parameter_lists_inside_sequences() {
        crate::runtime::with_test_vm(|vm| {
            let owner = vm.heap().alloc(4, &[]);
            let f = vm.standalone_frame(Val::object(owner), 0);
            let text = |name: &str| Val { tag: 6, data: vm.alloc_name(name) };
            let descriptor = f.push_list(Vec::new());
            f.lists().set(descriptor, text("type"), text("blur"));
            f.lists().set(descriptor, text("size"), Val::num(12.0));
            let input = Val { tag: 0x28, data: f.push_list(vec![Val { tag: 0x28, data: descriptor }]) };
            let list = vm.filters_list_for(&f, owner, input).unwrap();
            let entries = f.list_items(list.data);
            assert_eq!(entries.len(), 1);
            let filter = entries[0];
            assert_eq!(vm.filter_owner(filter), Some(owner));
            assert_eq!(vm.field_by_name(filter, "size"), Some(Val::num(12.0)));
            f.lists().set(descriptor, text("size"), Val::num(2.0));
            assert_eq!(vm.field_by_name(filter, "size"), Some(Val::num(12.0)));
        });
    }

    #[test]
    fn runtime_filter_icon_is_pending_before_the_first_look_is_built() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(WORLD, 0);
            let bytes = include_bytes!("../../tests/probes_diff/filterparamsicon/tile.dmi");
            let source = vm.icon_store.cache_resource("tile.dmi".into(), bytes.to_vec());
            let icon = vm.icon_new(&[source]).unwrap();
            let mask = vm.scale_icon(icon, 7, 9).unwrap();
            let args = Val { tag: 0x28, data: f.push_list(Vec::new()) };
            let text = |name: &str| Val { tag: 6, data: vm.alloc_name(name) };
            f.lists().set(args.data, text("type"), text("alpha"));
            f.lists().set(args.data, text("icon"), mask);
            let filter = vm.make_filter(&f, args).unwrap();
            let resource = vm.filter_read(&f, filter, vm.icon_field).unwrap();
            assert_eq!(resource.tag, 0x0c);
            let pending = vm.icon_store.take_client_pending();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].0, resource.data);
            vm.icon_store.set_client_ordinal(resource.data, 12);
            assert_eq!(vm.icon_store.client_ordinal(resource.data), Some(12));
            assert_eq!(vm.icon_store.missed_ordinals(), 0);
        });
    }

    #[test]
    fn tags_follow_the_engine_rule() {
        assert_eq!(next_tag(&[]), 1);
        assert_eq!(next_tag(&[1, 2]), 3);
        // A removed filter leaves a gap; the next one still goes past the largest.
        assert_eq!(next_tag(&[2, 3]), 4);
        // All above 0x10: start again at 1.
        assert_eq!(next_tag(&[0x11, 0x20]), 1);
        // The largest is 0xff: the lowest free value.
        assert_eq!(next_tag(&[1, 2, 0xff]), 3);
        let full: Vec<u8> = (1..=0xff).collect();
        assert_eq!(next_tag(&full), 0xff);
    }

    #[test]
    fn separate_worlds_keep_independent_filter_caches() {
        let first = FilterState::default();
        first.owners.borrow_mut().insert(1, 2);
        first.ids.set(Some(FilterIds {
            alpha: 1, threshold: 2, tag: 3, type_id: 4,
            name: 5, filters: 6, vars: 7, ref_name: 8, inline_ref: 9,
        }));
        first.filter_class.set(Some(4));
        first.filter_lists.borrow_mut().insert(10, 2);
        first.non_filter_lists.borrow_mut().insert(11);

        let second = FilterState::default();

        assert_eq!(first.owner_of(1), Some(2));
        assert!(second.owners.borrow().is_empty());
        assert!(second.ids.get().is_none());
        assert!(second.filter_class.get().is_none());
        assert!(second.filter_lists.borrow().is_empty());
        assert!(second.non_filter_lists.borrow().is_empty());
    }

    #[test]
    fn deleted_ids_drop_cache_entries_without_changing_live_proxies() {
        let state = FilterState::default();
        let other = FilterState::default();
        state.owners.borrow_mut().extend([(10, 1), (20, 2)]);
        state.detached.borrow_mut().extend([10, 20]);
        state.filter_lists.borrow_mut().extend([(30, 1), (40, 2)]);
        state.non_filter_lists.borrow_mut().extend([30, 40]);

        state.forget_object(10);
        state.forget_list(30);
        other.forget_object(20);

        assert!(!state.owners.borrow().contains_key(&10));
        assert!(state.owners.borrow().contains_key(&20));
        assert!(!state.detached.borrow().contains(&10));
        assert!(state.detached.borrow().contains(&20));
        assert!(!state.filter_lists.borrow().contains_key(&30));
        assert!(state.filter_lists.borrow().contains_key(&40));
        assert!(!state.non_filter_lists.borrow().contains(&30));
        assert!(state.non_filter_lists.borrow().contains(&40));

        for id in 100..10_100 {
            state.non_filter_lists.borrow_mut().insert(id);
            state.detached.borrow_mut().insert(id);
            state.forget_list(id);
            state.forget_object(id);
        }
        assert_eq!(state.non_filter_lists.borrow().len(), 1);
        assert_eq!(state.detached.borrow().len(), 1);
    }

    #[test]
    fn bloom_alpha_shares_the_threshold_colour() {
        // Alpha given: it replaces the colour's top byte.
        assert_eq!(bloom_colour("#ff8000", Some(Val::num(7.0))), ("#ff800007".to_owned(), 7));
        // No alpha: the colour's own, 255 when it names none (printed without).
        assert_eq!(bloom_colour("#ff8000", None), ("#ff8000".to_owned(), 255));
        assert_eq!(bloom_colour("#00ff0010", None), ("#00ff0010".to_owned(), 0x10));
        // The default threshold is transparent black.
        assert_eq!(bloom_colour("#00000000", None), ("#00000000".to_owned(), 0));
    }
}
