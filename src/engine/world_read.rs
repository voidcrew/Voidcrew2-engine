//! The S5 worker interface. Every reference in it is an ordinary Sync slice
//! or table, projected on the VM thread while its source is reserved.
#![allow(dead_code)] // The production caller is the S6 tick window.
use super::phase::{FrozenCell, FrozenToken, World};
use super::vars::{ColumnId, FrozenBindings};
use crate::engine::tiles::{FrozenTiles, TileInfo, is_tile, tile_id, tile_xyz};
use crate::runtime::{
    BUILTIN_CLIENT_CLASS, CLIENT_BUILTIN_VARS_TAG, Coords, DELETED_CLASS, FrozenLists, ObjectArena,
    Val, VarProxy, Vector, VisIndex, VisSide, WorldState, class_default_value,
};
use std::collections::HashMap;

pub(crate) struct ClassTables<'a> {
    pub(crate) defaults: &'a [Vec<(u32, Val)>],
    pub(crate) list_defaults: &'a [Vec<(u32, u32)>],
    pub(crate) parents: &'a [u32],
    pub(crate) tags: &'a [u8],
    pub(crate) declared_vars: &'a [Vec<u32>],
    pub(crate) builtin_vars: &'a HashMap<u8, Vec<u32>>,
    client_classes: &'a [bool],
    image_classes: &'a [bool],
}

impl ClassTables<'_> {
    /// Class declarations followed by the built-ins omitted from that row.
    /// The VM can materialize these names as a DM list and register a vars memo.
    pub(crate) fn var_names(&self, class: u32) -> impl Iterator<Item = u32> + '_ {
        let idx = class as usize;
        let tag = if class == BUILTIN_CLIENT_CLASS || self.client_classes.get(idx) == Some(&true) {
            CLIENT_BUILTIN_VARS_TAG
        } else if self.image_classes.get(idx) == Some(&true) {
            crate::runtime::IMAGE_PATH
        } else {
            self.tags.get(idx).copied().unwrap_or(0x20)
        };
        let declared = self.declared_vars.get(idx).map_or(&[][..], Vec::as_slice);
        let builtin = self.builtin_vars.get(&tag).map_or(&[][..], Vec::as_slice);
        declared
            .iter()
            .enumerate()
            .filter(|(i, f)| !declared[..*i].contains(f))
            .map(|(_, &f)| f)
            .chain(
                builtin
                    .iter()
                    .enumerate()
                    .filter(|(i, f)| !declared.contains(f) && !builtin[..*i].contains(f))
                    .map(|(_, &f)| f),
            )
    }
}

pub(crate) struct WorldRead<'a> {
    token: &'a FrozenToken,
    objects: FrozenCell<'a, ObjectArena>,
    lists: FrozenLists<'a>,
    globals: FrozenCell<'a, Vec<Val>>,
    vectors: &'a [Vector],
    classes: ClassTables<'a>,
    tag_index: &'a HashMap<String, std::collections::BTreeSet<u32>>,
    static_text: &'a [String],
    dynamic_text: &'a crate::runtime::strings::StringPool,
    dimensions: Coords,
    turfs: &'a [u32],
    coordinates: &'a HashMap<u32, Coords>,
    members: &'a HashMap<u32, Vec<u32>>,
    atom_views: &'a HashMap<u32, (u32, u8)>,
    vis: &'a VisIndex,
    proxies: &'a HashMap<u32, VarProxy>,
    world_vars: &'a [u32],
    initial_fields: &'a HashMap<u32, Val>,
    dynamic_fields: &'a HashMap<u32, Val>,
    global_vars: &'a [(u32, usize, u32)],
    bindings: FrozenBindings<'a>,
    tiles: Option<FrozenTiles<'a>>,
    loc: u32,
    tile_size: (u16, u16),
}

impl World {
    /// Only the creating VM thread may enter. No VM borrow may straddle the
    /// boundary. Unwinding drops all reservations before the window closes.
    pub(crate) fn freeze<R>(&self, run: impl FnOnce(&FrozenToken, &WorldRead<'_>) -> R) -> R {
        self.window(|world, token| {
            world.assert_idle();
            let objects = world.objects.reserve(token);
            let globals = world.globals.reserve(token);
            let vectors = world.vectors.reserve(token);
            let dynamic_fields = world.dynamic_fields.reserve(token);
            let _assoc_only = world.assoc_only.reserve(token);
            let _pos_index = world.pos_index.reserve(token);
            let grid = world.grid.reserve(token);
            let contents = world.contents.reserve(token);
            let strings = world.dyn_strings.reserve(token);
            let proxies = world.vars_proxies.reserve(token);
            let grid = grid.read(token);
            let contents = contents.read(token);
            world.with_frozen_lists(token, |lists| {
                world.bindings.with_frozen(token, |bindings| {
                    world.with_frozen_tiles(token, bindings, |tiles| {
                        run(
                            token,
                            &WorldRead {
                                token,
                                objects: objects.frozen(),
                                lists,
                                globals: globals.frozen(),
                                vectors: vectors.read(token),
                                bindings,
                                tiles,
                                classes: ClassTables {
                                    defaults: &world.class_defaults,
                                    list_defaults: &world.class_list_defaults,
                                    parents: &world.class_parents,
                                    tags: &world.class_tags,
                                    declared_vars: &world.class_var_order,
                                    builtin_vars: &world.builtin_var_ids,
                                    client_classes: world.dir_set.client_class_flags(),
                                    image_classes: world.dir_set.image_class_flags(),
                                },
                                tag_index: &world.tag_index.borrow(),
                                static_text: &world.strings,
                                dynamic_text: strings.read(token),
                                dimensions: grid.dimensions,
                                turfs: &grid.turfs,
                                coordinates: &grid.positions.arena,
                                members: contents.membership(),
                                vis: &contents.vis,
                                atom_views: contents.atom_views_by_list(),
                                proxies: proxies.read(token),
                                world_vars: &world.world_var_ids,
                                initial_fields: &world.initial_fields,
                                dynamic_fields: dynamic_fields.read(token),
                                global_vars: &world.global_vars.entries,
                                loc: world.loc_id_spatial,
                                tile_size: (world.tile_w, world.tile_h),
                            },
                        )
                    })
                })
            })
        })
    }
}

impl WorldState {
    fn with_frozen_tiles<R>(
        &self,
        token: &FrozenToken,
        bindings: FrozenBindings<'_>,
        read: impl FnOnce(Option<FrozenTiles<'_>>) -> R,
    ) -> R {
        let Some(map) = &self.tiles else {
            return read(None);
        };
        if std::rc::Rc::ptr_eq(&map.bindings, &self.bindings) {
            map.with_frozen(token, bindings, |tiles| read(Some(tiles)))
        } else {
            map.bindings.with_frozen(token, |b| {
                map.with_frozen(token, b, |tiles| read(Some(tiles)))
            })
        }
    }

    // Direct Cell values have no outstanding guard. The stores below are VM-only.
    // The worker-visible PhaseCells are reserved separately for the whole window.
    fn assert_idle(&self) {
        drop(self.mutations.borrow_mut());
        drop(self.mutation_index.borrow_mut());
        drop(self.tag_index.borrow_mut());
        drop(self.ref_counts.borrow_mut());
        self.filters.assert_idle();
        self.animations.assert_idle();
        self.byondapi.assert_idle();
        self.lent_ids.assert_idle();
        self.dir_set.assert_idle();
        if let Some(profile) = &self.region_profile {
            profile.assert_idle();
        }
    }
}

impl WorldRead<'_> {
    pub(crate) fn classes(&self) -> &ClassTables<'_> {
        self.token.check();
        &self.classes
    }
    pub(crate) fn lists(&self) -> &FrozenLists<'_> {
        self.token.check();
        &self.lists
    }
    pub(crate) fn globals(&self) -> &[Val] {
        self.globals.read(self.token)
    }
    pub(crate) fn vectors(&self) -> &[Vector] {
        self.token.check();
        self.vectors
    }
    pub(crate) fn world_vars(&self) -> &[u32] {
        self.token.check();
        self.world_vars
    }
    pub(crate) fn global_vars(&self) -> &[(u32, usize, u32)] {
        self.token.check();
        self.global_vars
    }
    /// Physical world overrides and DMB initial fields. Clock and CPU variables
    /// have VM-computed values outside this storage.
    pub(crate) fn stored_world_field(&self, field: u32) -> Option<Val> {
        self.token.check();
        self.dynamic_fields
            .get(&field)
            .or_else(|| self.initial_fields.get(&field))
            .copied()
    }
    pub(crate) fn vars_proxy(&self, list: u32) -> Option<VarProxy> {
        self.token.check();
        self.proxies.get(&list).copied()
    }

    pub(crate) fn arena_len(&self) -> usize {
        self.objects.read(self.token).len()
    }

    pub(crate) fn value_page_counts(&self) -> (usize, usize) {
        let page = crate::runtime::reclaim::FIELD_PAGE_SIZE;
        (self.arena_len().div_ceil(page), self.tiles.as_ref().map_or_else(
            || self.tile_slots().div_ceil(page), FrozenTiles::value_page_count))
    }

    pub(crate) fn value_page(&self, tile: bool, page: usize) -> Option<(&std::sync::Mutex<crate::runtime::reclaim::FieldPage>, u32)> {
        if tile { self.tiles.as_ref()?.value_page(page) }
        else { Some((self.objects.read(self.token).value_pages.get(page)?, self.bindings.generation)) }
    }

    pub(crate) fn value_page_fields(&self, tile: bool, page: usize, mut visit: impl FnMut(u32, Val)) {
        if tile && let Some(tiles) = &self.tiles {
            tiles.value_page_fields(page, self.loc, visit);
            return;
        }
        let size = crate::runtime::reclaim::FIELD_PAGE_SIZE;
        let first = page * size;
        if tile {
            for i in first..(first + size).min(self.tile_slots()) {
                if let Some(id) = self.tile_slot(i) { self.own_fields(id, &mut visit); }
            }
        } else if !self.objects.read(self.token).value_page_empty(page) {
            for i in first..(first + size).min(self.arena_len()) {
                self.allocated_arena_fields(i as u32, &mut visit);
            }
        }
    }

    /// Physical coordinate range, including unoccupied map positions.
    pub(crate) fn tile_slots(&self) -> usize {
        self.token.check();
        self.tiles
            .as_ref()
            .map_or(self.turfs.len(), FrozenTiles::len)
    }

    pub(crate) fn tile_slot(&self, index: usize) -> Option<u32> {
        self.token.check();
        match &self.tiles {
            Some(tiles) => tiles.id_at(index),
            None => self.turfs.get(index).copied().filter(|&id| id != u32::MAX),
        }
    }

    pub(crate) fn objects(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.token.check();
        self.objects
            .read(self.token)
            .entries()
            .filter(|(_, s)| s.class_id != DELETED_CLASS)
            .map(|(id, s)| (id as u32, s.class_id))
    }

    pub(crate) fn class_of(&self, id: u32) -> Option<u32> {
        self.token.check();
        if is_tile(id) {
            return self.tile(id).map(|t| t.class);
        }
        self.objects
            .read(self.token)
            .get(id as usize)
            .map(|s| s.class_id)
            .filter(|&c| c != DELETED_CLASS)
    }

    pub(crate) fn own(&self, id: u32, field: u32) -> Option<Val> {
        self.token.check();
        if is_tile(id) {
            return self.tiles?.own(id, field, self.loc);
        }
        let slot = self.objects.read(self.token).get(id as usize)?;
        if slot.class_id == DELETED_CLASS {
            return None;
        }
        let stored = slot.stored_fields();
        if let Some(m) = self.bindings.member(slot.class_id, field) {
            self.bindings
                .own(id, m)
                .or_else(|| stored.get(&m.field).copied())
        } else {
            stored.get(&field).copied()
        }
    }

    pub(crate) fn field(&self, id: u32, field: u32) -> Option<Val> {
        self.token.check();
        self.own(id, field).or_else(|| {
            let class = self.class_of(id)?;
            if let Some(m) = self.bindings.member(class, field) {
                if m.default.is_some() || !is_tile(id) {
                    return m.default;
                }
            }
            class_default_value(self.classes.defaults, self.classes.tags, class, field)
        })
    }

    /// Positions of an already stored list (including an inherited shared
    /// default). Missing lazy overlays, verbs, filters and group read empty.
    /// Only the frozen-read tests use it since level path left the main line.
    #[cfg(test)]
    pub(crate) fn list_field(&self, id: u32, field: u32) -> &[Val] {
        self.field(id, field)
            .filter(|v| v.tag == 0x28)
            .and_then(|v| self.lists.positions(v.data))
            .unwrap_or_default()
    }

    pub(crate) fn loc(&self, id: u32) -> Option<u32> {
        self.own(id, self.loc)
            .filter(|v| v.tag == 0x29)
            .map(|v| v.data)
    }

    pub(crate) fn own_fields(&self, id: u32, mut visit: impl FnMut(u32, Val)) {
        let Some(class) = self.class_of(id) else {
            return;
        };
        if is_tile(id) {
            if let Some(tiles) = self.tiles {
                tiles.fields(id, self.loc, visit);
            }
        } else {
            for (f, v) in self.objects.read(self.token).get(id as usize).expect("live arena slot")
                .stored_fields()
                .entries()
            {
                visit(f, v);
            }
            self.bindings.entries(id, class, visit);
        }
    }

    /// Physical arena data for the wire HUD digest. Reserved and tombstoned
    /// slots preserve their header and can still have detached own fields.
    pub(crate) fn allocated_arena_fields(
        &self, id: u32, mut visit: impl FnMut(u32, Val),
    ) -> Option<(u32, u32)> {
        debug_assert!(!is_tile(id));
        let slot = self.objects.read(self.token).get(id as usize)?;
        for (field, value) in slot.stored_fields().entries() {
            visit(field, value);
        }
        self.bindings.entries(id, slot.class_id, visit);
        Some((slot.class_id, slot.created))
    }

    pub(crate) fn dimensions(&self) -> Coords {
        self.token.check();
        self.dimensions
    }

    pub(crate) fn coordinates(&self, id: u32) -> Option<Coords> {
        self.token.check();
        if !is_tile(id) {
            return self.coordinates.get(&id).copied();
        }
        self.tile(id)?;
        let (x, y, z) = tile_xyz(id);
        Some((x.into(), y.into(), z.into()))
    }

    /// Visit the movable's occupied locations without building its DM locs list.
    pub(crate) fn visit_locs(&self, atom: u32, mut visit: impl FnMut(u32)) {
        let Some(loc) = self.loc(atom) else { return };
        let class = self.class_of(loc);
        if class.and_then(|c| self.classes.tags.get(c as usize)) == Some(&0x0a)
            && let Some(pos) = self.coordinates(loc)
        {
            let num = |name: &str, default| {
                self.find_string(name)
                    .and_then(|field| self.field(atom, field))
                    .filter(|v| v.tag == 0x2a)
                    .map_or(default, |v| v.as_f32())
            };
            let cells = crate::runtime::bound_cells(pos, self.tile_size, self.dimensions(), num);
            let mut any = false;
            for (x, y, z) in cells {
                if let Some(turf) = self.turf_at(x, y, z) {
                    visit(turf);
                    any = true;
                }
            }
            if any {
                return;
            }
        }
        visit(loc);
    }

    /// The area position is the first member turf in grid order. The serial
    /// implementation memoizes this result on a miss.
    pub(crate) fn area_coordinates(&self, area: u32) -> Option<Coords> {
        if self.tiles.is_some() {
            return self
                .area_tiles(area)
                .next()
                .and_then(|id| self.coordinates(id));
        }
        self.coordinates(area).or_else(|| {
            let (w, h, _) = self.dimensions();
            if w <= 0 || h <= 0 {
                return None;
            }
            let i = self
                .turfs
                .iter()
                .position(|&id| self.loc(id) == Some(area))?;
            let (w, h) = (w as usize, h as usize);
            Some((
                (i % w) as i32 + 1,
                (i / w % h) as i32 + 1,
                (i / w / h) as i32 + 1,
            ))
        })
    }

    pub(crate) fn turf_at(&self, x: i32, y: i32, z: i32) -> Option<u32> {
        let (w, h, d) = self.dimensions();
        if !(1..=w).contains(&x) || !(1..=h).contains(&y) || !(1..=d).contains(&z) {
            return None;
        }
        if self.tiles.is_some() {
            let id = tile_id(x as u16, y as u16, z as u16);
            return self.tile(id).map(|_| id);
        }
        let index =
            ((z - 1) as usize * h as usize + (y - 1) as usize) * w as usize + (x - 1) as usize;
        self.turfs.get(index).copied().filter(|&id| id != u32::MAX)
    }

    /// Includes empty coordinates. tile() returns None for a deleted cell.
    pub(crate) fn tile_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.token.check();
        self.tiles.iter().flat_map(FrozenTiles::ids)
    }
    pub(crate) fn tile(&self, id: u32) -> Option<TileInfo> {
        self.token.check();
        self.tiles?.tile(id)
    }
    pub(crate) fn column_id(&self, name: &str) -> Option<ColumnId> {
        self.token.check();
        self.bindings.column(name)
    }
    pub(crate) fn tile_column(&self, id: u32, column: ColumnId) -> Option<Val> {
        self.token.check();
        self.tiles?.column(id, column)
    }

    /// Direct materialized membership in insertion order. Coordinate turfs
    /// belonging to an area are stored in tile palettes and enumerated below.
    pub(crate) fn contents(&self, loc: u32) -> &[u32] {
        self.token.check();
        self.members.get(&loc).map_or(&[], Vec::as_slice)
    }
    pub(crate) fn area_tiles(&self, area: u32) -> impl Iterator<Item = u32> + '_ {
        self.tile_ids()
            .filter(move |&id| self.tile(id).is_some_and(|t| t.area == Some(area)))
    }
    /// Sequence used by DM when merging mapped turfs into an area's contents.
    pub(crate) fn area_arrival(&self, tile: u32) -> Option<u64> {
        self.token.check();
        self.tiles?.arrival(tile)
    }

    pub(crate) fn area_of_view(&self, list: u32) -> Option<u32> {
        self.token.check();
        self.atom_views.get(&list).and_then(|&(owner, kind)| (kind == 0x0b).then_some(owner))
    }
    pub(crate) fn visual_members(&self, object: u32, side: VisSide) -> &[Val] {
        self.token.check();
        let list = match side {
            VisSide::Contents => self.vis.contents_list(object),
            VisSide::Locs => self.vis.locs_list(object),
        };
        list.and_then(|id| self.lists.positions(id))
            .unwrap_or_default()
    }

    pub(crate) fn dmb_strings(&self) -> &[String] {
        self.token.check();
        self.static_text
    }
    pub(crate) fn string(&self, id: u32) -> Option<std::borrow::Cow<'_, str>> {
        self.token.check();
        let i = id as usize;
        self.static_text.get(i).map(|text| std::borrow::Cow::Borrowed(text.as_str()))
            .or_else(|| self.dynamic_text.get(i.checked_sub(self.static_text.len())?))
    }
    /// All static IDs for a spelling, including duplicate entries in a DMB.
    /// A dynamic-only spelling has one ID. No static-name index is initialized.
    pub(crate) fn string_ids<'r>(&'r self, text: &'r str) -> impl Iterator<Item = u32> + 'r {
        self.token.check();
        let existing = self.dynamic_text.find(self.static_text, text).filter(|&id| {
            id as usize >= self.static_text.len() && !self.static_text.iter().any(|s| s == text)
        });
        self.static_text
            .iter()
            .enumerate()
            .filter(move |(_, s)| *s == text)
            .map(|(i, _)| i as u32)
            .chain(existing)
    }

    pub(crate) fn locate_by_tag(&self, tag: &str) -> Option<u32> {
        self.token.check();
        self.tag_index.get(tag)?.first().copied()
    }

    /// Existing decoded text IDs only. Cold DMB lookup preserves first-match order.
    pub(crate) fn find_string(&self, text: &str) -> Option<u32> {
        self.token.check();
        self.dynamic_text.find(self.static_text, text).or_else(|| {
            self.static_text
                .iter()
                .position(|s| s == text)
                .map(|i| i as u32)
        })
    }
}
