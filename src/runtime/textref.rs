//! BYOND text refs: `ref(x)` / `"\ref[x]"` and their inverse, `locate(text)` and
//! the `hsrc` of a Topic href.
//!
//! The engine prints a ref as `[0x` + the lowercase hex of `type << 24 | id` + `]`
//! (the FText value printer behind opcode 0x148 and `\ref`). The OR is done in 32
//! bits, so an id of 0x1000000 or more spills into the type byte; the engine has
//! a wider `[0x<type><8 hex digits>]` form only in its client-side id printer, never
//! for `ref()`. Ordinary datums, lists and alists can reuse a retired public
//! spelling at allocation. VM handles beyond 24 bits also borrow a text slot.
//!
//! Reading one back (DDEngine::LocateTextRef and the value form used by `locate()`):
//! text starting `[0x` whose hex number (read as a C `long`, so it saturates at
//! 0x7fffffff) is followed by `]` names `(type, id)` directly. The value is returned
//! only when it is live (the engine's TestRef per type id); otherwise the result is
//! null, with no tag lookup. Anything after that `]` is ignored. Any other text
//! starting `[` drops its leading `[`s and looks up the tag up to the first `]`
//! (no `]`: null). Text not starting `[` is a tag for `locate()`, and null for the
//! Topic form (which requires a `]`). tests/probes_diff/locateref.

use super::state::*;
use std::collections::HashMap;
use std::cell::{OnceCell, RefCell};

mod short;
use short::ShortSlots;

const MAX_TEXT_SLOT: u32 = 0x00ff_ffff;

/// Datum ids lent to values that rustyond keeps outside the object table
/// (`/icon`s): the engine gives them a /datum id (0x21), and both kinds have to
/// share one id space so a ref names exactly one of them.
pub(crate) struct LentIds {
    by_icon: RefCell<HashMap<u32, u32>>,
    by_slot: RefCell<HashMap<u32, u32>>,
    slots: [OnceCell<Box<RefCell<TextSlots>>>; 256],
    short: [RefCell<ShortSlots>; 3],
    // Preserve already published coordinate turf references across XY growth.
    turf_layout: OnceCell<RefCell<TurfTextLayout>>,
}

impl Default for LentIds {
    fn default() -> Self {
        Self { by_icon: Default::default(), by_slot: Default::default(),
            slots: std::array::from_fn(|_| OnceCell::new()), short: Default::default(), turf_layout: OnceCell::new() }
    }
}

impl LentIds {
    fn short(&self, kind: u8) -> Option<&RefCell<ShortSlots>> {
        match kind {
            0x0f => Some(&self.short[0]),
            0x55 => Some(&self.short[1]),
            0x21 => Some(&self.short[2]),
            _ => None,
        }
    }

    pub(crate) fn new_reference(&self, kind: u8, handle: u32) -> bool {
        self.short(kind).is_some_and(|rows| rows.borrow_mut().bind(handle))
    }

    pub(crate) fn release_reference(&self, kind: u8, handle: u32) {
        if let Some(rows) = self.short(kind) { rows.borrow_mut().release(handle); }
    }

    pub(crate) fn memory_stats(&self) -> serde_json::Value {
        let mut public = 0;
        let mut mapped = 0;
        let mut free = 0;
        let mut bytes = (self.by_icon.borrow().capacity() + self.by_slot.borrow().capacity())
            * size_of::<(u32, u32)>();
        for table in self.slots.iter().filter_map(OnceCell::get) {
            let table = table.borrow();
            mapped += table.by_handle.len();
            bytes += size_of::<TextSlots>()
                + (table.by_handle.capacity() + table.by_slot.capacity()) * size_of::<(u32, u32)>();
        }
        for table in &self.short {
            let (live, remapped, vacant, storage) = table.borrow().stats();
            public += live;
            mapped += remapped;
            free += vacant;
            bytes += storage;
        }
        serde_json::json!({"live_short_slots": public, "mapped_handles": mapped, "free_spellings": free,
            "icon_handles": self.by_icon.borrow().len(), "capacity_bytes_estimate": bytes})
    }

    pub(crate) fn assert_idle(&self) {
        drop(self.by_slot.borrow_mut());
        drop(self.by_icon.borrow_mut());
        for table in self.slots.iter().filter_map(OnceCell::get) { drop(table.borrow_mut()); }
        for table in &self.short { drop(table.borrow_mut()); }
        if let Some(layout) = self.turf_layout.get() { drop(layout.borrow_mut()); }
    }
}

type Extent = [u32; 3];

struct TurfSlab {
    origin: Extent,
    size: Extent,
    first: u32,
}

/// Append disjoint boxes to the DM reference space. The initial box preserves
/// every legacy flat ID. Slots keep their coordinates even across shrink/regrow.
/// Wire IDs still use the current grid stride.
#[derive(Default)]
struct TurfTextLayout {
    high: Extent,
    next: u32,
    slabs: Vec<TurfSlab>,
}

impl TurfTextLayout {
    fn extend(&mut self, extent: Extent) {
        for axis in 0..3 {
            if extent[axis] <= self.high[axis] { continue; }
            let mut origin = [0; 3];
            origin[axis] = self.high[axis];
            self.high[axis] = extent[axis];
            let mut size = self.high;
            size[axis] -= origin[axis];
            let count = size.iter().product::<u32>();
            if count > 0 {
                self.slabs.push(TurfSlab { origin, size, first: self.next });
                self.next += count;
            }
        }
    }

    fn slot(&self, coord: Extent) -> Option<u32> {
        self.slabs.iter().find_map(|slab| {
            if !(0..3).all(|i| (slab.origin[i]..slab.origin[i] + slab.size[i]).contains(&coord[i])) {
                return None;
            }
            let [x, y, z] = std::array::from_fn(|i| coord[i] - slab.origin[i]);
            let slot = slab.first + (z * slab.size[1] + y) * slab.size[0] + x;
            (slot <= MAX_TEXT_SLOT).then_some(slot)
        })
    }

    fn coord(&self, slot: u32) -> Option<Extent> {
        if slot >= self.next { return None; }
        let slab = &self.slabs[self.slabs.partition_point(|s| s.first <= slot) - 1];
        let n = slot - slab.first;
        let [w, h, _] = slab.size;
        Some([slab.origin[0] + n % w, slab.origin[1] + n / w % h, slab.origin[2] + n / w / h])
    }
}

/// Long-lived Rust handles keep their full identity, including after deletion.
/// Only the type-specific number printed in DM text may be recycled.
#[derive(Default)]
struct TextSlots {
    by_handle: HashMap<u32, u32>,
    by_slot: HashMap<u32, u32>,
    next: u32,
    prune_at: usize,
    exhausted: bool,
}

impl TextSlots {
    fn handle(&self, slot: u32) -> u32 {
        self.by_slot.get(&slot).copied().unwrap_or(slot)
    }

    fn assign(&mut self, handle: u32, max_slot: u32, live: impl Fn(u32) -> bool) -> Option<u32> {
        debug_assert!(handle > max_slot);
        if let Some(&slot) = self.by_handle.get(&handle) {
            return Some(slot);
        }
        // Drop bindings to old targets in amortized batches. Without this a
        // long round that formats short-lived lists would fill both maps.
        if self.by_slot.len() >= self.prune_at {
            let mut first_free: Option<u32> = None;
            self.by_slot.retain(|slot, old| {
                if live(*old) { return true; }
                self.by_handle.remove(old);
                first_free = Some(first_free.map_or(*slot, |first| first.min(*slot)));
                false
            });
            if let Some(slot) = first_free { self.next = slot; }
            self.prune_at = self.by_slot.len().saturating_mul(2).max(64);
        }
        let start = self.next;
        loop {
            let slot = self.next;
            self.next = if slot == max_slot { 0 } else { slot + 1 };
            let previous = self.handle(slot);
            if !live(previous) {
                self.by_handle.remove(&previous);
                self.by_slot.insert(slot, handle);
                self.by_handle.insert(handle, slot);
                self.exhausted = false;
                return Some(slot);
            }
            if self.next == start { return None; }
        }
    }
}

/// The `(type id, id)` of text that starts with a well-formed hex ref, and the
/// text after its `]`. None when the text is not of that form.
pub(crate) fn parse_text_ref(text: &str) -> Option<(u8, u32, &str)> {
    let hex = text.strip_prefix("[0x")?;
    let digits = hex.bytes().take_while(u8::is_ascii_hexdigit).count();
    if digits == 0 || hex.as_bytes().get(digits) != Some(&b']') {
        return None;
    }
    // strtol into a 32-bit long: an out-of-range number reads as LONG_MAX.
    let significant = hex[..digits].trim_start_matches('0');
    let value = if significant.len() > 8 {
        0x7fff_ffff
    } else {
        u64::from_str_radix(significant, 16).unwrap_or(0).min(0x7fff_ffff) as u32
    };
    Some(((value >> 24) as u8, value & MAX_TEXT_SLOT, &hex[digits + 1..]))
}

impl Vm<'_> {
    pub(crate) fn preserve_turf_refs(&self, width: u16, height: u16) -> bool {
        let Some(tiles) = &self.world.tiles else { return false };
        let (w, h, d) = tiles.dims();
        let layout = self.world.lent_ids.turf_layout.get_or_init(Default::default);
        let mut layout = layout.borrow_mut();
        layout.extend([w.into(), h.into(), d.into()]);
        layout.extend([width.into(), height.into(), d.into()]);
        true
    }
    /// The engine type id of an object instance: turf 0x01, obj 0x02, mob 0x03,
    /// area 0x04, client 0x05, image family 0x0d, anything else a /datum (0x21).
    pub(crate) fn instance_type_id(&self, id: u32) -> u8 {
        let heap = self.heap();
        heap.class_of(id).map_or(0x21, |class| heap.instance_text_kind(class))
    }

    /// The type id `ref()` prints for a value. TG's `GET_TYPEID()` reads it
    /// (`IS_NORMAL_LIST` tells a 0x0f list from a 0x55 alist; `isfilter()`
    /// compares a filter's 0x53).
    pub(crate) fn ref_type_id(&self, v: Val) -> u8 {
        if self.is_filter(v) {
            return 0x53;
        }
        match v.tag {
            0x29 => self.instance_type_id(v.data),
            0x28 if self.lists().is_alist(v.data) => 0x55,
            0x28 => 0x0f,
            super::icons::PIXELS => 0x21,
            tag => tag,
        }
    }

    pub(crate) fn ref_text(&self, v: Val) -> String {
        if v.tag == 0x29 && crate::engine::tiles::is_tile(v.data) {
            let grid = self.world.grid.borrow();
            if let Some((x,y,z)) = grid.positions.coords(v.data) {
                let (w,h,d) = grid.dimensions;
                let cell = if let Some(layout) = self.world.lent_ids.turf_layout.get() {
                    let mut layout = layout.borrow_mut();
                    layout.extend([w as u32, h as u32, d as u32]);
                    let Some(slot) = layout.slot([(x-1) as u32, (y-1) as u32, (z-1) as u32]) else { return "[0x0]".into() };
                    slot
                } else {
                    ((z-1) as u32 * h as u32 + (y-1) as u32) * w as u32 + (x-1) as u32
                };
                return format!("[0x{:x}]", (1 << 24) | cell);
            }
        }
        if v.tag == super::appearance::APPEARANCE {
            self.exec.appearance_ref_used.set(true);
        }
        let id = if v.tag == super::icons::PIXELS { self.lent_icon_id(v.data) } else { v.data };
        let kind = self.ref_type_id(v);
        let lent = &self.world.lent_ids;
        let table = &lent.slots[kind as usize];
        let slot = if matches!(v.tag, 0x0c | 0x28 | 0x29 | super::icons::PIXELS) && v != WORLD_CONTENTS {
            if !self.text_handle_live(kind, id) { return "[0x0]".into(); }
            if matches!(v.tag, 0x28 | 0x29) { self.world.ref_counts.borrow_mut().observe_text_target(v); }
            if let Some(rows) = lent.short(kind) {
                let mut rows = rows.borrow_mut();
                let Some(slot) = rows.expose_handle(id) else { return "[0x0]".into() };
                slot
            } else if id <= MAX_TEXT_SLOT {
                if table.get().is_some_and(|s| s.borrow().handle(id) != id) { return "[0x0]".into(); }
                id
            } else {
                let mut slots = table.get_or_init(Default::default).borrow_mut();
                let Some(slot) = slots.assign(id, MAX_TEXT_SLOT, |prior| self.text_handle_live(kind, prior)) else {
                    if !slots.exhausted {
                        eprintln!("[rustyond] exhausted 24-bit text references of type 0x{kind:02x}");
                        slots.exhausted = true;
                    }
                    return "[0x0]".into();
                };
                slot
            }
        } else {
            // Numeric values and engine sentinel values use their raw bits.
            id
        };
        format!("[0x{:x}]", (u32::from(kind) << 24) | slot)
    }

    // A live special view owns its number even when locate(ref(view)) is
    // deliberately null. Icons occupy reserved holes in the datum arena.
    fn text_handle_live(&self, kind: u8, id: u32) -> bool {
        match kind {
            0x0c => self.icon_store.resource(id).is_some(),
            0x0f | 0x55 => self.lists().is_live(id) && self.lists().is_alist(id) == (kind == 0x55),
            0x21 if self.world.lent_ids.by_slot.borrow().contains_key(&id) => true,
            _ => self.heap().exists(id) && self.ref_type_id(Val::object(id)) == kind,
        }
    }

    /// The datum id an icon's ref uses, lent from the object table on first use.
    fn lent_icon_id(&self, icon: u32) -> u32 {
        let lent = &self.world.lent_ids;
        if let Some(&slot) = lent.by_icon.borrow().get(&icon) {
            return slot;
        }
        let slot = self.heap().alloc(DELETED_CLASS, &[]);
        lent.new_reference(0x21, slot);
        lent.by_icon.borrow_mut().insert(icon, slot);
        lent.by_slot.borrow_mut().insert(slot, icon);
        slot
    }

    /// The live value a `(type id, id)` pair names, or null (TestRef per type).
    pub(crate) fn ref_target(&self, type_id: u8, spelling: u32) -> Val {
        let lent = &self.world.lent_ids;
        if let Some(rows) = lent.short(type_id) {
            let Some(handle) = rows.borrow().handle(spelling) else { return Val::null() };
            let value = self.lookup_handle(type_id, handle);
            if value.tag != 0 {
                rows.borrow_mut().expose(spelling);
                if matches!(value.tag, 0x28 | 0x29) {
                    self.world.ref_counts.borrow_mut().observe_text_target(value);
                }
            }
            return value;
        }
        let id = lent.slots[type_id as usize].get().map_or(spelling, |s| s.borrow().handle(spelling));
        self.lookup_handle(type_id, id)
    }

    fn lookup_handle(&self, type_id: u8, id: u32) -> Val {
        let live = match type_id {
            0x06 => (id as usize) < self.strings.len() + self.world.dyn_strings.borrow().len(),
            0x0e => id == 0,
            0x08..=0x0b | 0x20 => self.class_paths.get(id as usize)
                .is_some_and(|path| class_type_tag(path) == type_id),
            0x26 => (id as usize) < self.procs.len(),
            0x2a => true,
            0x0f | 0x55 => self.lists().is_live(id) && !matches!(self.world.vars_proxies.borrow().get(&id), Some(VarProxy::Obj(_))) && self.lists().is_alist(id) == (type_id == 0x55),
            0x0c => {
                // Resource values: `locate("[0xcXXXXXX]")` is how
                // /datum/asset/json/icon_ref_map discovers every compiled DMI.
                // Without this case the map is empty and TGUI DmIcon falls back.
                if self.icon_store.resource(id).is_some() {
                    return Val { tag: 0x0c, data: id };
                }
                return Val::null();
            }
            super::appearance::APPEARANCE => {
                self.exec.appearance_ref_used.set(true);
                self.appearances.borrow().entries.get(id as usize).is_some()
            }
            0x01 if self.world.tiles.is_some() => {
                if let Some(layout) = self.world.lent_ids.turf_layout.get() {
                    let (w, h, d) = self.world.grid.borrow().dimensions;
                    let mut layout = layout.borrow_mut();
                    layout.extend([w.max(0) as u32, h.max(0) as u32, d.max(0) as u32]);
                    return layout.coord(id)
                        .and_then(|[x,y,z]| self.turf_at(x as i32 + 1, y as i32 + 1, z as i32 + 1))
                        .map_or_else(Val::null, Val::object);
                }
                return self.turf_by_cell(id).map_or_else(Val::null, Val::object);
            }
            0x01..=0x05 | 0x0d | 0x21 | 0x53 => {
                if type_id == 0x21 && let Some(&icon) = self.world.lent_ids.by_slot.borrow().get(&id) {
                    return Val { tag: super::icons::PIXELS, data: icon };
                }
                let alive = self.heap().exists(id);
                return if alive && self.ref_type_id(Val::object(id)) == type_id {
                    Val::object(id)
                } else {
                    Val::null()
                };
            }
            _ => false,
        };
        match type_id {
            _ if !live => Val::null(),
            0x0f | 0x55 => Val { tag: 0x28, data: id },
            0x0e => WORLD,
            tag => Val { tag, data: id },
        }
    }

    /// `locate(text)` (`bare_tag`) or a Topic href's ref (not `bare_tag`): the value,
    /// and the text after the ref's `]` when the hex form named it.
    pub(crate) fn locate_text_ref<'t>(&self, text: &'t str, bare_tag: bool) -> (Val, Option<&'t str>) {
        if let Some((type_id, id, rest)) = parse_text_ref(text) {
            return (self.ref_target(type_id, id), Some(rest));
        }
        let tag = match text.strip_prefix('[') {
            Some(inner) => match inner.trim_start_matches('[').split_once(']') {
                Some((tag, _)) => tag,
                None => return (Val::null(), None),
            },
            None if bare_tag => text,
            None => return (Val::null(), None),
        };
        (self.locate_by_tag(tag), None)
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_text_ref, TextSlots};

    #[test]
    fn tiled_text_refs_preserve_existing_levels_and_later_strips() {
        let mut layout = super::TurfTextLayout::default();
        layout.extend([3, 4, 2]);
        layout.extend([6, 8, 2]);
        assert_eq!(layout.coord(17), Some([2, 1, 1]));
        let east = layout.slot([5, 3, 1]).unwrap();
        let north = layout.slot([2, 7, 0]).unwrap();
        layout.extend([3, 4, 1]);
        layout.extend([6, 8, 3]);
        assert_eq!(layout.coord(east), Some([5, 3, 1]));
        assert_eq!(layout.coord(north), Some([2, 7, 0]));
        for slot in 0..144 {
            assert_eq!(layout.slot(layout.coord(slot).unwrap()), Some(slot));
        }
        assert_eq!(layout.coord(144), None);
    }

    #[test]
    fn weak_slots_preserve_live_ids_and_reuse_only_dead_identities() {
        use std::collections::HashSet;
        let mut slots = TextSlots::default();
        let mut live: HashSet<u32> = [0, 2, 3, 4, 5].into_iter().collect();
        assert_eq!(slots.assign(4, 3, |id| live.contains(&id)), Some(1));
        assert_eq!(slots.handle(0), 0);
        assert_eq!(slots.handle(1), 4);
        assert_eq!(slots.assign(4, 3, |id| live.contains(&id)), Some(1));
        assert_eq!(slots.assign(5, 3, |id| live.contains(&id)), None);
        live.remove(&4);
        assert!(!live.contains(&slots.handle(1)));
        assert_eq!(slots.assign(5, 3, |id| live.contains(&id)), Some(1));
        assert_eq!(slots.handle(1), 5);
        assert!(!slots.by_handle.contains_key(&4));
        assert!(!live.contains(&4));
    }

    #[test]
    fn exposed_spelling_rebinds_at_allocation_and_accepts_a_second_retirement() {
        let refs = super::LentIds::default();
        let table = refs.short(0x0f).unwrap();
        assert!(!refs.new_reference(0x0f, 42));
        table.borrow_mut().expose(42);
        refs.release_reference(0x0f, 42);
        assert!(!refs.new_reference(0x55, 90)); // independent /alist space
        assert!(refs.new_reference(0x0f, 91));
        assert_eq!(table.borrow().handle(42), Some(91));
        assert_eq!(table.borrow().spelling(91), Some(42));
        refs.release_reference(0x0f, 91);
        refs.release_reference(0x0f, 91); // one release per occupant
        assert!(refs.new_reference(0x0f, 92));
        assert!(!refs.new_reference(0x0f, 93));
        assert_eq!(table.borrow().handle(42), Some(92));
        assert!(table.borrow().spelling(91).is_none());
    }

    #[test]
    fn bindings_for_transient_overflow_handles_are_pruned() {
        let mut slots = TextSlots::default();
        for handle in 0x100_0000..0x100_2000 {
            let slot = slots.assign(handle, super::MAX_TEXT_SLOT, |id| id == handle || id == 0).unwrap();
            assert!(slot > 0 && slot <= super::MAX_TEXT_SLOT);
            assert_eq!(slots.handle(slot), handle);
            assert!(slots.by_slot.len() <= 64);
            assert_eq!(slots.by_slot.len(), slots.by_handle.len());
        }
    }

    #[test]
    fn hex_refs_parse_up_to_the_first_bracket() {
        assert_eq!(parse_text_ref("[0x2100002a]"), Some((0x21, 0x2a, "")));
        assert_eq!(parse_text_ref("[0xe000000]cmd"), Some((0x0e, 0, "cmd")));
        assert_eq!(parse_text_ref("[0x0]"), Some((0, 0, "")));
        // Not hex refs: these fall to the tag lookup.
        assert_eq!(parse_text_ref("[0x]"), None);
        assert_eq!(parse_text_ref("[0xzz]"), None);
        assert_eq!(parse_text_ref("[0X21000001]"), None);
        assert_eq!(parse_text_ref("[0x21000001"), None);
        assert_eq!(parse_text_ref("0x21000001]"), None);
    }

    #[test]
    fn out_of_range_refs_saturate_like_strtol() {
        // A number past 0x7fffffff reads as LONG_MAX: type 0x7f, never live.
        assert_eq!(parse_text_ref("[0x80000000]"), Some((0x7f, 0xff_ffff, "")));
        assert_eq!(parse_text_ref("[0x2101000000]"), Some((0x7f, 0xff_ffff, "")));
        assert_eq!(parse_text_ref("[0x00000000000000000021000001]"), Some((0x21, 1, "")));
    }

    #[test]
    fn dynamic_resource_text_refs_round_trip_without_corrupting_type_byte() {
        crate::runtime::with_test_vm(|vm| {
            let dyn_file = vm.icon_store.cache_file_resource("probe.txt".into(), b"hi".to_vec());
            assert_eq!(dyn_file.tag, 0x0c);
            assert!(dyn_file.data > super::MAX_TEXT_SLOT);
            let formatted = vm.ref_text(dyn_file);
            let (kind, slot, rest) = parse_text_ref(&formatted).expect("valid 0x0c hex ref");
            assert_eq!(kind, 0x0c);
            assert!(slot <= super::MAX_TEXT_SLOT);
            assert_eq!(rest, "");
            assert_eq!(vm.ref_target(kind, slot), dyn_file);
        });
    }
}
