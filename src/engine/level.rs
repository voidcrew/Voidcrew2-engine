//! The worker builds a row-major rectangle with local class, area and look palettes.
use super::vars::{ColKind, ColumnId, col_set};
pub(crate) use crate::engine::tiles::{Cell, Proto};
use crate::engine::tiles::{TileMap, is_tile, tile_id, tile_xyz};
use crate::runtime::{MapMutation, Val, Vm, class_default_value};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;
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

#[derive(Debug)]
pub(crate) struct InstallStats {
    pub tiles: usize,
    pub previous_areas: Vec<u32>,
    /// Row-major offsets and class ids to initialize on the VM thread.
    pub eager: Vec<(u32, u32)>,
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
    pub(crate) fn ids(self) -> impl Iterator<Item = u32> {
        (self.y..self.y + self.h)
            .flat_map(move |y| (self.x..self.x + self.w).map(move |x| tile_id(x, y, self.z)))
    }
    fn empty<'v>(self, vm: &'v Vm) -> Result<&'v TileMap, String> {
        let tiles = self.check(vm)?;
        if tiles.movables_in(self.z, self.x, self.y, self.w, self.h) != 0 {
            return Err("rectangle contains a movable".into());
        }
        Ok(tiles)
    }
    fn previous_areas(self, tiles: &TileMap) -> Vec<u32> {
        self.ids().filter_map(|id| tiles.area_of(id))
            .collect::<std::collections::BTreeSet<_>>().into_iter().collect()
    }
    /// An outside turf survives a replacement and keeps its mutable adjacency
    /// list. Remove its old inside endpoint before control returns to DM.
    fn unlink_boundary_air(self, vm: &Vm, tiles: &TileMap) {
        let fields = vm.string_ids("atmos_adjacent_turfs");
        if fields.is_empty() { return }
        let (width, height, depth) = tiles.dims();
        let unlink = |inside: u32, x, y, z| {
            if x == 0 || y == 0 || z == 0 || x > width || y > height || z > depth { return }
            let outside = tile_id(x,y,z);
            let lists = vm.lists();
            for &field in &fields {
                let Some(list) = vm.heap().get(outside, field).filter(|v| v.tag == 0x28) else { continue };
                let target = Val::object(inside);
                if !lists.contains(list.data, target) { continue; }
                let items = lists.items(list.data);
                for (i, _) in items.iter().enumerate().rev().filter(|(_, v)| **v == target) {
                    lists.cut(list.data,i..i+1);
                }
                if lists.len(list.data) == 0 {
                    vm.heap().set(outside, field, Val::null());
                }
            }
        };
        let right = self.x + self.w - 1;
        let top = self.y + self.h - 1;
        for x in self.x..=right {
            unlink(tile_id(x,self.y,self.z), x,self.y-1,self.z);
            unlink(tile_id(x,top,self.z), x,top+1,self.z);
        }
        for y in self.y..=top {
            unlink(tile_id(self.x,y,self.z), self.x-1,y,self.z);
            unlink(tile_id(right,y,self.z), right+1,y,self.z);
        }
        for id in self.ids() {
            let (x,y,z) = tile_xyz(id);
            unlink(id,x,y,z-1);
            unlink(id,x,y,z+1);
        }
    }
    fn scrub(self, vm: &Vm, tiles: &TileMap) {
        vm.heap().remove_rect_tags(self);
        vm.world.light_release(self);
        self.unlink_boundary_air(vm, tiles);
        let mut touched = Vec::new();
        tiles.touched_in(self.z, self.x, self.y, self.w, self.h, &mut touched);
        for id in touched {
            vm.forget_object(id);
        }
        // A tile can occur in a different holder's vis_contents without its own fields.
        for id in self.ids() {
            let indexed = {
                let ci = vm.world.contents.borrow();
                ci.vis.contents_list(id).is_some() || ci.vis.locs_list(id).is_some()
            };
            if indexed {
                vm.vis_forget(id);
            }
            if vm.world.dir_set.bits(id) != Default::default() {
                vm.world.dir_set.set_bits(id, Default::default());
            }
        }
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

pub(crate) fn reciprocal(mask: u8, other: u8, direction: usize) -> bool {
    mask & (1 << direction) != 0 && other & (1 << (direction ^ 1)) != 0
}

pub(crate) fn install(
    vm: &Vm,
    z: u16,
    x: u16,
    y: u16,
    data: LevelData,
    areas: &[(u8, u32)],
) -> Result<InstallStats, String> {
    install_masked(vm, z, x, y, data, areas, None)
}

pub(crate) fn install_masked(vm: &Vm, z: u16, x: u16, y: u16, mut data: LevelData,
    areas: &[(u8, u32)], masks: Option<&[u8]>) -> Result<InstallStats, String> {
    let start = Instant::now();
    let _timer = super::metrics::Timer::start(super::metrics::Stage::Commit);
    let rect = Rect {
        z,
        x,
        y,
        w: data.width,
        h: data.height,
    };
    let tiles = rect.empty(vm)?;
    let n = usize::from(rect.w) * usize::from(rect.h);
    if masks.is_some_and(|m| m.len() != n) { return Err("invalid cardinal masks".into()) }
    if n != data.cells.len() || data.classes.is_empty() || data.area_keys.is_empty() {
        return Err("invalid level dimensions or palettes".into());
    }
    if data
        .classes
        .iter()
        .any(|&c| vm.world.class_tags.get(c as usize) != Some(&0x0a))
    {
        return Err("level class is not a turf".into());
    }
    let mut resolved = [None; 256];
    for &(key, id) in areas {
        if vm.heap().kind_of(id) != 0x0b || resolved[usize::from(key)].replace(id).is_some() {
            return Err("invalid or duplicate area".into());
        }
    }
    let areas = data
        .area_keys
        .iter()
        .map(|&k| resolved[usize::from(k)].ok_or("missing area key"))
        .collect::<Result<Vec<_>, _>>()?;
    for look in &data.looks {
        if look.image != 0 && tiles.image_class(look.image) != Some(look.class) {
            return Err("undefined image or image class mismatch".into());
        }
    }
    let mut eager = Vec::new();
    let mut counts = vec![0; areas.len()];
    let stack = stack::Plane::read(vm, z);
    let stacked = stack.as_ref().is_none_or(|p| p.stacked());
    if let Some(plane) = &stack && plane.offset > 0 {
        stack::resolve_rows(vm, tiles, &mut data, &areas, plane)?;
    }
    let lit: Vec<_> = areas
        .iter()
        .map(|&a| {
            vm.field_by_name(Val::object(a), "static_lighting")
                .is_some_and(|v| v.truthy())
        })
        .collect();
    let ambient: Vec<_> = areas.iter().map(|&area| {
        let area = Val::object(area);
        (vm.field_by_name(area, "ambient_lighting").is_some_and(|v| v.truthy()),
         vm.field_by_name(area, "base_lighting_alpha").is_some_and(|v| v.truthy()))
    }).collect();
    let eligible: Vec<_> = data
        .looks
        .iter()
        .map(|&look| look.image != 0 && bridge::current_air(vm, tiles, look))
        .collect();
    let emitting: Vec<_> = data.looks.iter().map(|&look| look.image != 0 && bridge::source_obligation(vm, tiles, look)).collect();
    let mut sources = Vec::new();
    let mut lighting = Vec::new();
    let mut eager_looks = BTreeMap::new();
    for (i, cell) in data.cells.iter_mut().enumerate() {
        let class = data
            .classes
            .get(usize::from(cell.class))
            .ok_or("invalid class index")?;
        let look = data
            .looks
            .get(usize::from(cell.look))
            .ok_or("invalid look index")?;
        if look.class != *class || look.image != cell.image || cell.flags & !3 != 0 {
            return Err("inconsistent level cell".into());
        }
        *counts
            .get_mut(usize::from(cell.area))
            .ok_or("invalid area index")? += 1;
        if cell.image != 0
            && (stack.is_none() || ((stacked || lit[usize::from(cell.area)]) && tiles.image_version(cell.image) < 3)
                || !eligible[usize::from(cell.look)]
                || stack.as_ref().is_some_and(|p| p.live_above_or_below(vm, tiles, tile_id(
                    x + (i % usize::from(rect.w)) as u16, y + (i / usize::from(rect.w)) as u16, z))))
        {
            let key = LookKey {
                class: *class,
                image: 0,
                junction: 0,
                variant: 0,
            };
            let index = if let Some(&index) = eager_looks.get(class) {
                index
            } else {
                let index =
                    u16::try_from(data.looks.len()).map_err(|_| "too many fallback looks")?;
                data.looks.push(key);
                eager_looks.insert(*class, index);
                index
            };
            cell.image = 0;
            cell.look = index;
        }
        if cell.image == 0 {
            eager.push((i as u32, *class));
        } else if tiles.image_version(cell.image) >= 3 {
            let id = tile_id(x + (i % usize::from(rect.w)) as u16, y + (i / usize::from(rect.w)) as u16, z);
            let source = emitting[usize::from(cell.look)];
            if source { sources.push(id); }
            let ai = usize::from(cell.area);
            if lit[ai] || (ambient[ai].0 && (!ambient[ai].1 || source)) { lighting.push(id); }
        }
    }
    let mut prepared = Vec::new();
    let mut seen = HashSet::new();
    for col in &data.columns {
        if !seen.insert(col.name) {
            return Err("duplicate level column".into());
        }
        let c: ColumnId = tiles
            .bindings
            .column(col.name)
            .ok_or_else(|| format!("unbound level column {}", col.name))?;
        let ids = vm.string_ids(col.name);
        let field: Vec<_> = data
            .classes
            .iter()
            .map(|&class| {
                ids.iter()
                    .find(|&&f| tiles.bindings.find(class, f) == Some(c))
                    .copied()
            })
            .collect();
        let vals = values(vm, col, tiles.bindings.kind(c), n)?;
        if matches!(
            col.name,
            "air" | "initial_gas_mix" | "baseturfs" | "flags_1" | "vis_contents"
        ) {
            for (cell, &v) in data.cells.iter().zip(&vals) {
                if cell.image == 0 {
                    continue;
                }
                let Some(f) = field[usize::from(cell.class)] else {
                    continue;
                };
                let expected = tiles.image_value(cell.image, f).or_else(|| {
                    class_default_value(
                        &vm.world.class_defaults,
                        &vm.world.class_tags,
                        data.classes[usize::from(cell.class)],
                        f,
                    )
                });
                if Some(v) != expected || col.name == "vis_contents" {
                    return Err(format!(
                        "column {} conflicts with initialized image",
                        col.name
                    ));
                }
            }
        }
        // A caller can bind arbitrary DM vars. Only share an appearance when
        // every visual input is represented by the worker's LookKey/image.
        let separate_look = !matches!(
            col.name,
            "generating_biome"
                | "turf_flags"
                | "planet_river"
                | "mineralType"
                | "mineralAmt"
                | "scan_state"
                | "turf_type"
                | "smoothing_junction"
                | "atmos_adjacent_turfs"
                | "air"
                | "initial_gas_mix"
                | "baseturfs"
                | "flags_1"
        );
        prepared.push((c, field, vals, separate_look));
    }
    let adjacency_kind = tiles.bindings.column("atmos_adjacent_turfs").map(|id| tiles.bindings.kind(id));
    if adjacency_kind.is_some_and(|kind| kind != ColKind::Val)
        && data.looks.iter().any(|look| tiles.image_version(look.image) >= 3)
    {
        return Err("v3 adjacency requires a val binding".into());
    }
    let previous_areas = rect.previous_areas(tiles);
    rect.scrub(vm, tiles);
    let proto = Proto {
        class: vm.world.default_turf,
        area: areas[0],
    };
    tiles.replace_rect(
        rect,
        proto,
        Some((&data.cells, &data.classes, &areas, &data.looks)),
    );
    for (column, fields, vals, separate_look) in prepared {
        for ((cell, id), v) in data.cells.iter().zip(rect.ids()).zip(vals) {
            if let Some(field) = fields[usize::from(cell.class)] {
                if col_set(tiles, column, id, v).is_err() {
                    vm.heap().set(id, field, v);
                }
                if separate_look {
                    tiles.invalidate_look(id);
                }
            }
        }
    }
    if data.classes.iter().any(|&class| vm.heap().tagged_class(class)) {
        for id in rect.ids() { vm.heap().add_tile_tag(id); }
    }
    // Interior matching pairs can settle now. Return open image cells that touch
    // an unverified neighbour for live finish/rebuild after eager initialization.
    let mut air_boundary = Vec::new();
    {
        let legacy_adjacency = adjacency_kind == Some(ColKind::Val);
        let adjacency_field = vm.alloc_string("atmos_adjacent_turfs".into());
        let air_fields = vm.string_ids("air");
        let air: Vec<_> = data.looks.iter().map(|look| {
            if tiles.image_version(look.image) >= 3 && !bridge::image_passes_air(vm, look.class) {
                return None;
            }
            air_fields.iter().find_map(|&field| tiles.image_value(look.image, field))
                .filter(|v| v.tag == 0x29)
        }).collect();
        for (i, (cell, id)) in data.cells.iter().zip(rect.ids()).enumerate() {
            if cell.image == 0 || cell.flags & 1 != 0 || (!legacy_adjacency && tiles.image_version(cell.image) < 3) {
                continue;
            }
            let (cx, cy, _) = tile_xyz(id);
            let mut neighbours = Vec::with_capacity(4);
            let mut fallback = air[usize::from(cell.look)].is_none();
            for (d, (nx, ny)) in [(cx, cy + 1), (cx, cy - 1), (cx + 1, cy), (cx - 1, cy)].into_iter().enumerate() {
                if nx < x || ny < y || nx - x >= rect.w || ny - y >= rect.h {
                    fallback = true;
                    continue;
                }
                let index = usize::from(ny - y) * usize::from(rect.w) + usize::from(nx - x);
                let other = data.cells[index];
                if other.image != 0 && other.flags & 1 == 0
                    && air[usize::from(cell.look)].is_some()
                    && air[usize::from(cell.look)] == air[usize::from(other.look)]
                    && masks.is_none_or(|m| reciprocal(m[i], m[index], d)) {
                    neighbours.push(Val::object(tile_id(nx, ny, z)));
                } else if other.flags & 1 == 0 { fallback = true; }
            }
            if fallback && tiles.image_version(cell.image) >= 3 { air_boundary.push(id); }
            if !neighbours.is_empty() {
                let list = vm.lists().create(vec![], false);
                for neighbour in neighbours {
                    vm.lists().set(list, neighbour, Val::num(1.0));
                }
                vm.heap().set(id, adjacency_field, Val { tag: 0x28, data: list });
            }
        }
    }
    rect.notify(vm);
    let mut area_tiles = BTreeMap::new();
    for (id, count) in areas.into_iter().zip(counts) {
        if count != 0 {
            *area_tiles.entry(id).or_default() += count;
        }
    }
    Ok(InstallStats {
        tiles: n,
        previous_areas,
        sources,
        lighting,
        air_boundary,
        eager,
        objects: 0,
        area_tiles,
        ms: start.elapsed().as_secs_f64() * 1000.,
    })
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

pub(crate) fn release(
    vm: &Vm,
    z: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    proto: Proto,
) -> Result<ReleaseStats, String> {
    let start = Instant::now();
    let rect = Rect { z, x, y, w, h };
    let tiles = rect.empty(vm)?;
    if vm.world.class_tags.get(proto.class as usize) != Some(&0x0a)
        || vm.heap().kind_of(proto.area) != 0x0b
    {
        return Err("release requires a turf class and live area".into());
    }
    let previous_areas = rect.previous_areas(tiles);
    rect.scrub(vm, tiles);
    let freed_bytes = tiles.replace_rect(rect, proto, None);
    if vm.heap().tagged_class(proto.class) { for id in rect.ids() { vm.heap().add_tile_tag(id); } }
    rect.notify(vm);
    Ok(ReleaseStats {
        tiles: usize::from(w) * usize::from(h),
        freed_bytes,
        previous_areas,
        ms: start.elapsed().as_secs_f64() * 1000.,
    })
}
