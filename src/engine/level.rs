//! The worker builds a row-major rectangle with local class, area and look palettes.
use super::vars::{ColKind, Member};
pub(crate) use crate::engine::tiles::{Cell, Proto};
use crate::engine::tiles::{TileMap, is_tile, tile_id, tile_xyz};
use crate::runtime::{MapMutation, Val, Vm, class_default_value};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;
pub(crate) mod bands;
pub(crate) mod certify;
pub(crate) mod see_through;
pub(crate) mod vertical;
#[path = "level_bridge.rs"]
pub(crate) mod bridge;
#[path = "level_stack.rs"]
pub(crate) mod stack;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LookKey {
    pub class: u32,
    pub image: u16,
    pub junction: u8,
    pub variant: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColumnData {
    pub name: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LevelData {
    pub width: u16,
    pub height: u16,
    pub classes: Vec<u32>,
    pub area_keys: Vec<u8>,
    pub looks: Vec<LookKey>,
    pub cells: Vec<Cell>,
    pub columns: Vec<ColumnData>,
}

#[derive(Default, Debug)]
pub(crate) struct InstallStats {
    pub tiles: usize,
    pub previous_areas: Vec<u32>,
    /// Row-major offsets and class ids to initialize on the VM thread.
    pub eager: Vec<(u32, u32)>,
    pub image_multiz: Vec<u32>,
    pub ordinary_air: bool,
    pub sources: Vec<u32>,
    pub lighting: Vec<u32>,
    pub air_boundary: Vec<u32>,
    pub objects: usize,
    pub area_tiles: std::collections::BTreeMap<u32, u32>,
    pub ms: f64,
}

#[derive(Debug)]
pub(crate) struct ReleaseStats {
    pub tiles: usize,
    pub previous_areas: Vec<u32>,
    pub freed_bytes: usize,
    pub ms: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Rect {
    pub z: u16,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    fn id(self, i: usize) -> u32 {
        tile_id(self.x + (i % self.w as usize) as u16, self.y + (i / self.w as usize) as u16, self.z)
    }
    fn offset(self, id: u32) -> usize {
        let (x,y,_) = tile_xyz(id);
        usize::from(y-self.y)*usize::from(self.w)+usize::from(x-self.x)
    }
    fn check<'v>(self, vm: &'v Vm) -> Result<&'v TileMap, String> {
        let tiles = vm
            .world
            .tiles
            .as_deref()
            .ok_or("level operations require RUSTYOND_TILES=all")?;
        let (w, h, d) = tiles.dims();
        if self.x == 0
            || self.y == 0
            || self.z == 0
            || self.w == 0
            || self.h == 0
            || self.z > d
            || u32::from(self.x) + u32::from(self.w) - 1 > u32::from(w)
            || u32::from(self.y) + u32::from(self.h) - 1 > u32::from(h)
        {
            return Err("rectangle is outside the tile map".into());
        }
        Ok(tiles)
    }
    pub(crate) fn contains(self, id: u32) -> bool {
        let (x, y, z) = tile_xyz(id);
        is_tile(id)
            && z == self.z
            && (self.x..self.x + self.w).contains(&x)
            && (self.y..self.y + self.h).contains(&y)
    }
    pub(crate) fn overlaps(self, other: Rect) -> bool {
        self.z == other.z
            && u32::from(self.x) < u32::from(other.x) + u32::from(other.w)
            && u32::from(other.x) < u32::from(self.x) + u32::from(self.w)
            && u32::from(self.y) < u32::from(other.y) + u32::from(other.h)
            && u32::from(other.y) < u32::from(self.y) + u32::from(self.h)
    }
    pub(crate) fn ids(self) -> impl Iterator<Item = u32> {
        (self.y..self.y + self.h)
            .flat_map(move |y| (self.x..self.x + self.w).map(move |x| tile_id(x, y, self.z)))
    }
    fn empty<'v>(self, vm: &'v Vm) -> Result<&'v TileMap, String> {
        let tiles = self.check(vm)?;
        if tiles.movables_in(self.z, self.x, self.y, self.w, self.h) != 0 {
            return Err(super::error_codes::tagged(
                super::error_codes::RECT_MOVABLE,
                "rectangle contains a movable",
            ));
        }
        Ok(tiles)
    }
    fn previous_areas(self, tiles: &TileMap) -> Vec<u32> {
        tiles.areas_in(self)
    }
    /// An outside turf can acquire a one-sided air edge after the inside
    /// receipt. Inspect the surviving endpoint on each of the six faces.
    /// Returning true from the visitor stops the search.
    fn boundary_air(self, vm: &Vm, tiles: &TileMap, reset: Option<Proto>,
        mut visit: impl FnMut(u32, u32, Val, Val) -> bool) -> bool {
        let fields = vm.string_ids("atmos_adjacent_turfs");
        if fields.is_empty() { return false }
        let (width, height, depth) = tiles.dims();
        let bound_col = tiles.bindings.column("atmos_adjacent_turfs");
        let image_has = tiles.any_image_has_field(|f| fields.contains(&f));
        let fast_skip_own = !image_has && bound_col.is_none();
        let check = |inside: u32, x, y, z, visit: &mut dyn FnMut(u32, u32, Val, Val) -> bool| {
            if x == 0 || y == 0 || z == 0 || x > width || y > height || z > depth { return false }
            let outside = tile_id(x,y,z);
            if fast_skip_own && tiles.has_no_own_fields(outside) { return false }
            let lists = vm.lists();
            for &field in &fields {
                let Some(list) = vm.heap().get(outside, field).filter(|v| v.tag == 0x28) else { continue };
                let target = Val::object(inside);
                if lists.contains(list.data, target) && visit(outside, field, list, target) {
                    return true;
                }
            }
            false
        };
        let right = self.x + self.w - 1;
        let top = self.y + self.h - 1;
        for x in self.x..=right {
            if check(tile_id(x,self.y,self.z), x,self.y-1,self.z, &mut visit)
                || check(tile_id(x,top,self.z), x,top+1,self.z, &mut visit) { return true; }
        }
        for y in self.y..=top {
            if check(tile_id(self.x,y,self.z), self.x-1,y,self.z, &mut visit)
                || check(tile_id(right,y,self.z), right+1,y,self.z, &mut visit) { return true; }
        }
        // At publication the neighboring leased level is normally reset too.
        // Raw prototype equality rules out every per-tile list on that face.
        let empty_proto = reset.filter(|_| fields.iter().all(|&f|
            vm.heap().get(self.id(0), f).is_none_or(|v| v.tag != 0x28 || vm.lists().len(v.data) == 0)));
        for z in [self.z - 1, self.z + 1] {
            if z == 0 || z > depth {
                continue;
            }
            let neighbor = Rect { z, ..self };
            if empty_proto.is_some_and(|p| tiles.matches_pristine(neighbor, p)) {
                continue;
            }
            let default_has = tiles.level_may_have(z, |c| {
                fields.iter().any(|&f| {
                    class_default_value(&vm.world.class_defaults, &vm.world.class_tags, c, f)
                        .is_some_and(|v| v.tag == 0x28)
                })
            });
            if !image_has
                && !default_has
                && tiles.level_only_horizontal_adj(z, vm.lists().native_adj_clean_z(z))
            {
                continue;
            }
            if !crate::engine::rustdream_disabled("vertical_adj_index")
                && !image_has
                && !default_has
                && !vm.lists().native_adj_all_tainted.get()
                && fields.len() == 1
                && tiles.adj_fields.contains(&fields[0])
            {
                let mut candidates = Vec::new();
                tiles.custom_adj_tiles_in(neighbor, &mut candidates);
                vm.lists().native_adj_tainted_tiles_in(neighbor, &mut candidates);
                candidates.sort_unstable();
                candidates.dedup();
                for outside in candidates {
                    let (x, y, _) = tile_xyz(outside);
                    if check(tile_id(x, y, self.z), x, y, z, &mut visit) {
                        return true;
                    }
                }
                continue;
            }
            if image_has || default_has {
                for id in self.ids() {
                    let (x, y, _) = tile_xyz(id);
                    if check(id, x, y, z, &mut visit) { return true; }
                }
                continue;
            }
            // Collect matches before invoking `visit`, which may mutate tile fields/bindings.
            let mut hits: Vec<(u32, u32, Val, Val)> = Vec::new();
            let lists = vm.lists();
            if let Some(col) = bound_col {
                let field = fields[0];
                tiles.bindings.visit_tile_col_rect(
                    neighbor,
                    col,
                    |id| tiles.class_of(id),
                    |outside, v| {
                        if v.tag != 0x28 {
                            return false;
                        }
                        let (x, y, _) = tile_xyz(outside);
                        let target = Val::object(tile_id(x, y, self.z));
                        if lists.contains(v.data, target) {
                            let canonical = tiles
                                .class_of(outside)
                                .and_then(|c| fields.iter().copied().find(|&f| tiles.bindings.member(c, f).is_some()))
                                .unwrap_or(field);
                            hits.push((outside, canonical, v, target));
                        }
                        false
                    },
                );
            }
            tiles.visit_unbound_fields(neighbor, |outside, _, field, v| {
                if v.tag != 0x28 || !fields.contains(&field) {
                    return;
                }
                let (x, y, _) = tile_xyz(outside);
                let target = Val::object(tile_id(x, y, self.z));
                if lists.contains(v.data, target) {
                    hits.push((outside, field, v, target));
                }
            });
            for (outside, field, list, target) in hits {
                if visit(outside, field, list, target) {
                    return true;
                }
            }
        }
        false
    }
    fn unlink_boundary_air(self, vm: &Vm, tiles: &TileMap) {
        self.boundary_air(vm, tiles, None, |outside, field, list, target| {
            let lists = vm.lists();
            let items = lists.items(list.data);
            for (i, _) in items.iter().enumerate().rev().filter(|(_, v)| **v == target) {
                lists.cut(list.data,i..i+1);
            }
            if lists.len(list.data) == 0 {
                vm.heap().set(outside, field, Val::null());
            }
            false
        });
    }
    fn scrub(self, vm: &Vm, tiles: &TileMap, retiring: bool, releasing: Option<Rect>) {
        vm.heap().remove_rect_tags(self);
        vm.world.light_replace_region(self, retiring, releasing);
        vm.world.liquid_replace_region(self, retiring);
        self.unlink_boundary_air(vm, tiles);
        vm.forget_tile_rect(self);
    }
    fn notify(self, vm: &Vm) {
        let Self { z, x, y, w, h } = self;
        vm.world
            .note_mutation(MapMutation::TilesReplaced { z, x, y, w, h });
    }
}

// Palette columns contain n packed indices followed by their resolved DM values.
// A value is one tag byte and four little-endian payload bytes, including null.
// WP-39 resolves the worker's gas/type/biome dictionaries before calling install.
fn values(vm: &Vm, col: &ColumnData, kind: ColKind, n: usize) -> Result<Vec<Val>, String> {
    let b = &col.bytes;
    let bad = || format!("invalid {kind:?} column {}", col.name);
    let value = |v: &[u8]| -> Result<Val, String> {
        let val = Val {
            tag: v[0],
            data: u32::from_le_bytes(v[1..5].try_into().unwrap()),
        };
        match val.tag {
            0 if val.data == 0 => (),
            0x2a => (),
            0x06 if (val.data as usize) < vm.strings.len() + vm.world.dyn_strings.borrow().len() => (),
            0x28 if vm.lists().is_live(val.data) => (),
            0x29 if vm.heap().exists(val.data) => (),
            tag if vm.world.class_tags.get(val.data as usize) == Some(&tag) => (),
            _ => return Err(bad()),
        }
        Ok(val)
    };
    let width = match kind {
        ColKind::Bit => 0,
        ColKind::U8 | ColKind::Palette8 => 1,
        ColKind::U16 | ColKind::Palette16 => 2,
        ColKind::U32 | ColKind::F32 => 4,
        ColKind::Val => 5,
    };
    let len = if width == 0 { n.div_ceil(8) } else { n * width };
    let palette = matches!(kind, ColKind::Palette8 | ColKind::Palette16);
    if b.len() < len || (!palette && b.len() != len) || (b.len() - len) % 5 != 0 {
        return Err(bad());
    }
    let table = b[len..]
        .chunks_exact(5)
        .map(value)
        .collect::<Result<Vec<_>, _>>()?;
    (0..n)
        .map(|i| {
            let start = i * width;
            let bytes = &b[start..start + width];
            let word = match width {
                0 => u32::from((b[i / 8] >> (i % 8)) & 1),
                1 => u32::from(bytes[0]),
                2 => u32::from(u16::from_le_bytes(bytes.try_into().unwrap())),
                4 => u32::from_le_bytes(bytes.try_into().unwrap()),
                _ => return value(bytes),
            };
            if palette {
                table.get(word as usize).copied().ok_or_else(bad)
            } else if kind == ColKind::F32 {
                Ok(Val {
                    tag: 0x2a,
                    data: word,
                })
            } else {
                Ok(Val::num(word as f32))
            }
        })
        .collect()
}

/// Boot rows for `engine::report`: the game vars the level code reads by name with
/// a default that would hide a rename (a missing `turf_flags` reads as an ordinary turf).
pub(crate) fn boot_rows(vm: &Vm, off: Option<String>) -> Vec<(String, super::report::State, String)> {
    use super::report::{all, declares, row};
    vec![row(vm, "level.game_vars", "level", off, || {
        all([
            declares(vm, "/turf", "turf_flags"),
            declares(vm, "/turf", "flags_1"),
            declares(vm, "/turf", "smoothing_flags"),
            declares(vm, "/turf", "base_icon_state"),
            declares(vm, "/turf", "can_atmos_pass"),
            declares(vm, "/turf", "initial_gas_mix"),
            declares(vm, "/turf", "blocks_air"),
            declares(vm, "/turf/open", "air"),
        ])
    })]
}

pub(crate) fn reciprocal(mask: u8, other: u8, direction: usize) -> bool {
    mask & (1 << direction) != 0 && other & (1 << (direction ^ 1)) != 0
}

/// Hash the observable row in cell order. Image/column storage and allocation of
/// lazy empty lists must not change the digest. Lists include associative values
/// and deterministic first-encounter numbers for shared or cyclic lists.
pub(crate) fn world_hash(vm: &Vm, z: u16, x: u16, y: u16, w: u16, h: u16) -> u64 {
    use std::hash::{Hash, Hasher};
    fn add(vm: &Vm, val: Val, h: &mut impl Hasher) {
        if val.tag != 0x28 {
            val.tag.hash(h);
            if val.tag == 0x06 {
                vm.string_of(val.data).hash(h);
            } else {
                val.data.hash(h);
            }
            return;
        }
        // Number lists by first encounter within this value. This preserves sharing
        // and bounds work on cyclic lists or deeply nested shared sublists.
        let lists = vm.lists();
        let mut pending = vec![val];
        let mut seen = std::collections::HashMap::new();
        while let Some(v) = pending.pop() {
            v.tag.hash(h);
            match v.tag {
                0x06 => vm.string_of(v.data).hash(h),
                0x28 => {
                    let next = seen.len();
                    if let Some(&index) = seen.get(&v.data) {
                        (usize::MAX, index).hash(h);
                        continue;
                    }
                    seen.insert(v.data, next);
                    let keys = lists.items(v.data);
                    keys.len().hash(h);
                    for key in keys.into_iter().rev() {
                        let value = lists.get(v.data, key);
                        value.is_some().hash(h);
                        pending.extend(value);
                        pending.push(key);
                    }
                }
                _ => v.data.hash(h),
            }
        }
    }
    let rect = Rect { z, x, y, w, h };
    if rect.check(vm).is_err() {
        return 0;
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (w, h).hash(&mut hash);
    let heap = vm.heap();
    let mut fields = Vec::new();
    for id in rect.ids() {
        let class = heap.class_of(id).unwrap_or(u32::MAX);
        (class, heap.loc_of(id)).hash(&mut hash);
        heap.own_fields(id, &mut fields);
        let mut row = BTreeMap::new();
        for &(f, v) in &fields {
            let name = vm.string_of(f);
            if matches!(name.as_str(), "loc" | "type" | "vars") {
                continue;
            }
            if v.tag == 0x28
                && vm.lists().len(v.data) == 0
                && matches!(
                    name.as_str(),
                    "vis_contents" | "vis_locs" | "overlays" | "underlays" | "filters"
                )
            {
                continue;
            }
            let default = class_default_value(&vm.world.class_defaults, &vm.world.class_tags, class, f)
                .unwrap_or_else(Val::null);
            if v != default {
                row.insert(name, v);
            }
        }
        row.len().hash(&mut hash);
        for (name, v) in row {
            name.hash(&mut hash);
            add(vm, v, &mut hash);
        }
    }
    hash.finish()
}

#[cfg(test)]
pub(crate) fn release(
    vm: &Vm,
    z: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    proto: Proto,
) -> Result<ReleaseStats, String> {
    let rect = Rect { z, x, y, w, h };
    let mut op = bands::Operation::release(vm, rect, proto)?;
    op.advance(vm, u16::MAX)?;
    Ok(op.release_stats())
}
