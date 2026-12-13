//! Object arena shared by a VM and its frames. The view borrows world handles;
//! its operations return values or copy entries into caller-owned storage.
use super::{DELETED_CLASS, Frame, Val, Vm, WorldState, class_default_value};
use crate::engine::probe;
use crate::engine::phase::PhaseCell;
use crate::engine::vars::{Bindings, FieldSlot, Member};
use crate::runtime::exec_ctx::ExecCtx;
use crate::runtime::refcount::{RefCounts, counted};
use crate::engine::tiles::{TileMap, is_tile};
use crate::runtime::DirSet;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

#[path = "heap/arena.rs"]
mod arena;
pub(crate) use arena::{ObjectArena, SparseIds};

impl ExecCtx {
    /// A write barrier can run while the arena is borrowed. Source attribution
    /// reads only the interpreter's existing debug stack.
    pub(crate) fn probe_site(&self) -> (usize, u32) {
        self.trace.try_borrow().ok().and_then(|stack| {
            stack.last().map(|frame| (frame.proc, frame.line))
        }).unwrap_or((self.current_proc(), 0))
    }
}

#[derive(Default)]
pub(crate) struct ObjectMemory {
    pub(crate) known_class_objects: usize,
    pub(crate) fields: usize,
    pub(crate) live_field_bytes: usize,
    pub(crate) dead_field_bytes: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct Heap<'a> {
    world: Option<&'a WorldState>,
    bindings: &'a Bindings,
    tiles: Option<&'a TileMap>,
    objects: &'a PhaseCell<ObjectArena>,
    defaults: &'a [Vec<(u32, Val)>],
    tags: &'a [u8],
    appearance: &'a DirSet,
    loc: u32,
    counts: &'a RefCell<RefCounts>,
    next_creation: &'a Cell<u32>,
}

impl WorldState {
    #[inline]
    pub(crate) fn heap(&self) -> Heap<'_> {
        Heap {
            world: Some(self),
            bindings: &self.bindings,
            tiles: self.tiles.as_deref(),
            objects: &self.objects,
            defaults: &self.class_defaults,
            tags: &self.class_tags,
            appearance: &self.dir_set,
            loc: self.loc_id_spatial,
            counts: &self.ref_counts,
            next_creation: &self.next_object_creation,
        }
    }
}

impl Vm<'_> {
    #[inline]
    pub(crate) fn heap(&self) -> Heap<'_> {
        self.world.heap()
    }
}

impl Frame {
    #[inline]
    pub(crate) fn heap(&self) -> Heap<'_> {
        self.world.heap()
    }
}

impl Heap<'_> {
    #[cfg(feature = "level-check")]
    #[inline]
    fn level_check(&self) -> Option<&crate::runtime::region_profile::Checker> {
        self.world?.region_profile.as_ref()?.checker.as_ref()
    }
    pub(crate) fn exists(&self, id: u32) -> bool {
        self.class_of(id).is_some()
    }

    #[inline(always)]
    pub(crate) fn class_of(&self, id: u32) -> Option<u32> {
        if is_tile(id) { return self.tiles?.class_of(id); }
        self.objects.borrow().get(id as usize).map(|s| s.class_id).filter(|&class| class != DELETED_CLASS)
    }

    /// Physical class, including the sentinel on reserved or deleted slots.
    #[inline]
    pub(crate) fn allocated_class(&self, id: u32) -> Option<u32> {
        if is_tile(id) {
            let tiles = self.tiles?;
            return tiles.class_of(id).or_else(|| tiles.erased_stamp(id).map(|_| DELETED_CLASS));
        }
        let arena = self.objects.borrow();
        ((id as usize) < arena.len()).then(|| arena.get(id as usize).map_or(DELETED_CLASS, |s| s.class_id))
    }

    pub(crate) fn kind_of(&self, id: u32) -> u8 {
        self.class_of(id).map_or(0, |class| {
            self.tags.get(class as usize).copied().unwrap_or(0x20)
        })
    }

    #[inline]
    fn is_atom_class(&self, class: u32) -> bool {
        class != DELETED_CLASS && matches!(self.tags.get(class as usize), Some(0x08..=0x0B))
    }

    pub(crate) fn live_atom_count(&self) -> usize {
        self.objects.borrow().live_atoms() + self.tiles.map_or(0, TileMap::live_tile_count)
    }

    pub(crate) fn created_seq(&self, id: u32) -> u32 {
        if is_tile(id) { return self.tiles.map_or(0, |tiles| tiles.created_seq(id)); }
        self.objects
            .borrow()
            .get(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)
            .map_or(0, |s| s.created)
    }

    pub(crate) fn allocated_created_seq(&self, id: u32) -> Option<u32> {
        if is_tile(id) {
            let tiles = self.tiles?;
            let stamp = tiles.created_seq(id);
            return (stamp != 0).then_some(stamp).or_else(|| tiles.erased_stamp(id));
        }
        self.objects.borrow().serial(id)
    }

    pub(crate) fn set_boot_prefix(&self) {
        self.objects.borrow_mut().set_direct_limit(1 << 18);
    }

    pub(crate) fn arena_capacity(&self) -> usize {
        self.objects.borrow().capacity()
    }

    pub(crate) fn field_compaction_slots(&self) -> usize {
        self.objects.borrow().physical_slots()
    }

    pub(crate) fn compact_field_buffers(&self, next: &mut usize, end: usize,
        deadline: std::time::Instant) -> [usize; 3] {
        self.objects.borrow_mut().compact_field_buffers(next, end, deadline)
    }

    pub(crate) fn arena_index_bytes(&self) -> usize { self.objects.borrow().index_bytes() }
    pub(crate) fn arena_history_bytes(&self) -> usize { self.objects.borrow().history_bytes() }
    pub(crate) fn arena_bytes(&self) -> usize {
        self.arena_capacity() * size_of::<ObjSlot>() + self.arena_index_bytes() + self.arena_history_bytes()
    }

    pub(crate) fn arena_len(&self) -> u32 {
        self.objects.borrow().len() as u32
    }

    /// The first live object among these ids whose class and own fields pass.
    pub(crate) fn find_object(
        &self,
        ids: std::ops::Range<u32>,
        mut wanted: impl FnMut(u32, &dyn Fn(u32) -> Option<Val>) -> bool,
    ) -> Option<u32> {
        let arena = self.objects.borrow();
        ids.into_iter().find(|&id| {
            arena
                .get(id as usize)
                .filter(|slot| slot.class_id != DELETED_CLASS)
                .is_some_and(|slot| wanted(slot.class_id, &|field| self.read_slot(id, slot, field, false)))
        })
    }

    pub(crate) fn try_arena_len(&self) -> Option<u32> {
        self.objects.try_borrow().ok().map(|arena| arena.len() as u32)
    }

    pub(crate) fn memory_sample(&self, class_count: usize) -> ObjectMemory {
        let mut stats = ObjectMemory::default();
        for (_, slot) in self.objects.borrow().entries() {
            stats.known_class_objects += usize::from((slot.class_id as usize) < class_count);
            stats.fields += slot.fields.len();
            if slot.class_id == DELETED_CLASS {
                stats.dead_field_bytes += slot.fields.dense_bytes();
            } else {
                stats.live_field_bytes += slot.fields.dense_bytes();
            }
        }
        stats
    }

    /// A nested native call may already hold the arena. Without this bound
    /// its caller's unregistered operands cannot be ruled out by age.
    pub(crate) fn allocation_bound(&self) -> Option<u32> {
        self.objects.try_borrow().ok().map(|slots| slots.len() as u32)
    }

    /// Storage identities in scan order. Callers use class_of to skip dead slots or cells.
    pub(crate) fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.arena_len()).chain(self.tiles.into_iter().flat_map(TileMap::ids))
    }

    /// Visit physical live rows for read-only diagnostics without traversing every issued handle.
    pub(crate) fn visit_live_rows(&self, mut visit: impl FnMut(u32, u32)) {
        for (id, slot) in self.objects.borrow().entries() {
            if slot.class_id != DELETED_CLASS { visit(id as u32, slot.class_id); }
        }
    }

    /// Find every `(owner_id, field_id)` whose stored value is in `targets`.
    /// When `include_tiles` is false, skips tile fields and tile bound-column pages.
    pub(crate) fn find_field_holders_filtered(
        &self,
        targets: &[Val],
        include_tiles: bool,
        out: &mut Vec<(u32, u32)>,
    ) {
        if targets.is_empty() {
            return;
        }
        {
            let arena = self.objects.borrow();
            for (id, slot) in arena.entries() {
                if slot.class_id == DELETED_CLASS {
                    continue;
                }
                for (field, value) in slot.fields.entries() {
                    if targets.contains(&value) {
                        out.push((id as u32, field));
                    }
                }
            }
        }
        if self.bindings.active() {
            self.bindings
                .find_holders_filtered(targets, include_tiles, |id| self.class_of(id), out);
        }
        if include_tiles && let Some(tiles) = self.tiles {
            tiles.find_field_holders(targets, out);
        }
    }

    /// Find every `(owner_id, field_id)` whose stored value satisfies `pred`.
    pub(crate) fn find_field_holders_matching(
        &self,
        pred: impl Fn(Val) -> bool + Copy,
        include_tiles: bool,
        out: &mut Vec<(u32, u32)>,
    ) {
        {
            let arena = self.objects.borrow();
            for (id, slot) in arena.entries() {
                if slot.class_id == DELETED_CLASS {
                    continue;
                }
                for (field, value) in slot.fields.entries() {
                    if pred(value) {
                        out.push((id as u32, field));
                    }
                }
            }
        }
        if self.bindings.active() {
            self.bindings
                .find_holders_matching(pred, include_tiles, |id| self.class_of(id), out);
        }
        if include_tiles && let Some(tiles) = self.tiles {
            tiles.find_field_holders_matching(pred, out);
        }
    }

    /// Find every `(owner, field_id)` on a single arena object or tile whose
    /// stored value is in `targets`.
    pub(crate) fn find_fields_on(&self, owner: u32, targets: &[Val], out: &mut Vec<(u32, u32)>) {
        if targets.is_empty() {
            return;
        }
        if is_tile(owner) {
            if let Some(tiles) = self.tiles {
                tiles.find_fields_on_tile(owner, targets, out);
            }
            return;
        }
        let arena = self.objects.borrow();
        let Some(slot) = arena
            .get(owner as usize)
            .filter(|s| s.class_id != DELETED_CLASS)
        else {
            return;
        };
        for (field, value) in slot.fields.entries() {
            if targets.contains(&value) {
                out.push((owner, field));
            }
        }
        if self.bindings.class_has(slot.class_id) {
            self.bindings.entries(owner, slot.class_id, |m, v| {
                if targets.contains(&v) {
                    out.push((owner, m.field));
                }
            });
        }
    }

    pub(crate) fn prepare_value_pages(&self) {
        let mut arena = self.objects.borrow_mut();
        let pages = arena.len().div_ceil(crate::runtime::reclaim::FIELD_PAGE_SIZE);
        arena.value_pages.prepare(pages);
        if let Some(tiles) = self.tiles { tiles.prepare_value_pages(); }
    }

    /// Every stored field of every physical object row, deleted rows included
    /// (they can keep detached values), bound columns of live rows, then every
    /// tile's own fields. For the value scan; the callback must not write.
    pub(crate) fn for_each_stored(&self, mut visit: impl FnMut(u32, Val)) {
        for (id, slot) in self.objects.borrow().entries() {
            for (field, value) in slot.fields.entries() { visit(field, value); }
            if slot.class_id != DELETED_CLASS && self.bindings.class_has(slot.class_id) {
                self.bindings.entries(id as u32, slot.class_id, |m, v| visit(m.field, v));
            }
        }
        let Some(tiles) = self.tiles else { return };
        let mut fields = Vec::new();
        for id in tiles.ids() {
            if tiles.class_of(id).is_none() { continue; }
            tiles.own_fields(id, &mut fields);
            for &(field, value) in &fields { visit(field, value); }
        }
    }

    /// Release each borrow before calling user code: a callback can change a later slot.
    pub(crate) fn for_each(&self, f: &mut dyn FnMut(u32, u32)) {
        for id in self.ids() {
            if let Some(class) = self.class_of(id) {
                f(id, class);
            }
        }
    }

    pub(crate) fn own(&self, id: u32, field: u32) -> Option<Val> {
        if is_tile(id) {
            let tiles = self.tiles?;
            if field == self.loc { return tiles.area_of(id).map(Val::object); }
            if field == tiles.type_field { return tiles.class_of(id).map(|class| Val { tag: 0x0a, data: class }); }
            return tiles.own(id, field);
        }
        let arena = self.objects.borrow();
        let slot = arena
            .get(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)?;
        self.read_slot(id, slot, field, false)
    }

    /// Physical field id, without class defaults. Includes detached tombstone fields.
    pub(crate) fn allocated_own(&self, id: u32, field: u32) -> Option<Val> {
        if is_tile(id) { return self.own(id, field); }
        self.read_slot(id, self.objects.borrow().get(id as usize)?, field, false)
    }

    /// Read by exact id with the usual own-field / class-default precedence.
    pub(crate) fn allocated_get(&self, id: u32, field: u32) -> Option<Val> {
        if is_tile(id) { return self.get(id, field); }
        self.read_slot(id, self.objects.borrow().get(id as usize)?, field, true)
    }

    #[inline]
    pub(crate) fn get(&self, id: u32, field: u32) -> Option<Val> {
        if is_tile(id) {
            let tiles = self.tiles?;
            let (class, own) = if field == self.loc || field == tiles.type_field {
                if let Some(value) = self.own(id, field) { return Some(value); }
                (tiles.class_of(id)?, None)
            } else {
                tiles.field_if(id, field, |_| true)?
            };
            return own.or_else(|| {
                self.bindings.member(class, field).and_then(|m| m.default)
                    .or_else(|| class_default_value(self.defaults, self.tags, class, field))
            });
        }
        let arena = self.objects.borrow();
        let slot = arena
            .get(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)?;
        self.read_slot(id, slot, field, true)
    }

    #[inline]
    fn read_slot(&self, id: u32, slot: &ObjSlot, field: u32, defaults: bool) -> Option<Val> {
        if let Some(m) = self.bindings.member(slot.class_id, field) {
            self.bindings.own(id, m).or_else(|| slot.fields.get(&m.field).copied())
                .or_else(|| if defaults { m.default } else { None })
        } else if defaults {
            object_field_from(slot, field, self.defaults, self.tags)
        } else {
            slot.fields.get(&field).copied()
        }
    }

    /// Only for declared ordinary fields. The caller excludes native pseudo-fields.
    pub(crate) fn plain_field_if(&self, id: u32, field: u32, default: impl FnOnce(u32) -> Option<Val>) -> Option<Val> {
        if is_tile(id) {
            let tiles = self.tiles?;
            if field == self.loc || field == tiles.type_field { return None; }
            let mut compiled = None;
            let (class, own) = tiles.field_if(id, field, |class| {
                compiled = default(class);
                compiled.is_some()
            })?;
            return own.or_else(|| self.bindings.member(class, field).and_then(|m| m.default)).or(compiled);
        }
        let arena = self.objects.borrow();
        let slot = arena.get(id as usize)?;
        if slot.class_id == DELETED_CLASS { return None; }
        let compiled = default(slot.class_id)?;
        if self.bindings.class_has(slot.class_id) && let Some(m) = self.bindings.member(slot.class_id, field) {
            return Some(self.bindings.own(id, m).or_else(|| slot.fields.get(&m.field).copied())
                .or(m.default).unwrap_or_else(Val::null));
        }
        Some(slot.fields.get(&field).copied().unwrap_or(compiled))
    }

    /// The binding schema was resolved at this site. The instance supplies the
    /// value on every read, including explicit nulls and map-image overrides.
    pub(crate) fn site_value(&self, id: u32, field: u32, member: Option<Member>, position: &Cell<usize>) -> Option<Val> {
        if is_tile(id) { return self.tiles?.site_own(id, field, member, position); }
        let arena = self.objects.borrow();
        self.slot_site_value(id, arena.get(id as usize)?, field, member, position)
    }

    /// Resolve a field plan against the same row used to read its value.
    /// The caller can run a generic accessor after this borrow ends.
    #[inline]
    pub(crate) fn read_object_site<'s, T>(&self, id: u32, field: u32,
        plan: impl FnOnce(u32) -> Option<(T, Option<FieldSlot<'s>>)>) -> Option<(T, Option<Val>)> {
        let arena = self.objects.borrow();
        let slot = arena.get(id as usize).filter(|s| s.class_id != DELETED_CLASS)?;
        let (access, site) = plan(slot.class_id)?;
        let value = site.and_then(|s| self.slot_site_value(id, slot, field, s.member, s.position)
            .or(s.member.map_or(s.default, |m| m.default)));
        Some((access, value))
    }

    #[inline]
    fn slot_site_value(&self, id: u32, slot: &ObjSlot, field: u32, member: Option<Member>, position: &Cell<usize>) -> Option<Val> {
        member.and_then(|m| self.bindings.own(id, m))
            .or_else(|| slot.fields.0.site_get(member.map_or(field, |m| m.field), position))
    }

    fn tag_ids(&self) -> &[u32] {
        let Some(world) = self.world else { return &[] };
        world.tag_ids.get_or_init(|| world.strings.iter().enumerate()
            .filter_map(|(i, s)| (s == "tag").then_some(i as u32)).collect())
    }

    fn dynamic_tag(&self) -> Option<u32> {
        let world = self.world?;
        world.dyn_strings.borrow().find(&world.strings, "tag")
    }

    fn is_tag(&self, field: u32) -> bool {
        let ids = self.tag_ids();
        ids.contains(&field) || (ids.is_empty()
            && self.world.is_some_and(|w| field as usize >= w.strings.len())
            && self.dynamic_tag() == Some(field))
    }

    fn slot_tag(&self, id: u32, slot: &ObjSlot) -> Option<u32> {
        let world = self.world?;
        if self.tags.get(slot.class_id as usize).copied().unwrap_or(0) == 0 { return None }
        let ids = self.tag_ids();
        let dynamic;
        let fields = if ids.is_empty() {
            dynamic = [self.dynamic_tag()?];
            &dynamic[..]
        } else { ids };
        let defaults = world.tag_defaults.get_or_init(|| {
            let values = (0..self.defaults.len()).flat_map(|class| ids.iter().map(move |&field|
                class_default_value(self.defaults, self.tags, class as u32, field))).collect();
            (ids.len(), values)
        });
        crate::runtime::client::cached_tag_value(slot.class_id, fields, defaults,
            |field| self.read_slot(id, slot, field, false)).filter(|v| v.tag == 0x06).map(|v| v.data)
    }

    fn tile_tag(&self, id: u32) -> Option<u32> {
        let fields = self.tag_ids();
        let value = if fields.is_empty() {
            self.get(id, self.dynamic_tag()?)
        } else {
            fields.iter().find_map(|&field| self.get(id, field))
        };
        value.filter(|v| v.tag == 6).map(|v| v.data)
    }

    pub(crate) fn tagged_class(&self, class: u32) -> bool {
        self.tag_ids().iter().find_map(|&field| class_default_value(self.defaults,self.tags,class,field))
            .is_some_and(|v| v.tag == 6)
    }

    pub(crate) fn add_tile_tag(&self, id: u32) {
        self.change_tag(id, None, self.tile_tag(id));
    }

    pub(crate) fn remove_rect_tags(&self, rect: crate::engine::level::Rect) {
        let Some(world) = self.world else { return };
        let first = crate::engine::tiles::tile_id(rect.x,rect.y,rect.z);
        let last = crate::engine::tiles::tile_id(rect.x+rect.w-1,rect.y+rect.h-1,rect.z);
        let ids: Vec<_> = world.tagged_tiles.borrow().range(first..=last).copied().filter(|id| rect.contains(*id)).collect();
        for id in ids { self.change_tag(id,self.tile_tag(id),None); }
    }

    fn change_tag(&self, id: u32, old: Option<u32>, new: Option<u32>) {
        if old == new { return }
        let world = self.world.unwrap();
        let spelling = |field: u32| world.strings.get(field as usize).cloned().or_else(||
            world.dyn_strings.borrow().get((field as usize).checked_sub(world.strings.len())?).map(|text| text.into_owned()))
            .filter(|k| !k.is_empty());
        let old_key = old.and_then(spelling);
        let new_key = new.and_then(spelling);
        if is_tile(id) {
            if new_key.is_some() { world.tagged_tiles.borrow_mut().insert(id); }
            else { world.tagged_tiles.borrow_mut().remove(&id); }
        }
        let mut index = world.tag_index.borrow_mut();
        if let Some(key) = old_key {
            if let Some(ids) = index.get_mut(&key) {
                ids.remove(&id);
                if ids.is_empty() { index.remove(&key); }
            }
            counted::candidate(self.counts, Val::object(id));
        }
        if let Some(key) = new_key {
            index.entry(key).or_default().insert(id);
        }
    }

    fn turf_loc(&self, class: u32, field: u32) -> bool {
        field == self.loc && self.tags.get(class as usize) == Some(&0x0a)
    }

    pub(crate) fn weak_image_location(&self, class: u32, field: u32, value: Val) -> bool {
        field == self.loc && value.tag == 0x29 && self.appearance.is_image_class(class)
    }

    fn replace_edge(&self, owner: u32, class: u32, field: u32, mut old: Option<Val>, mut new: Option<Val>) {
        if (class == super::BUILTIN_CLIENT_CLASS || self.appearance.is_client_class(class))
            && let Some(world) = self.world
            // Dynamic field names are rare on clients. Invalidate for any of
            // them so duplicate and runtime-interned screen bindings work too.
            && world.strings.get(field as usize).is_none_or(|name| name == "screen")
        {
            world.screen_owners.borrow_mut().take();
        }
        if field == self.loc {
            if self.turf_loc(class, field) { return; }
            if self.appearance.is_image_class(class) {
                let from = old.filter(|v| v.tag == 0x29);
                let to = new.filter(|v| v.tag == 0x29);
                self.appearance.move_attachment(owner, from.map(|v| v.data), to.map(|v| v.data));
                if from.is_some() { old = None; }
                if to.is_some() { new = None; }
            }
        }
        counted::track_replace_in(
            self.counts,
            crate::runtime::refcount::Holder::from_object(owner),
            old,
            new,
        );
    }

    #[inline]
    pub(crate) fn set(&self, id: u32, field: u32, v: Val) -> Option<Val> {
        self.set_with_slot(id, field, v, None)
    }

    pub(crate) fn set_with_slot(&self, id: u32, field: u32, v: Val, cached: Option<FieldSlot<'_>>) -> Option<Val> {
        if is_tile(id) {
            let tiles = self.tiles?;
            if field == self.loc { return self.set_untracked(id, field, v); }
            if field == tiles.type_field { return self.own(id, field); }
            probe::field(id, tiles.class_of(id)?, field);
            if !self.is_tag(field) { return tiles.set_own_with_slot(id, field, v, cached) }
            let old = self.tile_tag(id);
            let previous = tiles.set_own(id, field, v);
            self.change_tag(id,old,self.tile_tag(id));
            return previous;
        }
        let mut arena = self.objects.borrow_mut();
        let slot = arena
            .get_mut(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)?;
        self.set_live_field(id, slot, field, v, cached)
    }

    /// Deleted slots can hold detached values. They own no counted references.
    pub(crate) fn allocated_set(&self, id: u32, field: u32, v: Val) -> Option<Val> {
        if is_tile(id) { return self.set(id, field, v); }
        let mut arena = self.objects.borrow_mut();
        let slot = arena.detached_mut(id as usize)?;
        if slot.class_id == DELETED_CLASS {
            return slot.fields.0.insert(field, v);
        }
        self.set_live_field(id, slot, field, v, None)
    }

    #[inline]
    fn set_live_field(&self, id: u32, slot: &mut ObjSlot, field: u32, v: Val,
        cached: Option<FieldSlot<'_>>) -> Option<Val> {
        let member = cached.map_or_else(|| self.bindings.member(slot.class_id, field), |s| s.member);
        self.cleanup_write(id, Some(field));
        let tag = self.is_tag(field);
        let previous = tag.then(|| self.slot_tag(id, slot)).flatten();
        let old = if let Some(m) = member {
            self.store_bound(id, &mut slot.fields, m, v)
        } else {
            slot.fields.0.insert_hint(field, v, cached.map(|s| s.position))
        };
        #[cfg(feature = "level-check")]
        if let Some(check) = self.level_check() {
            check.store(id, slot.class_id, field, v, old, self.loc);
        }
        probe::field(id, slot.class_id, field);
        RefCounts::guard_dirty(self.counts, true, id);
        self.replace_edge(id, slot.class_id, field, old, Some(v));
        if tag { self.change_tag(id, previous, self.slot_tag(id, slot)); }
        old
    }

    fn cleanup_write(&self, id: u32, field: Option<u32>) {
        if let Some(journal) = &self.counts.borrow().cleanup {
            journal.object_write(id, field);
        }
    }

    fn store_bound(&self, id: u32, fields: &mut ObjectFields, m: Member, v: Val) -> Option<Val> {
        match self.bindings.store(id, m, v) {
            Ok(packed) => packed.or_else(|| fields.0.remove(m.field)),
            Err(()) => {
                let packed = self.bindings.take(id, m);
                let raw = fields.0.insert(m.field, v);
                packed.or(raw)
            }
        }
    }

    /// A validated batch reaches the heap in one pass. Only physical fields
    /// need migration. Existing column values already reside in the right place.
    pub(crate) fn sweep_bindings(&self) {
        let mut scratch = Vec::new();
        let mut arena = self.objects.borrow_mut();
        for id in 0..arena.len() {
            let Some(slot) = arena.get_mut(id) else { continue };
            let class = slot.class_id;
            if !self.bindings.class_has(class) { continue; }
            let id = id as u32;
            slot.fields.extract_bound(self.bindings, class, &mut scratch);
            for &(field, v) in &scratch {
                let m = self.bindings.member(class, field).unwrap();
                // This edge already belongs to the slot. A duplicate alias
                // displaced in the sweep relinquishes exactly one owner.
                if let Some(old) = self.store_bound(id, &mut slot.fields, m, v) {
                    self.cleanup_write(id, Some(m.field));
                    RefCounts::guard_dirty(self.counts, true, id);
                    self.replace_edge(id, class, m.field, Some(old), None);
                }
            }
        }
        // Only sparse overrides can move into a new column. Preserve coordinate
        // order for palette reservations without walking every uniform tile.
        if let Some(tiles) = self.tiles {
            let (w, h, depth) = tiles.dims();
            let mut ids = Vec::new();
            for z in 1..=depth {
                tiles.unbound_fields_in(crate::engine::level::Rect { z, x: 1, y: 1, w, h }, &mut ids);
                for &id in &ids {
                    if let Some(class) = tiles.class_of(id) && self.bindings.class_has(class) {
                        tiles.migrate_bindings(id, class, &mut scratch);
                    }
                }
            }
        }
    }

    pub(crate) fn set_untracked(&self, id: u32, field: u32, v: Val) -> Option<Val> {
        if is_tile(id) {
            let tiles = self.tiles?;
            assert_eq!(field, self.loc);
            let old = tiles.area_of(id);
            probe::field(id, tiles.class_of(id)?, field);
            tiles.set_area(id, if v.tag == 0x29 { v.data } else { u32::MAX });
            return old.map(Val::object);
        }
        let mut arena = self.objects.borrow_mut();
        let slot = arena
            .get_mut(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)?;
        assert!(
            self.turf_loc(slot.class_id, field),
            "only turf loc is untracked"
        );
        probe::field(id, slot.class_id, field);
        RefCounts::guard_dirty(self.counts, true, id);
        if v.tag == 0x29 {
            counted::record_holder(self.counts, crate::runtime::refcount::Holder::Object(id), v);
        }
        slot.fields.0.insert(field, v)
    }

    pub(crate) fn unset(&self, id: u32, field: u32) -> Option<Val> {
        if is_tile(id) {
            let tiles = self.tiles?;
            if field == self.loc { return self.set_untracked(id, field, Val::null()); }
            if field == tiles.type_field { return self.own(id, field); }
            let tag = self.is_tag(field);
            let previous = tag.then(|| self.tile_tag(id)).flatten();
            let old = tiles.unset(id, field)?;
            if tag { self.change_tag(id,previous,self.tile_tag(id)); }
            probe::field(id, tiles.class_of(id)?, field);
            return Some(old);
        }
        let mut arena = self.objects.borrow_mut();
        let slot = arena
            .get_mut(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)?;
        let tag = self.is_tag(field);
        let previous = tag.then(|| self.slot_tag(id, slot)).flatten();
        let old = if let Some(m) = self.bindings.member(slot.class_id, field) {
            self.bindings.take(id, m).or_else(|| slot.fields.0.remove(m.field))
        } else { slot.fields.0.remove(field) }?;
        self.cleanup_write(id, Some(field));
        probe::field(id, slot.class_id, field);
        RefCounts::guard_dirty(self.counts, true, id);
        #[cfg(feature = "level-check")]
        if let Some(check) = self.level_check() {
            check.store(id, slot.class_id, field, Val::null(), Some(old), self.loc);
        }
        self.replace_edge(id, slot.class_id, field, Some(old), None);
        if tag { self.change_tag(id, previous, self.slot_tag(id, slot)); }
        Some(old)
    }

    /// `new /turf(old)` drops edges in field order through loc, then clears the
    /// remainder when the coordinate takes its new class. No DM runs between
    /// the two operations. Scalar overrides can go with the bulk class reset.
    /// Retire the old generation's fields of a turf being replaced in place. The
    /// replacement inherits the same area, so the area's count is left alone: a
    /// turf placed with `area.contents += turf` never claimed one, and giving one
    /// back here underflowed (mapimport `import_cell`).
    pub(crate) fn retire_turf_area(&self, id: u32) {
        static LEGACY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let legacy = LEGACY.get_or_init(|| std::env::var("RUSTYOND_LEGACY_TURF_RESET").as_deref() == Ok("1"));
        if is_tile(id) && !*legacy && !probe::observing() && self.counts.borrow().cleanup.is_none()
            && self.tiles.is_some_and(|tiles| tiles.retire_before_area(id, self.loc))
        {
            return;
        }
        // Constructors under observation and cleanup journals see each original
        // field removal. Arena turfs also retain their individual write barriers.
        let mut old = Vec::new();
        self.own_fields(id, &mut old);
        for (field, _) in old {
            if field == self.loc { break; }
            self.unset(id, field);
        }
    }

    /// Replace the caller's scratch contents, preserving its allocation.
    pub(crate) fn own_fields(&self, id: u32, out: &mut Vec<(u32, Val)>) {
        if is_tile(id) {
            out.clear();
            if let Some(tiles) = self.tiles && let Some(class) = tiles.class_of(id) {
                tiles.own_fields(id, out);
                out.push((tiles.type_field, Val { tag: 0x0a, data: class }));
                if let Some(area) = tiles.area_of(id) { out.push((self.loc, Val::object(area))); }
                out.sort_unstable_by_key(|&(field,_)| field);
            }
            return;
        }
        out.clear();
        if let Some(slot) = self
            .objects
            .borrow()
            .get(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)
        {
            self.slot_entries(id, slot, out);
        }
    }

    /// Object-owned edges for the forward walk and the guard. Shared tile images
    /// have a separate registry owner. Turf areas and image attachments are weak.
    pub(crate) fn strong_fields(&self, id: u32, class: u32, out: &mut Vec<(u32, Val)>) {
        if is_tile(id) {
            self.tiles.expect("live tile").stored_fields(id, out);
        } else {
            self.own_fields(id, out);
            out.retain(|&(field, value)| {
                !self.turf_loc(class, field) && !self.weak_image_location(class, field, value)
            });
        }
    }

    pub(crate) fn allocated_own_fields(&self, id: u32, out: &mut Vec<(u32, Val)>) {
        if is_tile(id) { return self.own_fields(id, out); }
        out.clear();
        if let Some(slot) = self.objects.borrow().get(id as usize) {
            self.slot_entries(id, slot, out);
        }
    }

    fn slot_entries(&self, id: u32, slot: &ObjSlot, out: &mut Vec<(u32, Val)>) {
        out.extend(slot.fields.entries());
        if self.bindings.class_has(slot.class_id) {
            self.bindings.entries(id, slot.class_id, |m, v| out.push((m.field, v)));
            out.sort_unstable_by_key(|p| p.0);
        }
    }

    pub(crate) fn own_len(&self, id: u32) -> usize {
        if is_tile(id) {
            let mut fields = Vec::new();
            self.own_fields(id, &mut fields);
            return fields.len();
        }
        self.objects
            .borrow()
            .get(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)
            .map_or(0, |s| {
                let mut len = s.fields.len();
                self.bindings.entries(id, s.class_id, |_, _| len += 1);
                len
            })
    }

    fn clear_slot(&self, id: u32, slot: &mut ObjSlot) {
        self.cleanup_write(id, None);
        self.change_tag(id, self.slot_tag(id, slot), None);
        self.counts.borrow_mut().clear_vars_memo(id);
        self.bindings.clear(id, slot.class_id, |field, v| self.replace_edge(id, slot.class_id, field, Some(v), None));
        if slot.class_id != DELETED_CLASS {
            probe::lifecycle(slot.fields.0.owner(), slot.class_id, "<clear>");
        }
        for (field, value) in slot.fields.entries() {
            self.replace_edge(id, slot.class_id, field, Some(value), None);
        }
        slot.fields.0.reset();
    }

    pub(crate) fn clear(&self, id: u32) {
        #[cfg(feature = "level-check")]
        if let Some(check) = self.level_check() { check.changed(id, "object_fields_cleared"); }
        if is_tile(id) {
            if let Some(tiles) = self.tiles && let Some(class) = tiles.class_of(id) {
                probe::lifecycle(id, class, "<clear>");
                let old = self.tile_tag(id);
                tiles.reset_class(id, class);
                self.change_tag(id,old,self.tile_tag(id));
            }
            return;
        }
        RefCounts::guard_dirty(self.counts, true, id);
        if let Some(slot) = self
            .objects
            .borrow_mut()
            .get_mut(id as usize)
            .filter(|s| s.class_id != DELETED_CLASS)
        {
            self.clear_slot(id, slot);
            self.change_tag(id, None, self.slot_tag(id, slot));
        }
    }

    fn new_slot(&self, id: u32, class: u32, fields: &[(u32, Val)]) -> ObjSlot {
        // The text-reference allocator reserves holes in the arena for lent ids.
        if class == DELETED_CLASS {
            assert!(fields.is_empty(), "a reserved object id cannot own fields");
            return ObjSlot {
                class_id: class,
                ..Default::default()
            };
        }
        self.counts.borrow_mut().remember_class(id, class);
        #[cfg(feature = "level-check")]
        if let Some(check) = self.level_check() {
            check.changed(id, "object_allocation_or_replacement");
            for &(field, val) in fields { check.store(id, class, field, val, None, self.loc); }
        }
        let mut own = Fields::default();
        probe::placement(id, class, fields);
        for &(field, value) in fields {
            own.insert(field, value);
        }
        own.assign_owner(id);
        for (field, value) in own.entries() {
            self.replace_edge(id, class, field, None, Some(value));
        }
        let mut slot = ObjSlot {
            class_id: class,
            fields: ObjectFields(own),
            created: next_sequence(self.next_creation),
        };
        if self.bindings.class_has(class) && !fields.is_empty() {
            let mut existing = Vec::new();
            slot.fields.extract_bound(self.bindings, class, &mut existing);
            for (field, v) in existing {
                let m = self.bindings.member(class, field).unwrap();
                if let Some(old) = self.store_bound(id, &mut slot.fields, m, v) {
                    self.replace_edge(id, class, m.field, Some(old), None);
                }
            }
        }
        self.change_tag(id, None, self.slot_tag(id, &slot));
        slot
    }

    pub(crate) fn alloc(&self, class: u32, fields: &[(u32, Val)]) -> u32 {
        self.alloc_with_text_kind(class, fields, self.instance_text_kind(class))
    }

    /// The class table gives the text namespace for every arena object except
    /// builtin filters, which carry an ordinary datum class and a separate tag.
    pub(crate) fn instance_text_kind(&self, class: u32) -> u8 {
        match self.tags.get(class as usize) {
            Some(0x0a) => 0x01,
            Some(0x09) => 0x02,
            Some(0x08) => 0x03,
            Some(0x0b) => 0x04,
            _ if class == DELETED_CLASS => 0,
            _ if class == super::BUILTIN_CLIENT_CLASS || self.appearance.is_client_class(class) => 0x05,
            _ if self.appearance.is_image_class(class) => 0x0d,
            _ => 0x21,
        }
    }

    fn assign_text_reference(&self, id: u32, kind: u8) {
        if kind == 0x21 && self.world.is_some_and(|world| world.lent_ids.new_reference(kind, id)) {
            self.counts.borrow_mut().observe_text_target(Val::object(id));
        }
    }

    fn release_text_reference(&self, id: u32, class: u32) {
        if let Some(world) = self.world && self.instance_text_kind(class) == 0x21 {
            world.lent_ids.release_reference(0x21, id);
        }
        self.counts.borrow_mut().forget_text_target(Val::object(id));
    }

    pub(crate) fn alloc_with_text_kind(&self, class: u32, fields: &[(u32, Val)], kind: u8) -> u32 {
        vm_count!(object_allocations);
        let mut arena = self.objects.borrow_mut();
        let id = arena.len() as u32;
        assert!(!is_tile(id), "object arena exhausted its id range");
        arena.push(self.new_slot(id, class, fields));
        if self.is_atom_class(class) {
            arena.add_live_atom();
        }
        if class != DELETED_CLASS {
            self.assign_text_reference(id, kind);
            counted::candidate(self.counts, Val::object(id));
        }
        id
    }

    /// Create the final row directly, but leave its zero transition to the new
    /// opcode after DM initializers and New have returned.
    pub(crate) fn alloc_for_constructor(&self, class: u32, fields: &[(u32, Val)]) -> u32 {
        vm_count!(object_allocations);
        let mut arena = self.objects.borrow_mut();
        let id = arena.len() as u32;
        assert!(!is_tile(id), "object arena exhausted its id range");
        RefCounts::guard_dirty(self.counts, true, id);
        arena.push(self.new_slot(id, class, fields));
        if self.is_atom_class(class) {
            arena.add_live_atom();
        }
        self.assign_text_reference(id, self.instance_text_kind(class));
        self.cleanup_write(id, None);
        id
    }

    pub(crate) fn replace(&self, id: u32, class: u32, fields: &[(u32, Val)]) {
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("heap replace");
        if is_tile(id) {
            if let Some(tiles) = self.tiles {
                #[cfg(feature = "level-check")]
                if let Some(check) = self.level_check() { check.changed(id, "tile_replacement"); }
                if let Some(old_class) = tiles.class_of(id) {
                    probe::lifecycle(id, old_class, "<clear>");
                }
                let old = self.tile_tag(id);
                tiles.set_class(id, class);
                self.change_tag(id,old,None);
                if tiles.class_of(id).is_none() { return; }
                probe::placement(id, class, fields);
                // Placement reports the initial fields together, as it does for arena slots.
                for &(field, v) in fields {
                    if field == self.loc {
                        tiles.set_area(id, if v.tag == 0x29 { v.data } else { u32::MAX });
                    } else if field != tiles.type_field {
                        tiles.set_own(id, field, v);
                    }
                }
                self.add_tile_tag(id);
            }
            return;
        }
        RefCounts::guard_dirty(self.counts, true, id);
        let mut arena = self.objects.borrow_mut();
        if id as usize >= arena.len() { return; }
        let old_is_atom = arena.get(id as usize).is_some_and(|s| self.is_atom_class(s.class_id));
        let new_is_atom = self.is_atom_class(class);
        let old_kind = arena.get(id as usize).map_or(0, |slot| self.instance_text_kind(slot.class_id));
        let new_kind = self.instance_text_kind(class);
        if let Some(slot) = arena.get_mut(id as usize).filter(|s| s.class_id != DELETED_CLASS) {
            if old_kind != new_kind { self.release_text_reference(id, slot.class_id); }
            self.clear_slot(id, slot);
        }
        arena.assign(id as usize, self.new_slot(id, class, fields));
        if old_is_atom && !new_is_atom {
            arena.sub_live_atom();
        } else if !old_is_atom && new_is_atom {
            arena.add_live_atom();
        }
        if old_kind != new_kind { self.assign_text_reference(id, new_kind); }
        self.cleanup_write(id, None);
    }

    pub(crate) fn tombstone(&self, id: u32) {
        #[cfg(feature = "level-check")]
        if let Some(check) = self.level_check() { check.changed(id, "object_retired"); }
        RefCounts::guard_dirty(self.counts, true, id);
        // Published client images were already notified by image_loc_deleted.
        // Clear the same weak field on all other images before retiring the id.
        if let Some(images) = self.appearance.take_attached_images(id) {
            for image in images {
                self.set(image, self.loc, Val::null());
            }
        }
        if is_tile(id) {
            if let Some(tiles) = self.tiles && let Some(class) = tiles.class_of(id) {
                probe::lifecycle(id, class, "<clear>");
                self.change_tag(id,self.tile_tag(id),None);
                tiles.erase(id);
                probe::lifecycle(id, class, "<deleted>");
            }
            return;
        }
        let mut arena = self.objects.borrow_mut();
        if let Some(slot) = arena.get_mut(id as usize).filter(|s| s.class_id != DELETED_CLASS) {
            let was_atom = self.is_atom_class(slot.class_id);
            self.clear_slot(id, slot);
            probe::lifecycle(id, slot.class_id, "<deleted>");
            if self.appearance.is_image_class(slot.class_id) {
                self.appearance.set_bits(id, Default::default());
            }
            self.release_text_reference(id, slot.class_id);
            arena.remove_row(id as usize);
            if was_atom {
                arena.sub_live_atom();
            }
            self.counts.borrow_mut().forget_class(id);
        }
    }

    pub(crate) fn loc_of(&self, id: u32) -> Option<u32> {
        self.own(id, self.loc)
            .filter(|v| v.tag == 0x29)
            .map(|v| v.data)
    }

    /// Claim the detached fields built by the DMB loader before VM construction.
    pub(crate) fn claim_boot_fields(&self) {
        if let Some(tiles) = self.tiles {
            let (w,h,depth) = tiles.dims();
            let default_tags = self.tags.iter().enumerate().any(|(c,&tag)| tag == 0x0a && self.tagged_class(c as u32));
            let mut own = Vec::new();
            for z in 1..=depth {
                let rect = crate::engine::level::Rect {z,x:1,y:1,w,h};
                if default_tags { for id in rect.ids() { self.add_tile_tag(id); } }
                else {
                    tiles.touched_in(z,1,1,w,h,&mut own);
                    for &id in &own { self.add_tile_tag(id); }
                }
            }
        }
        let mut arena = self.objects.borrow_mut();
        for id in 0..arena.len() {
            let Some(slot) = arena.get_mut(id) else { continue };
            self.counts.borrow_mut().remember_class(id as u32, slot.class_id);
            if slot.class_id == DELETED_CLASS || slot.fields.0.owner() != u32::MAX {
                continue;
            }
            self.change_tag(id as u32, None, self.slot_tag(id as u32, slot));
            slot.fields.0.assign_owner(id as u32);
            for (field, value) in slot.fields.entries() {
                self.replace_edge(id as u32, slot.class_id, field, None, Some(value));
            }
        }
    }
}

fn next_sequence(counter: &Cell<u32>) -> u32 {
    let seq = counter.get();
    counter.set(seq.saturating_add(1));
    seq
}

/// Own field first, then inherited class default. A null own field is returned
/// as-is: BYOND treats an explicit null as a value, not as "unset".
fn object_field_from(
    slot: &ObjSlot,
    field: u32,
    defaults: &[Vec<(u32, Val)>],
    class_tags: &[u8],
) -> Option<Val> {
    slot.fields
        .get(&field)
        .copied()
        .or_else(|| class_default_value(defaults, class_tags, slot.class_id, field))
}

/// Object fields are usually a handful of associative writes, so a hash table
/// costs more in allocation and hashing than a sorted vector does. Keep the
/// common small case inline; spill to a sorted vector for larger objects.
const INLINE_FIELDS: usize = 4;

#[derive(Clone, Debug)]
enum Fields {
    Inline {
        /// Owning object id, or `u32::MAX` for a detached snapshot/template.
        owner: u32,
        ids: [u32; INLINE_FIELDS],
        values: [Val; INLINE_FIELDS],
        len: u8,
    },
    Dense {
        owner: u32,
        entries: Vec<(u32, Val)>,
    },
}

pub(crate) struct FieldEntries<'a> {
    fields: &'a Fields,
    index: usize,
}

impl Iterator for FieldEntries<'_> {
    type Item = (u32, Val);

    fn next(&mut self) -> Option<Self::Item> {
        let item = match self.fields {
            Fields::Inline {
                ids, values, len, ..
            } if self.index < *len as usize => Some((ids[self.index], values[self.index])),
            Fields::Inline { .. } => None,
            Fields::Dense { entries, .. } => entries.get(self.index).copied(),
        };
        self.index += usize::from(item.is_some());
        item
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.fields.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for FieldEntries<'_> {}
impl std::iter::FusedIterator for FieldEntries<'_> {}

impl Default for Fields {
    fn default() -> Self {
        Fields::Inline {
            owner: u32::MAX,
            ids: [0; INLINE_FIELDS],
            values: [Val::null(); INLINE_FIELDS],
            len: 0,
        }
    }
}

impl Fields {
    fn inline_pos(ids: &[u32], len: usize, id: u32) -> Result<usize, usize> {
        ids[..len].binary_search(&id)
    }

    /// `(field id, value)` pairs in id order.
    pub(crate) fn entries(&self) -> FieldEntries<'_> {
        FieldEntries {
            fields: self,
            index: 0,
        }
    }

    pub(crate) fn get(&self, id: &u32) -> Option<&Val> {
        match self {
            Fields::Inline {
                ids, values, len, ..
            } => Self::inline_pos(ids, *len as usize, *id)
                .ok()
                .map(|i| &values[i]),
            Fields::Dense { entries, .. } => entries
                .binary_search_by_key(id, |(key, _)| *key)
                .ok()
                .map(|i| &entries[i].1),
        }
    }

    pub(crate) fn owner(&self) -> u32 {
        match self {
            Fields::Inline { owner, .. } | Fields::Dense { owner, .. } => *owner,
        }
    }

    /// Instances of the same class may override different fields. Verify the
    /// predicted slot or insertion gap against the live sorted keys. Insertion,
    /// removal and spilling inline fields require no global invalidation.
    #[inline]
    fn position<T>(row: &[T], id: u32, hint: Option<&Cell<usize>>, key: impl Fn(&T) -> u32) -> Result<usize, usize> {
        if let Some(hint) = hint {
            let at = hint.get().min(row.len());
            let next = row.get(at).map(&key);
            if next == Some(id) { return Ok(at); }
            if next.is_none_or(|n| n > id) && (at == 0 || key(&row[at - 1]) < id) {
                return Err(at);
            }
        }
        let at = row.binary_search_by_key(&id, key);
        if let Some(hint) = hint { hint.set(at.unwrap_or_else(|i| i)); }
        at
    }

    fn site_get(&self, id: u32, hint: &Cell<usize>) -> Option<Val> {
        match self {
            Fields::Inline { ids, values, len, .. } =>
                Self::position(&ids[..*len as usize], id, Some(hint), |k| *k).ok().map(|i| values[i]),
            Fields::Dense { entries, .. } =>
                Self::position(entries, id, Some(hint), |e| e.0).ok().map(|i| entries[i].1),
        }
    }

    fn assign_owner(&mut self, id: u32) {
        match self {
            Fields::Inline { owner, .. } | Fields::Dense { owner, .. } => *owner = id,
        }
    }

    fn insert(&mut self, id: u32, value: Val) -> Option<Val> {
        self.insert_hint(id, value, None)
    }

    fn insert_hint(&mut self, id: u32, value: Val, hint: Option<&Cell<usize>>) -> Option<Val> {
        match self {
            Fields::Inline {
                owner,
                ids,
                values,
                len,
            } => {
                let used = *len as usize;
                let at = match Self::position(&ids[..used], id, hint, |k| *k) {
                    Ok(at) => return Some(std::mem::replace(&mut values[at], value)),
                    Err(at) => at,
                };
                if used < INLINE_FIELDS {
                    for i in (at..used).rev() {
                        ids[i + 1] = ids[i];
                        values[i + 1] = values[i];
                    }
                    ids[at] = id;
                    values[at] = value;
                    *len = (used + 1) as u8;
                } else {
                    let mut entries = Vec::with_capacity(2 * INLINE_FIELDS);
                    entries.extend(ids.iter().copied().zip(values.iter().copied()));
                    entries.insert(at, (id, value));
                    *self = Fields::Dense {
                        owner: *owner,
                        entries,
                    };
                }
                None
            }
            Fields::Dense { entries, .. } => {
                match Self::position(entries, id, hint, |e| e.0) {
                    Ok(i) => Some(std::mem::replace(&mut entries[i].1, value)),
                    Err(i) => {
                        entries.insert(i, (id, value));
                        None
                    }
                }
            }
        }
    }

    fn remove(&mut self, field: u32) -> Option<Val> {
        match self {
            Fields::Inline {
                ids, values, len, ..
            } => {
                let end = *len as usize;
                let at = ids[..end].binary_search(&field).ok()?;
                let value = values[at];
                ids.copy_within(at + 1..end, at);
                values.copy_within(at + 1..end, at);
                *len -= 1;
                Some(value)
            }
            Fields::Dense { entries, .. } => {
                let at = entries.binary_search_by_key(&field, |e| e.0).ok()?;
                Some(entries.remove(at).1)
            }
        }
    }

    fn reset(&mut self) {
        match self {
            Fields::Inline { len, .. } => *len = 0,
            Fields::Dense { entries, .. } => entries.clear(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Fields::Inline { len, .. } => *len as usize,
            Fields::Dense { entries, .. } => entries.len(),
        }
    }
}

impl Fields {
    fn from_entries(mut entries: Vec<(u32, Val)>) -> Self {
        entries.sort_unstable_by_key(|(id, _)| *id);
        if entries.len() > INLINE_FIELDS {
            return Fields::Dense {
                owner: u32::MAX,
                entries,
            };
        }
        let len = entries.len();
        let mut ids = [0u32; INLINE_FIELDS];
        let mut values = [Val::null(); INLINE_FIELDS];
        for (i, (id, value)) in entries.into_iter().enumerate() {
            ids[i] = id;
            values[i] = value;
        }
        Fields::Inline {
            owner: u32::MAX,
            ids,
            values,
            len: len as u8,
        }
    }
}

impl From<Vec<(u32, Val)>> for ObjectFields {
    fn from(entries: Vec<(u32, Val)>) -> Self {
        Self(Fields::from_entries(entries))
    }
}

impl From<HashMap<u32, Val>> for ObjectFields {
    fn from(map: HashMap<u32, Val>) -> Self {
        Self(Fields::from_entries(map.into_iter().collect()))
    }
}

#[derive(Clone, Default)]
pub(crate) struct ObjSlot {
    pub(crate) class_id: u32,
    pub(crate) fields: ObjectFields,
    /// Monotonic creation order. Object ids stay stable when a turf is
    /// replaced, so they cannot recover the order stock DD uses to allocate
    /// appearance ids.
    pub(crate) created: u32,
}

impl ObjSlot {
    pub(crate) fn stored_fields(&self) -> &ObjectFields { &self.fields }
}

/// Read-only field storage shared by object slots and detached appearance snapshots.
#[derive(Clone, Debug, Default)]
pub(crate) struct ObjectFields(Fields);

impl ObjectFields {
    /// Repack only buffers with substantial unused capacity at a quiet point.
    /// Copying the raw values preserves ownership counts, explicit null fields
    /// and the key order used by compiled field-access hints.
    fn compact_capacity(&mut self) -> Option<(usize, usize)> {
        let Fields::Dense { owner, entries } = &mut self.0 else { return None };
        let len = entries.len();
        let cap = entries.capacity();
        let stride = size_of::<(u32, Val)>();
        if len <= INLINE_FIELDS {
            let owner = *owner;
            let mut fields = Fields::from_entries(std::mem::take(entries));
            fields.assign_owner(owner);
            self.0 = fields;
            return Some((len * stride, cap * stride));
        }
        // A field buffer can have arbitrarily many dynamic names. Leave
        // large buffers in place rather than copy them in a single tick.
        if len > (32 << 10) / stride || cap - len < 4 || cap - len < cap / 4 { return None; }
        // A shrink-in-place may keep mimalloc's original size class. Moving
        // to a right-sized block lets its old page retire after the unload.
        *entries = entries.to_vec();
        Some((len * stride, cap.saturating_sub(entries.capacity()) * stride))
    }

    pub(crate) fn extract_bound(&mut self, bindings: &Bindings, class: u32, out: &mut Vec<(u32, Val)>) {
        out.clear();
        out.extend(self.entries().filter(|&(f, _)| bindings.find(class, f).is_some()));
        // If pre-registration aliases disagree, prefer the DMB declaration.
        out.sort_by_key(|&(f, _)| bindings.member(class, f).is_some_and(|m| m.field == f));
        for &(f, _) in out.iter() { self.0.remove(f); }
    }
    /// Write to a field table that no arena slot owns. The caller tracks references.
    pub(crate) fn insert_detached(&mut self, field: u32, value: Val) -> Option<Val> {
        self.0.insert(field, value)
    }

    pub(crate) fn remove_detached(&mut self, field: u32) -> Option<Val> {
        assert_eq!(self.0.owner(), u32::MAX);
        self.0.remove(field)
    }

    /// Heap bytes reserved for own fields beyond the inline slots, for the memory census.
    pub(crate) fn dense_bytes(&self) -> usize {
        match &self.0 {
            Fields::Inline { .. } => 0,
            Fields::Dense { entries, .. } => entries.capacity() * size_of::<(u32, Val)>(),
        }
    }

    pub(crate) fn entries(&self) -> FieldEntries<'_> {
        self.0.entries()
    }

    pub(crate) fn get(&self, field: &u32) -> Option<&Val> {
        self.0.get(field)
    }

    pub(crate) fn insert_at_site(&mut self, field: u32, value: Val, hint: Option<&Cell<usize>>) -> Option<Val> {
        self.0.insert_hint(field, value, hint)
    }

    pub(crate) fn get_at_site(&self, field: u32, position: &Cell<usize>) -> Option<Val> {
        self.0.site_get(field, position)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

impl super::ContentsIndex {
    pub(crate) fn from_objects(objects: &ObjectArena, loc_field: u32) -> Self {
        let mut index = Self::default();
        for (id, slot) in objects.entries() {
            if let Some(loc) = slot.fields.get(&loc_field).filter(|loc| loc.tag == 0x29) {
                index.insert(loc.data, id as u32);
            }
        }
        index
    }
}

impl Heap<'_> {
    pub(crate) fn set_mob_identity(
        &self,
        key_ids: &[u32],
        ckey_ids: &[u32],
        mob: u32,
        key: Val,
        ckey: Val,
    ) {
        if ckey.tag == 0x06 {
            let text_of = |sid: u32| -> Option<String> {
                let world = self.world?;
                world.strings.get(sid as usize).cloned().or_else(|| {
                    world.dyn_strings.borrow().get((sid as usize).checked_sub(world.strings.len())?).map(|t| t.into_owned())
                })
            };
            let target_text = text_of(ckey.data);
            self.for_each(&mut |id, class| {
                if id != mob
                    && self.tags.get(class as usize) == Some(&0x08)
                    && ckey_ids.iter().any(|&field| {
                        self.own(id, field).is_some_and(|v| {
                            v == ckey || (v.tag == 0x06 && target_text.is_some() && text_of(v.data) == target_text)
                        })
                    })
                {
                    for &field in key_ids.iter().chain(ckey_ids) {
                        self.set(id, field, Val::null());
                    }
                    self.counts.borrow_mut().set_keyed_mob(id, false);
                }
            });
        }
        for &field in key_ids {
            self.set(mob, field, key);
        }
        for &field in ckey_ids {
            self.set(mob, field, ckey);
        }
        self.counts.borrow_mut().set_keyed_mob(mob, key.truthy());
    }
}

#[cfg(test)]
pub(crate) fn with_test_heap(test: impl FnOnce(Heap<'_>, &RefCell<RefCounts>)) {
    with_binding_test_heap(&Bindings::default(), test)
}

#[cfg(test)]
pub(crate) fn with_binding_test_heap(bindings: &Bindings, test: impl FnOnce(Heap<'_>, &RefCell<RefCounts>)) {
    let objects = PhaseCell::default();
    let counts = RefCell::default();
    let next_creation = Cell::new(17);
    test(Heap {
        world: None,
        bindings,
        tiles: None,
        objects: &objects,
        defaults: &[vec![(5, Val::num(20.0))]],
        tags: &[0x20],
        appearance: &DirSet::new(0, &[], &[]),
        loc: u32::MAX,
        counts: &counts,
        next_creation: &next_creation,
    }, &counts);
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn bounded_boot_rows_survive_deletion_and_tail_compaction() {
        with_test_heap(|heap, _| {
            heap.objects.borrow_mut().set_direct_limit(4);
            let ids: Vec<_> = (0..260).map(|i| heap.alloc(0, &[(3, Val::num(i as f32))])).collect();
            for &id in &[ids[2], ids[5], ids[258]] { heap.objects.borrow_mut().remove_row(id as usize); }
            for i in [1, 3, 4, 6, 131, 257, 259] {
                assert_eq!(heap.own(ids[i], 3), Some(Val::num(i as f32)));
            }
            let arena = heap.objects.borrow();
            let survivors: Vec<_> = arena.entries().map(|(i, _)| i).collect();
            assert_eq!(survivors, (0..260).filter(|i| ![2, 5, 258].contains(i)).collect::<Vec<_>>());
        });
    }

    #[test]
    fn sliced_field_packing_rechecks_the_current_physical_rows() {
        with_test_heap(|heap, _| {
            heap.objects.borrow_mut().set_direct_limit(4);
            let ids: Vec<_> = (0..265).map(|i| heap.alloc(0, &[(3, Val::num(i as f32))])).collect();
            let end = heap.field_compaction_slots();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let mut next = 0;
            heap.compact_field_buffers(&mut next, end, std::time::Instant::now());
            assert_eq!(next, 0);
            heap.compact_field_buffers(&mut next, 32, deadline);
            assert_eq!(next, 32);
            // Move a tail row behind the cursor, edit another row ahead of it,
            // and shrink the physical range before resuming.
            heap.objects.borrow_mut().remove_row(ids[7] as usize);
            heap.set(ids[100], 3, Val::num(-7.));
            heap.compact_field_buffers(&mut next, end, deadline);
            assert_eq!(next, end - 1);
            for (i, &id) in ids.iter().enumerate() {
                if i == 7 { assert!(!heap.exists(id)); }
                else { assert_eq!(heap.own(id, 3), Some(Val::num(if i == 100 { -7. } else { i as f32 }))); }
            }
        });
    }

    #[test]
    fn quiet_compaction_preserves_field_values_owner_and_cached_positions() {
        let mut entries = Vec::with_capacity(48);
        entries.extend((0..9).map(|i| (i, if i == 3 { Val::null() } else { Val::object(i + 50) })));
        let expected = entries.clone();
        let mut fields = ObjectFields(Fields::Dense { owner: 17, entries });
        let hint = Cell::new(usize::MAX);
        assert_eq!(fields.get_at_site(3, &hint), Some(Val::null()));
        assert!(fields.compact_capacity().unwrap().1 > 0);
        assert_eq!(fields.entries().collect::<Vec<_>>(), expected);
        assert_eq!(fields.0.owner(), 17);
        assert_eq!(fields.get_at_site(3, &hint), Some(Val::null()));
        for i in 4..9 { fields.0.remove(i); }
        assert!(fields.compact_capacity().unwrap().1 > 0);
        assert_eq!(fields.dense_bytes(), 0);
        assert_eq!(fields.0.owner(), 17);
        assert_eq!(fields.get_at_site(3, &hint), Some(Val::null()));
        assert_eq!(fields.compact_capacity(), None);
    }

    #[test]
    fn allocated_tile_fields_and_creation_follow_replacement_and_removal() {
        use crate::engine::tiles::{Proto, tile_id};
        use std::rc::Rc;

        let counts = Rc::new(RefCell::default());
        let creation = Rc::new(Cell::new(17));
        let tiles = TileMap::new(1, 2, 3, vec![], counts.clone(), creation.clone());
        tiles.resize_xy(2, 1);
        tiles.grow_z(1, Proto { class: 0, area: 15 });
        let heap = Heap {
            world: None,
            bindings: &tiles.bindings,
            tiles: Some(&tiles),
            objects: &PhaseCell::default(),
            defaults: &[vec![(5, Val::num(20.0))], vec![(5, Val::num(30.0))]],
            tags: &[0x0a, 0x0a],
            appearance: &DirSet::new(0, &[], &[]),
            loc: 4,
            counts: &counts,
            next_creation: &creation,
        };
        let id = tile_id(2, 1, 1);
        let original = heap.allocated_created_seq(id).unwrap();
        let edge = Val::object(23);
        assert_eq!(heap.allocated_class(id), Some(0));
        assert_eq!(heap.allocated_own(id, 4), Some(Val::object(15)));
        assert_eq!(heap.allocated_own(id, 5), None);
        assert_eq!(heap.allocated_get(id, 5), Some(Val::num(20.0)));

        // Spill the detached inline table, overwrite a reference, then replace the turf.
        for field in (5..=10).rev() {
            assert_eq!(heap.allocated_set(id, field, edge), None);
        }
        assert_eq!(heap.allocated_set(id, 5, Val::null()), Some(edge));
        assert_eq!(heap.allocated_get(id, 5), Some(Val::null()));
        assert_eq!(counts.borrow().object(23), 5);
        let mut fields = vec![];
        heap.allocated_own_fields(id, &mut fields);
        let mut expected = vec![(1, Val { tag: 0x0a, data: 0 }), (4, Val::object(15)), (5, Val::null())];
        expected.extend((6..=10).map(|field| (field, edge)));
        assert_eq!(fields, expected);

        tiles.set_class(id, 1);
        let replacement = heap.allocated_created_seq(id).unwrap();
        assert!(replacement > original);
        assert_eq!(heap.allocated_get(id, 5), Some(Val::num(30.0)));
        assert_eq!(counts.borrow().object(23), 0);
        tiles.erase(id);
        tiles.resize_xy(1, 1);
        assert!(!heap.exists(id));
        assert_eq!(heap.allocated_class(id), Some(DELETED_CLASS));
        assert_eq!(heap.allocated_created_seq(id), Some(replacement));
        let never_allocated = tile_id(3, 1, 1);
        assert_eq!(heap.allocated_class(never_allocated), None);
        assert_eq!(heap.allocated_created_seq(never_allocated), None);
        assert_eq!(heap.allocated_set(id, 5, edge), None);
        heap.allocated_own_fields(id, &mut fields);
        assert!(fields.is_empty());
        assert_eq!(counts.borrow().object(23), 0);
        assert_eq!(heap.arena_len(), 0);
    }

    #[test]
    fn detached_fields_are_visible_by_exact_id_and_never_counted() {
        with_test_heap(|heap, counts| {
            let owner = heap.alloc(0, &[]);
            let target = heap.alloc(0, &[]);
            let edge = Val::object(target);
            heap.allocated_set(target, 9, edge);
            assert_eq!(heap.allocated_get(owner, 5), Some(Val::num(20.0)));
            assert_eq!(heap.allocated_own(owner, 5), None);
            heap.allocated_set(owner, 5, edge);
            assert_eq!(counts.borrow().object(target), 2);
            heap.tombstone(owner);
            assert_eq!(counts.borrow().object(target), 1);
            assert_eq!(heap.allocated_get(owner, 5), None);
            assert_eq!(heap.allocated_set(owner, 5, edge), None);
            assert_eq!(heap.allocated_set(owner, 5, Val::null()), Some(edge));
            assert_eq!(heap.allocated_own(owner, 5), Some(Val::null()));
            assert_eq!(heap.allocated_set(owner, 5, edge), Some(Val::null()));
            assert_eq!(heap.get(owner, 5), None);
            assert_eq!(heap.allocated_get(owner, 5), Some(edge));
            assert_eq!(heap.allocated_set(u32::MAX, 5, edge), None);
            heap.replace(owner, 0, &[]);
            assert_eq!(heap.allocated_own(owner, 5), None);
            assert_eq!(counts.borrow().object(target), 1);
        });
    }

    #[test]
    fn allocated_creation_serial_survives_deletion_and_changes_on_replacement() {
        with_test_heap(|heap, _| {
            let id = heap.alloc(0, &[]);
            let reserved = heap.alloc(DELETED_CLASS, &[]);
            assert_eq!(heap.allocated_created_seq(id), Some(17));
            heap.tombstone(id);
            assert_eq!(heap.created_seq(id), 0);
            assert_eq!(heap.allocated_class(id), Some(DELETED_CLASS));
            assert_eq!(heap.allocated_created_seq(id), Some(17));
            assert_eq!(heap.allocated_created_seq(reserved), Some(0));
            assert_eq!(heap.allocated_created_seq(heap.arena_len()), None);
            assert_eq!(heap.allocated_class(heap.arena_len()), None);
            assert!(heap.arena_capacity() >= 1);
            heap.replace(id, 0, &[]);
            assert_eq!(heap.allocated_created_seq(id), Some(18));
        });
    }

    #[test]
    fn fresh_constructor_row_is_addressable_before_its_zero_transition() {
        with_test_heap(|heap, counts| {
            let before = counts.borrow().candidate_seq();
            let id = heap.alloc_for_constructor(0, &[(4, Val::num(42.0))]);
            assert_eq!(heap.class_of(id), Some(0));
            assert_eq!(heap.own(id, 4), Some(Val::num(42.0)));
            assert_eq!(counts.borrow().candidate_seq(), before);
            counted::candidate(counts, Val::object(id));
            assert!(counts.borrow().candidate_seq() > before);
        });
    }

    #[test]
    fn object_churn_returns_payload_blocks_and_keeps_old_handles_dead() {
        with_test_heap(|heap, _| {
            let keeper = heap.alloc(0, &[(4, Val::num(42.0))]);
            let mut old = Vec::new();
            for _ in 0..8 {
                let ids: Vec<_> = (0..4096).map(|_| heap.alloc(0, &[])).collect();
                let first_serial = heap.created_seq(ids[0]);
                let last = *ids.last().unwrap();
                heap.set(last, 4, Val::num(21.0));
                for &id in &ids[..ids.len() - 1] { heap.tombstone(id); }
                // Removing the first row moves the tail. Reads and writes must
                // still reach its original handle, including across blocks.
                assert_eq!(heap.own(last, 4), Some(Val::num(21.0)));
                heap.tombstone(last);
                for &id in &[ids[0], last] {
                    assert_eq!(heap.allocated_created_seq(id), Some(first_serial + id - ids[0]));
                    old.push(id);
                }
                assert_eq!(heap.own(keeper, 4), Some(Val::num(42.0)));
                assert!(heap.arena_capacity() <= 512);
                assert!(heap.arena_history_bytes() < 128);
            }
            let fresh = heap.alloc(0, &[(4, Val::num(7.0))]);
            for stale in old {
                assert!(!heap.exists(stale));
                assert_eq!(heap.set(stale, 4, Val::null()), None);
            }
            assert_eq!(heap.own(fresh, 4), Some(Val::num(7.0)));
        });
    }

    #[test]
    fn packed_rows_preserve_reserved_ids_replacements_and_detached_tombstones() {
        with_test_heap(|heap, _| {
            let a = heap.alloc(0, &[]);
            let icon = heap.alloc(DELETED_CLASS, &[]);
            let b = heap.alloc(0, &[]);
            let c = heap.alloc(0, &[]);
            heap.replace(b, 0, &[(7, Val::num(1.0))]);
            let new_b = heap.created_seq(b);
            heap.tombstone(a);
            heap.tombstone(b);
            heap.allocated_set(a, 5, Val::num(8.0));
            heap.tombstone(c);
            assert_eq!(heap.allocated_own(a, 5), Some(Val::num(8.0)));
            assert_eq!(heap.allocated_created_seq(a), Some(17));
            assert_eq!(heap.allocated_created_seq(icon), Some(0));
            assert_eq!(heap.allocated_created_seq(c), Some(19));
            assert_eq!(heap.allocated_created_seq(b), Some(new_b));
            assert_eq!(heap.allocated_created_seq(c + 1), None);
        });
    }

    #[test]
    fn heap_lifecycle_balances_fields_and_preserves_arena_identity() {
        let arena = PhaseCell::default();
        let counts = RefCell::new(RefCounts::default());
        let next = Cell::new(17);
        let tags = [0x20, 0x0a, 0x0b, 0x09];
        let appearance = DirSet::new(0, &[], &[]);
        let defaults = [vec![(9, Val { tag: 0x3e, data: 1 })]];
        let heap = Heap {
            world: None,
            bindings: &Bindings::default(),
            tiles: None,
            objects: &arena,
            tags: &tags,
            appearance: &appearance,
            defaults: &defaults,
            loc: 42,
            counts: &counts,
            next_creation: &next,
        };
        let area = heap.alloc(2, &[]);
        let datum = heap.alloc(0, &[]);
        let edge = Val::object(datum);
        let list = Val { tag: 0x28, data: 3 };
        let turf = heap.alloc(1, &[(42, Val::object(area)), (5, edge)]);
        assert_eq!(heap.created_seq(turf), 19);
        assert_eq!(heap.get(datum, 9), Some(Val { tag: 0x0a, data: 1 }));
        assert_eq!(counts.borrow().object(area), 0);
        assert_eq!(counts.borrow().object(datum), 1);
        assert_eq!(heap.set(datum, 9, Val::null()), None);
        assert_eq!(heap.get(datum, 9), Some(Val::null()));
        assert_eq!(heap.unset(datum, 9), Some(Val::null()));
        assert_eq!(heap.get(datum, 9), Some(Val { tag: 0x0a, data: 1 }));

        let old_loc = heap.set_untracked(turf, 42, edge);
        assert_eq!(old_loc, Some(Val::object(area)));
        assert_eq!(heap.loc_of(turf), Some(datum));
        assert_eq!(heap.unset(turf, 42), Some(edge));
        assert_eq!(counts.borrow().object(datum), 1);
        assert_eq!(heap.set(turf, 5, list), Some(edge));
        assert_eq!(counts.borrow().object(datum), 0);
        assert_eq!(counts.borrow().list(3), 1);

        heap.replace(
            turf,
            3,
            &[
                (42, Val::object(area)),
                (8, edge),
                (3, edge),
                (7, list),
                (2, edge),
                (1, edge),
                (2, Val::null()),
            ],
        );
        assert_eq!(heap.created_seq(turf), 20);
        assert_eq!(heap.kind_of(turf), 0x09);
        assert_eq!(counts.borrow().object(area), 1);
        assert_eq!(counts.borrow().object(datum), 3);
        assert_eq!(counts.borrow().list(3), 1);
        let mut fields = vec![(999, Val::null())];
        heap.own_fields(turf, &mut fields);
        assert_eq!(
            fields.iter().map(|p| p.0).collect::<Vec<_>>(),
            [1, 2, 3, 7, 8, 42]
        );
        assert_eq!(heap.unset(turf, 3), Some(edge));
        assert_eq!(heap.unset(turf, 3), None);
        assert_eq!(heap.own_len(turf), 5);
        heap.clear(turf);
        assert_eq!(heap.own_len(turf), 0);
        assert_eq!(counts.borrow().object(area), 0);
        assert_eq!(counts.borrow().object(datum), 0);
        assert_eq!(counts.borrow().list(3), 0);

        heap.set(turf, 1, edge);
        heap.tombstone(turf);
        heap.tombstone(turf);
        assert_eq!(counts.borrow().object(datum), 0);
        assert!(!heap.exists(turf));
        assert_eq!(heap.class_of(turf), None);
        assert_eq!(heap.kind_of(turf), 0);
        assert_eq!(heap.get(turf, 1), None);
        assert_eq!(heap.set(turf, 1, edge), None);
        heap.own_fields(u32::MAX, &mut fields);
        assert!(fields.is_empty());
        let mut seen = Vec::new();
        heap.for_each(&mut |id, class| {
            seen.push((id, class));
            heap.alloc(0, &[]);
        });
        assert_eq!(seen, [(area, 2), (datum, 0)]);
        assert_eq!(heap.arena_len(), 5);
        let hole = heap.alloc(DELETED_CLASS, &[]);
        assert!(!heap.exists(hole));
        assert_eq!(heap.created_seq(hole), 0);
        heap.replace(hole, super::super::BUILTIN_CLIENT_CLASS, &[]);
        assert!(heap.exists(hole));
        assert_eq!(heap.kind_of(hole), 0x20);
        // Only `area` (tag 0x0b) remains live as an atom; `datum`, `hole` (client), and the two
        // extra datums created in `for_each` have tag 0x20.
        assert_eq!(heap.live_atom_count(), 1);
        let obj = heap.alloc_for_constructor(3, &[]);
        assert_eq!(heap.live_atom_count(), 2);
        heap.replace(obj, 0, &[]);
        assert_eq!(heap.live_atom_count(), 1);
        heap.replace(obj, 1, &[]);
        assert_eq!(heap.live_atom_count(), 2);
        heap.tombstone(obj);
        heap.tombstone(obj);
        assert_eq!(heap.live_atom_count(), 1);
        heap.replace(obj, 3, &[]);
        assert_eq!(heap.live_atom_count(), 2);
        heap.replace(obj, DELETED_CLASS, &[]);
        assert_eq!(heap.live_atom_count(), 1);
    }

    #[test]
    fn field_entries_preserve_sorted_order_and_exhaustion() {
        for count in 0..10 {
            let mut fields = Fields::default();
            for id in (0..count).rev() {
                fields.insert(id, Val::num(id as f32));
            }
            let mut entries = fields.entries();
            for id in 0..count {
                assert_eq!(entries.len(), (count - id) as usize);
                let (key, value) = entries.next().unwrap();
                assert_eq!(key, id);
                assert_eq!(value.as_f32(), id as f32);
            }
            assert_eq!(entries.len(), 0);
            assert!(entries.next().is_none());
            assert!(entries.next().is_none());
            fields.reset();
            assert!(fields.entries().next().is_none());
        }
    }
}
