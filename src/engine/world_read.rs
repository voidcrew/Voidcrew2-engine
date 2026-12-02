//! The S5 worker interface. Every reference in it is an ordinary Sync slice
//! or table, projected on the VM thread while its source is reserved.
#![allow(dead_code)] // The production caller is the S6 tick window.
use super::phase::{FrozenToken, World};
use super::vars::{ColumnId, FrozenBindings};
use crate::engine::tiles::{FrozenTiles, TileInfo, is_tile, tile_id, tile_xyz};
use crate::runtime::{
    BUILTIN_CLIENT_CLASS, CLIENT_BUILTIN_VARS_TAG, Coords, DELETED_CLASS, FrozenLists,
    ObjSlot, Val, VarProxy, Vector, VisIndex, VisSide, WorldState, class_default_value,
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
}

impl ClassTables<'_> {
    /// Class declarations followed by the built-ins omitted from that row.
    /// The VM can materialize these names as a DM list and register a vars memo.
    pub(crate) fn var_names(&self, class: u32) -> impl Iterator<Item = u32> + '_ {
        let idx = class as usize;
        let tag = if class == BUILTIN_CLIENT_CLASS || self.client_classes.get(idx) == Some(&true) {
            CLIENT_BUILTIN_VARS_TAG
        } else {
            self.tags.get(idx).copied().unwrap_or(0x20)
        };
        let declared = self.declared_vars.get(idx).map_or(&[][..], Vec::as_slice);
        let builtin = self.builtin_vars.get(&tag).map_or(&[][..], Vec::as_slice);
        declared.iter().enumerate().filter(|(i, f)| !declared[..*i].contains(f)).map(|(_, &f)| f)
            .chain(builtin.iter().enumerate()
                .filter(|(i, f)| !declared.contains(f) && !builtin[..*i].contains(f)).map(|(_, &f)| f))
    }
}

pub(crate) struct WorldRead<'a> {
    token: &'a FrozenToken,
    objects: &'a [ObjSlot],
    lists: FrozenLists<'a>,
    globals: &'a [Val],
    vectors: &'a [Vector],
    classes: ClassTables<'a>,
    static_text: &'a [String],
    dynamic_text: &'a [String],
    intern: &'a HashMap<String, u32>,
    dimensions: Coords,
    turfs: &'a [u32],
    coordinates: &'a HashMap<u32, Coords>,
    members: &'a HashMap<u32, Vec<u32>>,
    area_views: &'a HashMap<u32, u32>,
    vis: &'a VisIndex,
    proxies: &'a HashMap<u32, VarProxy>,
    world_vars: &'a [u32],
    global_vars: &'a [(u32, usize, u32)],
    bindings: FrozenBindings<'a>,
    tiles: Option<FrozenTiles<'a>>,
    loc: u32,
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
            let grid = world.grid.reserve(token);
            let contents = world.contents.reserve(token);
            let strings = world.dyn_strings.reserve(token);
            let intern = world.intern.reserve(token);
            let proxies = world.vars_proxies.reserve(token);
            let grid = grid.read(token);
            let contents = contents.read(token);
            world.with_frozen_lists(token, |lists| world.bindings.with_frozen(token, |bindings| {
                world.with_frozen_tiles(token, bindings, |tiles| run(token, &WorldRead {
                    token, objects: objects.read(token), lists, globals: globals.read(token),
                    vectors: vectors.read(token), bindings, tiles,
                    classes: ClassTables {
                        defaults: &world.class_defaults, list_defaults: &world.class_list_defaults,
                        parents: &world.class_parents, tags: &world.class_tags,
                        declared_vars: &world.class_var_order, builtin_vars: &world.builtin_var_ids,
                        client_classes: world.dir_set.client_class_flags(),
                    },
                    static_text: &world.strings, dynamic_text: strings.read(token), intern: intern.read(token),
                    dimensions: grid.dimensions, turfs: &grid.turfs, coordinates: &grid.positions.arena,
                    members: contents.membership(), vis: &contents.vis, area_views: contents.area_views_by_list(),
                    proxies: proxies.read(token), world_vars: &world.world_var_ids,
                    global_vars: &world.global_vars.entries, loc: world.loc_id_spatial,
                }))
            }))
        })
    }
}

impl WorldState {
    fn with_frozen_tiles<R>(&self, token: &FrozenToken, bindings: FrozenBindings<'_>,
        read: impl FnOnce(Option<FrozenTiles<'_>>) -> R) -> R {
        let Some(map) = &self.tiles else { return read(None) };
        if std::rc::Rc::ptr_eq(&map.bindings, &self.bindings) {
            map.with_frozen(token, bindings, |tiles| read(Some(tiles)))
        } else {
            map.bindings.with_frozen(token, |b| map.with_frozen(token, b, |tiles| read(Some(tiles))))
        }
    }

    // Direct Cell values have no outstanding guard. The stores below are VM-only.
    // The worker-visible PhaseCells are reserved separately for the whole window.
    fn assert_idle(&self) {
        drop(self.mutations.borrow_mut());
        drop(self.mutation_index.borrow_mut());
        drop(self.tag_cache.borrow_mut());
        drop(self.ref_counts.borrow_mut());
        drop(self.dynamic_fields.borrow_mut());
        drop(self.assoc_only.borrow_mut());
        self.filters.assert_idle();
        self.animations.assert_idle();
        self.byondapi.assert_idle();
        self.lent_ids.assert_idle();
        self.dir_set.assert_idle();
        if let Some(profile) = &self.region_profile { profile.assert_idle(); }
    }
}

impl WorldRead<'_> {
    pub(crate) fn classes(&self) -> &ClassTables<'_> { self.token.check(); &self.classes }
    pub(crate) fn lists(&self) -> &FrozenLists<'_> { self.token.check(); &self.lists }
    pub(crate) fn globals(&self) -> &[Val] { self.token.check(); self.globals }
    pub(crate) fn vectors(&self) -> &[Vector] { self.token.check(); self.vectors }
    pub(crate) fn world_vars(&self) -> &[u32] { self.token.check(); self.world_vars }
    pub(crate) fn global_vars(&self) -> &[(u32, usize, u32)] { self.token.check(); self.global_vars }
    pub(crate) fn vars_proxy(&self, list: u32) -> Option<VarProxy> {
        self.token.check();
        self.proxies.get(&list).copied()
    }

    pub(crate) fn objects(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.token.check();
        self.objects.iter().enumerate().filter(|(_, s)| s.class_id != DELETED_CLASS)
            .map(|(id, s)| (id as u32, s.class_id))
    }

    pub(crate) fn class_of(&self, id: u32) -> Option<u32> {
        self.token.check();
        if is_tile(id) { return self.tile(id).map(|t| t.class); }
        self.objects.get(id as usize).map(|s| s.class_id).filter(|&c| c != DELETED_CLASS)
    }

    pub(crate) fn field(&self, id: u32, field: u32) -> Option<Val> {
        let class = self.class_of(id)?;
        let member = self.bindings.member(class, field);
        let default = || class_default_value(self.classes.defaults, self.classes.tags, class, field);
        if is_tile(id) {
            return self.tiles?.own(id, field, self.loc).or_else(|| member.and_then(|m| m.default)).or_else(default);
        }
        let stored = self.objects[id as usize].stored_fields();
        if let Some(m) = member {
            self.bindings.own(id, m).or_else(|| stored.get(&m.field).copied()).or(m.default)
        } else {
            stored.get(&field).copied().or_else(default)
        }
    }

    pub(crate) fn own_fields(&self, id: u32, mut visit: impl FnMut(u32, Val)) {
        let Some(class) = self.class_of(id) else { return };
        if is_tile(id) {
            if let Some(tiles) = self.tiles { tiles.fields(id, self.loc, visit); }
        } else {
            for (f, v) in self.objects[id as usize].stored_fields().entries() { visit(f, v); }
            self.bindings.entries(id, class, visit);
        }
    }

    pub(crate) fn dimensions(&self) -> Coords { self.token.check(); self.dimensions }

    pub(crate) fn coordinates(&self, id: u32) -> Option<Coords> {
        self.token.check();
        if !is_tile(id) { return self.coordinates.get(&id).copied(); }
        self.tile(id)?;
        let (x, y, z) = tile_xyz(id);
        Some((x.into(), y.into(), z.into()))
    }

    pub(crate) fn turf_at(&self, x: i32, y: i32, z: i32) -> Option<u32> {
        let (w, h, d) = self.dimensions();
        if !(1..=w).contains(&x) || !(1..=h).contains(&y) || !(1..=d).contains(&z) { return None; }
        if self.tiles.is_some() {
            let id = tile_id(x as u16, y as u16, z as u16);
            return self.tile(id).map(|_| id);
        }
        let index = ((z - 1) as usize * h as usize + (y - 1) as usize) * w as usize + (x - 1) as usize;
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
        self.tile_ids().filter(move |&id| self.tile(id).is_some_and(|t| t.area == Some(area)))
    }
    pub(crate) fn area_of_view(&self, list: u32) -> Option<u32> {
        self.token.check();
        self.area_views.get(&list).copied()
    }
    pub(crate) fn visual_members(&self, object: u32, side: VisSide) -> &[Val] {
        self.token.check();
        let list = match side {
            VisSide::Contents => self.vis.contents_list(object),
            VisSide::Locs => self.vis.locs_list(object),
        };
        list.and_then(|id| self.lists.positions(id)).unwrap_or_default()
    }

    pub(crate) fn dmb_strings(&self) -> &[String] { self.token.check(); self.static_text }
    pub(crate) fn string(&self, id: u32) -> Option<&str> {
        self.token.check();
        let i = id as usize;
        self.static_text.get(i).or_else(|| self.dynamic_text.get(i.checked_sub(self.static_text.len())?))
            .map(String::as_str)
    }
    /// Existing decoded text IDs only. Cold DMB lookup preserves first-match order.
    pub(crate) fn find_string(&self, text: &str) -> Option<u32> {
        self.token.check();
        self.intern.get(text).copied().or_else(|| self.static_text.iter().position(|s| s == text).map(|i| i as u32))
    }
}
