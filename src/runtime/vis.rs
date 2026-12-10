//! `vis_contents`, `vis_locs` and `vis_flags`: BYOND's visual-contents special lists.
//!
//! Behaviour (checked against dd.exe in `tests/probes_diff/viscontents`):
//! - turfs, objs, mobs and images have a `vis_contents` list; turfs, objs and mobs have
//!   `vis_locs`, its inverse. Both read as one special `/list` per atom, created empty.
//! - an entry is a turf, obj, mob or image; anything else (numbers, text, datums, type
//!   paths, areas) is silently skipped. An atom is in a `vis_contents` at most once, never
//!   in its own, and never in one it already reaches through visual contents (a cycle),
//!   except that a turf entry skips that check.
//! - `vis_locs` is kept sorted the way BYOND keeps it (by atom type, then id), not in
//!   insertion order. `B.vis_locs += A` is `A.vis_contents += B`.
//! - `+=`, `-=`, `|=`, `&=`, `^=` (toggles each entry), `Add`, `Remove`, `Insert`, `Cut`,
//!   `Splice` and `len` shrinking change both sides; `L[i] = x` is "cannot write to
//!   indexed value in this type of list" and growing `len` is "list index out of bounds".
//!   `Swap` reorders a `vis_contents`; on a `vis_locs` it is "swap not allowed for this
//!   list". Assigning replaces the contents (a non-list clears it). A class default
//!   such as `vis_contents = list(/obj/x)` can only hold constants, none of them atoms,
//!   so it always reads as an empty list.
//! - deleting an atom drops it from every `vis_contents` and `vis_locs`.
//! - `vis_flags` is an unsigned 16-bit number: truncated, clamped to 0..65535.
//!
//! The lists live in ordinary list storage (so reads, `in`, `Find`, `Copy` and iteration
//! need nothing special) and are registered here; every mutation goes through this
//! module. Holders whose `vis_contents` changed are queued for the network layer.

use std::collections::{HashMap, HashSet};

use super::state::*;
use super::refcount::counted;

#[derive(Copy, Clone)]
struct VisIds {
    contents: u32,
    locs: u32,
    flags: u32,
}

/// Which side of the relation a registered list shows.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum VisSide {
    Contents,
    Locs,
}

#[derive(Default)]
pub(crate) struct VisIndex {
    ids: Option<VisIds>,
    /// holder object -> its `vis_contents` list id (items in insertion order).
    contents: HashMap<u32, u32>,
    /// atom -> its `vis_locs` list id (holders in BYOND's sorted order).
    locs: HashMap<u32, u32>,
    /// list id -> (owner, side).
    views: HashMap<u32, (u32, VisSide)>,
    /// Detached view handles read as null. Storage remains until external
    /// owners release their references and the list passes its own guard.
    pub(super) expired: HashSet<u32>,
    /// Holders whose `vis_contents` changed since the network layer last looked.
    dirty: HashSet<u32>,
}

impl VisIndex {
    pub(crate) fn owners(&self) -> impl Iterator<Item = u32> + '_ {
        self.views.values().map(|&(owner, _)| owner)
    }

    pub(crate) fn view(&self, list: u32) -> Option<(u32, VisSide)> {
        self.views.get(&list).copied()
    }

    /// True when `list` is some atom's `vis_locs` (entries there are not references).
    pub(crate) fn is_locs_view(&self, list: u32) -> bool {
        matches!(self.views.get(&list), Some((_, VisSide::Locs)))
    }

    /// The `vis_contents` list id of `holder`, if it was ever created.
    pub(crate) fn contents_list(&self, holder: u32) -> Option<u32> {
        self.contents.get(&holder).copied()
    }

    pub(crate) fn locs_list(&self, atom: u32) -> Option<u32> {
        self.locs.get(&atom).copied()
    }

    pub(crate) fn has_any_in(&self, rect: crate::engine::level::Rect) -> bool {
        if self.contents.is_empty() && self.locs.is_empty() {
            return false;
        }
        let area = usize::from(rect.w) * usize::from(rect.h);
        if self.contents.len() + self.locs.len() < area {
            self.contents.keys().any(|&id| rect.contains(id))
                || self.locs.keys().any(|&id| rect.contains(id))
        } else {
            rect.ids().any(|id| self.contents.contains_key(&id) || self.locs.contains_key(&id))
        }
    }

    pub(crate) fn ids_in(&self, rect: crate::engine::level::Rect) -> Vec<u32> {
        if self.contents.is_empty() && self.locs.is_empty() {
            return Vec::new();
        }
        let area = usize::from(rect.w) * usize::from(rect.h);
        let mut ids = Vec::new();
        if self.contents.len() + self.locs.len() < area {
            for &id in self.contents.keys() {
                if rect.contains(id) {
                    ids.push(id);
                }
            }
            for &id in self.locs.keys() {
                if rect.contains(id) && !self.contents.contains_key(&id) {
                    ids.push(id);
                }
            }
        } else {
            for id in rect.ids() {
                if self.contents.contains_key(&id) || self.locs.contains_key(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// Holders whose `vis_contents` changed since the last call, in id order.
    pub(crate) fn take_dirty(&mut self) -> Vec<u32> {
        let mut out: Vec<u32> = self.dirty.drain().collect();
        out.sort_unstable();
        out
    }
}

/// What `Vm::vis_assign` did with an assignment.
pub(crate) enum VisWrite {
    /// Not a vis var: assign as usual.
    Pass,
    /// Handled.
    Done,
    /// Store this value instead (the normalized `vis_flags`).
    Store(Val),
}

/// What an object is, for visual contents.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum VisKind {
    Turf,
    Movable,
    Image,
}

impl Vm<'_> {
    fn vis_ids(&self) -> VisIds {
        if let Some(ids) = self.world.contents.borrow().vis.ids {
            return ids;
        }
        let ids = VisIds {
            contents: self.alloc_name("vis_contents"),
            locs: self.alloc_name("vis_locs"),
            flags: self.alloc_name("vis_flags"),
        };
        self.world.contents.borrow_mut().vis.ids = Some(ids);
        ids
    }

    fn vis_kind(&self, id: u32) -> Option<VisKind> {
        let class = self.heap().class_of(id)?;
        match self.world.class_tags.get(class as usize).copied().unwrap_or(0) {
            0x0A => Some(VisKind::Turf),
            0x08 | 0x09 => Some(VisKind::Movable),
            _ if self.is_image_class(class) => Some(VisKind::Image),
            _ => None,
        }
    }

    /// The registered list for one side of `owner`, created empty on first use.
    fn vis_list(&self, owner: u32, side: VisSide) -> u32 {
        let existing = {
            let contents = self.world.contents.borrow();
            match side {
                VisSide::Contents => contents.vis.contents.get(&owner).copied(),
                VisSide::Locs => contents.vis.locs.get(&owner).copied(),
            }
        };
        if let Some(list) = existing {
            return list;
        }
        let list = self.lists().create(Vec::new(), false);
        // The special list itself is held by the atom's vis_contents/vis_locs
        // slot in DD, even before the field is first read. Count that owner
        // reference so zero-collapse cannot destroy a native-only vis list.
        counted::track_add(&self.world.ref_counts, Val { tag: 0x28, data: list });
        let mut contents = self.world.contents.borrow_mut();
        match side {
            VisSide::Contents => contents.vis.contents.insert(owner, list),
            VisSide::Locs => contents.vis.locs.insert(owner, list),
        };
        contents.vis.views.insert(list, (owner, side));
        super::refcount::RefCounts::guard_dirty(&self.world.ref_counts, true, owner);
        list
    }

    fn vis_items(&self, list: u32) -> Vec<Val> {
        self.lists().positional_items(list)
    }

    /// Does `from` reach `target` through visual contents?
    fn vis_reaches(&self, from: u32, target: u32) -> bool {
        let mut seen = HashSet::new();
        let mut work = vec![from];
        while let Some(id) = work.pop() {
            if id == target {
                return true;
            }
            if !seen.insert(id) {
                continue;
            }
            let Some(list) = self.world.contents.borrow().vis.contents_list(id) else { continue };
            work.extend(self.vis_items(list).into_iter().filter(|v| v.tag == 0x29).map(|v| v.data));
        }
        false
    }

    fn vis_mark(&self, holder: u32) {
        if let Some(tiles) = &self.world.tiles { tiles.band_watch.write(holder); }
        self.world.contents.borrow_mut().vis.dirty.insert(holder);
    }

    /// Records `holder` in `item`'s `vis_locs`, keeping BYOND's sorted order.
    fn vis_link_back(&self, item: u32, holder: u32) {
        if self.vis_kind(item) == Some(VisKind::Image) {
            // Images have no vis_locs var; nothing reads the back side.
            return;
        }
        if let Some(tiles) = &self.world.tiles { tiles.band_watch.write(item); }
        let list = self.vis_list(item, VisSide::Locs);
        self.lists().insert_vis_holder(list, Val::object(holder));
    }

    fn vis_unlink_back(&self, item: u32, holder: u32) {
        let Some(list) = self.world.contents.borrow().vis.locs.get(&item).copied() else { return };
        if let Some(tiles) = &self.world.tiles { tiles.band_watch.write(item); }
        self.lists().remove_vis_item(list, Val::object(holder));
    }

    /// Can `item` go into `holder`'s vis_contents now?
    fn vis_can_add(&self, holder: u32, item: Val) -> bool {
        if item.tag != 0x29 || item.data == holder {
            return false;
        }
        let (Some(_), Some(kind)) = (self.vis_kind(holder), self.vis_kind(item.data)) else {
            return false;
        };
        if kind != VisKind::Turf && self.vis_reaches(item.data, holder) {
            return false;
        }
        let list = self.vis_list(holder, VisSide::Contents);
        !self.vis_items(list).iter().any(|v| v.tag == 0x29 && v.data == item.data)
    }

    /// `holder.vis_contents += item` for one value, at `at` (None appends). Returns
    /// whether it was added.
    fn vis_add_at(&self, holder: u32, item: Val, at: Option<usize>) -> bool {
        if !self.vis_can_add(holder, item) {
            return false;
        }
        let list = self.vis_list(holder, VisSide::Contents);
        if self.lists().insert_vis_item(list, item, at) {
            counted::track_add_in(
                &self.world.ref_counts,
                super::refcount::Holder::List(list),
                item,
            );
        }
        self.vis_link_back(item.data, holder);
        self.vis_mark(holder);
        true
    }

    fn vis_remove(&self, holder: u32, item: Val) -> bool {
        if item.tag != 0x29 {
            return false;
        }
        let Some(list) = self.world.contents.borrow().vis.contents_list(holder) else { return false };
        let removed = self.lists().remove_vis_item(list, item);
        for _ in 0..removed {
            counted::track_remove(&self.world.ref_counts, item);
        }
        if removed != 0 {
            self.vis_unlink_back(item.data, holder);
            self.vis_mark(holder);
        }
        removed != 0
    }

    /// The values a right operand stands for: a list's items, or the value itself.
    fn vis_spread(&self, v: Val) -> Vec<Val> {
        if v.tag == 0x28 { self.lists().items(v.data) } else { vec![v] }
    }

    /// Add one value to one side of `owner`.
    fn vis_add_side(&self, owner: u32, side: VisSide, v: Val, at: Option<usize>) -> bool {
        match side {
            VisSide::Contents => self.vis_add_at(owner, v, at),
            VisSide::Locs => v.tag == 0x29 && self.vis_add_at(v.data, Val::object(owner), None),
        }
    }

    fn vis_remove_side(&self, owner: u32, side: VisSide, v: Val) -> bool {
        match side {
            VisSide::Contents => self.vis_remove(owner, v),
            VisSide::Locs => v.tag == 0x29 && self.vis_remove(v.data, Val::object(owner)),
        }
    }

    pub(super) fn vis_clear(&self, owner: u32, side: VisSide) {
        let list = self.vis_list(owner, side);
        for v in self.vis_items(list) {
            self.vis_remove_side(owner, side, v);
        }
    }

    /// The registered vis list `list` is, if any.
    pub(crate) fn vis_view(&self, list: Val) -> Option<(u32, VisSide)> {
        if list.tag != 0x28 {
            return None;
        }
        self.world.contents.borrow().vis.view(list.data)
    }

    /// `L += x` / `L |= x` on a vis list.
    pub(crate) fn vis_add_value(&self, list: Val, v: Val) -> bool {
        let Some((owner, side)) = self.vis_view(list) else { return false };
        for item in self.vis_spread(v) {
            self.vis_add_side(owner, side, item, None);
        }
        true
    }

    /// `L -= x` on a vis list.
    pub(crate) fn vis_sub_value(&self, list: Val, v: Val) -> bool {
        let Some((owner, side)) = self.vis_view(list) else { return false };
        for item in self.vis_spread(v) {
            self.vis_remove_side(owner, side, item);
        }
        true
    }

    /// `L &= x` on a vis list: keep only what x holds.
    pub(crate) fn vis_keep_value(&self, list: Val, v: Val) -> bool {
        let Some((owner, side)) = self.vis_view(list) else { return false };
        let keep = self.vis_spread(v);
        for item in self.vis_items(list.data) {
            if !keep.iter().any(|k| val_eq(k, &item)) {
                self.vis_remove_side(owner, side, item);
            }
        }
        true
    }

    /// `L ^= x` on a vis list: entries of x already there leave, the others join.
    pub(crate) fn vis_toggle_value(&self, list: Val, v: Val) -> bool {
        let Some((owner, side)) = self.vis_view(list) else { return false };
        let present = self.vis_items(list.data);
        let mut toggled: Vec<Val> = Vec::new();
        for item in self.vis_spread(v) {
            if toggled.iter().any(|t| val_eq(t, &item)) {
                continue;
            }
            toggled.push(item);
        }
        for item in &toggled {
            if present.iter().any(|p| val_eq(p, item)) {
                self.vis_remove_side(owner, side, *item);
            }
        }
        for item in toggled {
            if !present.iter().any(|p| val_eq(p, &item)) {
                self.vis_add_side(owner, side, item, None);
            }
        }
        true
    }

    /// Drops every visual-contents relation of an atom that is being deleted,
    /// returning the expired `vis_contents` / `vis_locs` view handles.
    pub(crate) fn vis_forget(&self, id: u32) -> smallvec::SmallVec<[Val; 2]> {
        let mut expired = smallvec::SmallVec::new();
        let (contents, locs) = {
            let index = self.world.contents.borrow();
            (index.vis.contents.get(&id).copied(), index.vis.locs.get(&id).copied())
        };
        if let Some(list) = contents {
            let items = self.vis_items(list);
            for item in &items {
                if item.tag == 0x29 {
                    self.vis_unlink_back(item.data, id);
                }
            }
            self.lists().cut(list, 0..items.len());
        }
        if let Some(list) = locs {
            for holder in self.vis_items(list) {
                if holder.tag == 0x29 {
                    self.vis_remove(holder.data, Val::object(id));
                }
            }
        }
        // A strong reference to the list does not keep the atom alive. DD
        // nulls every handle when the atom dies (gcowners T6 / visdeadnull).
        let mut index = self.world.contents.borrow_mut();
        for list in contents.into_iter().chain(locs) {
            index.vis.views.remove(&list);
            index.vis.expired.insert(list);
            self.lists().expire_empty_view(list);
            let view = Val { tag: 0x28, data: list };
            counted::track_remove(&self.world.ref_counts, view);
            expired.push(view);
        }
        if contents.is_some() || locs.is_some() {
            super::refcount::RefCounts::guard_dirty(&self.world.ref_counts, true, id);
        }
        index.vis.contents.remove(&id);
        index.vis.locs.remove(&id);
        // The wire still has to drop what it knew of this holder.
        if contents.is_some() {
            index.vis.dirty.insert(id);
        }
        expired
    }

    /// On a read of `vis_contents`, `vis_locs` or `vis_flags` of an atom: make sure the
    /// field holds its special list (or vis_flags its default 0). Returns true when `id`
    /// was one of those vars.
    pub(crate) fn ensure_vis_field(&self, f: &Frame, id: u32) -> bool {
        let ids = self.vis_ids();
        let side = if id == ids.contents {
            VisSide::Contents
        } else if id == ids.locs {
            VisSide::Locs
        } else if id == ids.flags {
            if let Some(owner) = field_target(f).map(|o| o as u32)
                && matches!(self.vis_kind(owner), Some(VisKind::Turf | VisKind::Movable))
            {
                let missing = f.heap().get(owner, id)
                    .is_none_or(|v| v.tag == 0);
                if missing {
                    f.heap().set(owner, id, Val::num(0.0));
                }
            }
            return true;
        } else {
            return false;
        };
        let Some(owner) = field_target(f).map(|o| o as u32) else { return true };
        match (self.vis_kind(owner), side) {
            (Some(VisKind::Turf | VisKind::Movable), _) | (Some(VisKind::Image), VisSide::Contents) => {}
            _ => return true,
        }
        let current = f.heap().get(owner, id);
        let registered = {
            let index = self.world.contents.borrow();
            match side {
                VisSide::Contents => index.vis.contents.get(&owner).copied(),
                VisSide::Locs => index.vis.locs.get(&owner).copied(),
            }
        };
        if let (Some(cur), Some(list)) = (current, registered)
            && cur.tag == 0x28
            && cur.data == list
        {
            return true;
        }
        let list = self.vis_list(owner, side);
        f.heap().set(owner, id, Val { tag: 0x28, data: list });
        // A class default such as `vis_contents = list(...)` fills the new list the
        // way an assignment would.
        if registered.is_none()
            && let Some(initial) = current.filter(|v| v.tag == 0x28 && v.data != list)
        {
            for item in self.vis_spread(initial) {
                self.vis_add_side(owner, side, item, None);
            }
        }
        true
    }

    /// Assignments that touch vis lists or `vis_flags`.
    pub(crate) fn vis_assign(&self, f: &Frame, var: &Var, value: Val) -> Result<VisWrite, String> {
        match *var {
            Var::CacheIndex => {
                if self.vis_view(f.cache.get()).is_some() {
                    return Err("cannot write to indexed value in this type of list".into());
                }
                Ok(VisWrite::Pass)
            }
            Var::Field(id) if id == f.world.len_id => {
                let list = f.cache.get();
                let Some((owner, side)) = self.vis_view(list) else { return Ok(VisWrite::Pass) };
                let items = self.vis_items(list.data);
                let len = value.as_f32();
                let len = if len.is_finite() && len > 0.0 { len as usize } else { 0 };
                if len > items.len() {
                    return Err("list index out of bounds".into());
                }
                for item in &items[len..] {
                    self.vis_remove_side(owner, side, *item);
                }
                Ok(VisWrite::Done)
            }
            Var::Field(id) => {
                // Every field write comes through here: settle the common case on the
                // id alone.
                let ids = self.vis_ids();
                if id != ids.flags && id != ids.contents && id != ids.locs {
                    return Ok(VisWrite::Pass);
                }
                let Some(owner) = field_target(f).map(|o| o as u32) else { return Ok(VisWrite::Pass) };
                let Some(kind) = self.vis_kind(owner) else { return Ok(VisWrite::Pass) };
                if id == ids.flags && kind != VisKind::Image {
                    let n = value.as_f32();
                    let n = if n.is_nan() { 0.0 } else { n.clamp(0.0, 65535.0).trunc() };
                    return Ok(VisWrite::Store(Val::num(n)));
                }
                let side = if id == ids.contents {
                    VisSide::Contents
                } else if id == ids.locs && kind != VisKind::Image {
                    VisSide::Locs
                } else {
                    return Ok(VisWrite::Pass);
                };
                // The source is copied first, so `A.vis_contents = A.vis_contents` keeps it.
                let source = if value.tag == 0x28 { self.lists().items(value.data) } else { Vec::new() };
                self.ensure_vis_field(f, id);
                self.vis_clear(owner, side);
                for item in source {
                    self.vis_add_side(owner, side, item, None);
                }
                Ok(VisWrite::Done)
            }
            _ => Ok(VisWrite::Pass),
        }
    }

    /// The list procs that change a vis list. `None` leaves the call to the ordinary list
    /// code (reads, and the reordering itself of a `vis_contents` Swap).
    pub(crate) fn vis_list_method(&self, name: &str, id: u32, argv: &[Val]) -> Result<Option<Val>, String> {
        let list = Val { tag: 0x28, data: id };
        let Some((owner, side)) = self.vis_view(list) else { return Ok(None) };
        let spread = |args: &[Val]| -> Vec<Val> { args.iter().flat_map(|a| self.vis_spread(*a)).collect() };
        match name {
            "Add" => {
                for item in spread(argv) {
                    self.vis_add_side(owner, side, item, None);
                }
                Ok(Some(Val::null()))
            }
            "Remove" | "RemoveAll" => {
                let mut removed = 0;
                for item in spread(argv) {
                    removed += usize::from(self.vis_remove_side(owner, side, item));
                }
                Ok(Some(if name == "Remove" {
                    Val::num(f32::from(u8::from(removed > 0)))
                } else {
                    Val::num(removed as f32)
                }))
            }
            "Cut" | "Splice" => {
                let items = self.vis_items(id);
                let start = argv.first().map(|v| v.as_f32()).unwrap_or(1.0);
                let end = argv.get(1).map(|v| v.as_f32()).unwrap_or(0.0);
                let (s0, e0) = if name == "Splice" && argv.len() >= 3 {
                    super::builtins::splice_range(start, end, items.len())
                } else {
                    super::builtins::list_range(start, end, items.len())?
                };
                for item in &items[s0..e0] {
                    self.vis_remove_side(owner, side, *item);
                }
                if name == "Splice" {
                    let mut at = s0;
                    for item in spread(argv.get(2..).unwrap_or(&[])) {
                        if self.vis_add_side(owner, side, item, Some(at)) {
                            at += 1;
                        }
                    }
                }
                Ok(Some(Val::null()))
            }
            "Swap" => match side {
                VisSide::Locs => Err("swap not allowed for this list".into()),
                VisSide::Contents => {
                    // The order is on the wire.
                    self.vis_mark(owner);
                    Ok(None)
                }
            },
            "Insert" => {
                if argv.len() < 2 {
                    return Err("not enough arguments".into());
                }
                let len = self.vis_items(id).len();
                let idx = argv.first().map(|v| v.as_f32()).unwrap_or(1.0) as i64;
                if idx > len as i64 + 1 {
                    return Err("list index out of bounds".into());
                }
                let mut at = if idx < 1 { len } else { idx as usize - 1 };
                for item in spread(argv.get(1..).unwrap_or(&[])) {
                    if self.vis_add_side(owner, side, item, Some(at)) {
                        at += 1;
                    }
                }
                Ok(Some(Val::num((at + 1) as f32)))
            }
            _ => Ok(None),
        }
    }

    /// Holders whose `vis_contents` changed since the last call (for the wire).
    pub(crate) fn take_vis_dirty(&self) -> Vec<u32> {
        self.world.contents.borrow_mut().vis.take_dirty()
    }

    /// Snapshot pending `vis_contents` dirty holders without draining them.
    pub(crate) fn peek_vis_dirty(&self) -> Vec<u32> {
        self.world.contents.borrow().vis.dirty.iter().copied().collect()
    }

    /// Every atom that has a non-empty vis_contents.
    pub(crate) fn vis_holders(&self) -> Vec<u32> {
        let index = self.world.contents.borrow();
        let lists = self.lists();
        let mut out: Vec<u32> = index.vis.contents.iter()
            .filter(|(_, list)| lists.has_positional_items(**list))
            .map(|(holder, _)| *holder)
            .collect();
        out.sort_unstable();
        out
    }

    /// The objects in `holder`'s vis_contents, in list order.
    pub(crate) fn vis_contents_of(&self, holder: u32) -> Vec<u32> {
        let Some(list) = self.world.contents.borrow().vis.contents_list(holder) else { return Vec::new() };
        self.vis_items(list).into_iter().filter(|v| v.tag == 0x29).map(|v| v.data).collect()
    }
}
