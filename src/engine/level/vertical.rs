use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Vertical {
    Solid,
    Open,
    Window,
}

impl Vertical {
    pub(crate) fn transparent(self) -> bool {
        self != Self::Solid
    }
}

#[derive(Default)]
pub(crate) struct Registry(RefCell<Vec<Option<Vertical>>>);

impl Registry {
    pub(crate) fn get(&self, class: u32) -> Option<Vertical> {
        self.0.borrow().get(class as usize).copied().flatten()
    }

    pub(crate) fn active(&self) -> bool {
        !self.0.borrow().is_empty()
    }

    fn register(&self, class: u32, value: Vertical) -> Result<(), String> {
        let mut rows = self.0.borrow_mut();
        let i = class as usize;
        if i >= rows.len() {
            rows.resize(i + 1, None);
        }
        if rows[i].is_some_and(|old| old != value) {
            return Err("conflicting vertical class declaration".into());
        }
        rows[i] = Some(value);
        Ok(())
    }
}

pub(super) fn declare(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let class = api::arg_class(cx, a, 0)?;
    if a[0].tag != 0x0a {
        return Err("expected turf path".into());
    }
    let value = match api::arg_text(cx, a, 1)?.as_str() {
        "solid" => Vertical::Solid,
        "open" => Vertical::Open,
        "window" => Vertical::Window,
        _ => return Err("expected solid, open or window".into()),
    };
    let tiles = cx.vm.world.tiles.as_deref().ok_or("tile map required")?;
    let first = tiles.vertical.get(class).is_none();
    tiles.vertical.register(class, value)?;
    // Boot declarations can follow map loading. Preserve explicit per-turf
    // overrides while adopting previously placed apertures.
    if first && value.transparent() {
        let (w, h, depth) = tiles.dims();
        for z in 1..=depth {
            if tiles.level_may_have(z, |c| c == class) {
                for id in (Rect {
                    z,
                    x: 1,
                    y: 1,
                    w,
                    h,
                })
                .ids()
                {
                    if tiles.class_of(id) == Some(class) {
                        replaced(cx.vm, tiles, id);
                    }
                }
            }
        }
    }
    Ok(BridgeOut::Value(Val::num(1.)))
}

fn declared(tiles: &TileMap, id: u32) -> Option<Vertical> {
    tiles.class_of(id).and_then(|c| tiles.vertical.get(c))
}

pub(crate) fn aperture(tiles: &TileMap, id: u32) -> bool {
    declared(tiles, id).is_some_and(Vertical::transparent)
}

fn ordinary(vm: &Vm, id: u32) -> bool {
    vm.field_by_name(Val::object(id), "turf_flags")
        .is_none_or(|v| v.as_f32() as u32 & 4 == 0)
}

fn gas_endpoint(vm: &Vm, id: u32) -> Option<bool> {
    let obj = Val::object(id);
    if !vm.field_by_name(obj, "air").is_some_and(|v| v.tag == 0x29)
        || vm
            .field_by_name(obj, "blocks_air")
            .is_some_and(|v| v.truthy())
    {
        return Some(false);
    }
    match vm.field_by_name(obj, "can_atmos_pass")?.as_f32() {
        0. => Some(false),
        1. => Some(true),
        -2. => Some(!vm.field_by_name(obj, "density").is_some_and(|v| v.truthy())),
        -1. => {
            let class = vm.heap().class_of(id)? as usize;
            let open = vm.text_to_path("/turf/open");
            (open.tag == 0x0a
                && vm.class_method(class, "can_atmos_pass")
                    == vm.class_method(open.data as usize, "can_atmos_pass"))
            .then_some(true)
        }
        _ => None,
    }
}

// Custom object pass procs may alter superconductivity or consult live machinery.
// SSair owns that case. Simple turf decorations use the atom's constant pass flag.
fn contents_pass(vm: &Vm, id: u32) -> Option<bool> {
    for &item in vm.world.contents.borrow().get(id) {
        if vm.heap().kind_of(item) != 0x09 {
            continue;
        }
        let item = Val::object(item);
        match vm.field_by_name(item, "can_atmos_pass")?.as_f32() {
            1. => (),
            0. => return Some(false),
            -2. if !vm
                .field_by_name(item, "density")
                .is_some_and(|v| v.truthy()) =>
            {
                ()
            }
            -2. => return Some(false),
            _ => return None,
        }
    }
    Some(true)
}

fn set_edge(vm: &Vm, field: u32, owner: u32, other: u32, connected: bool) {
    let lists = vm.lists();
    let key = Val::object(other);
    let old = vm.heap().get(owner, field).filter(|v| v.tag == 0x28);
    if old.is_some_and(|v| lists.index_get(v.data, key).truthy()) && connected
        || !connected && !old.is_some_and(|v| lists.contains(v.data, key))
    {
        return;
    }
    let list = match old {
        Some(v) if vm.world.ref_counts.borrow().list(v.data) > 1 => lists.copy(v.data, None),
        Some(v) => v.data,
        None => lists.create(Vec::new(), false),
    };
    if connected {
        lists.set(list, key, Val::num(1.));
    } else if let Some(i) = lists.items(list).iter().position(|v| *v == key) {
        lists.cut(list, i..i + 1);
    }
    let value = if lists.len(list) == 0 {
        Val::null()
    } else {
        Val {
            tag: 0x28,
            data: list,
        }
    };
    if old != Some(value) {
        vm.heap().set(owner, field, value);
    }
}

fn update_pair(vm: &Vm, tiles: &TileMap, upper: u32, lower: u32) {
    let kind = declared(tiles, upper);
    if !ordinary(vm, upper) || !ordinary(vm, lower) {
        return;
    }
    let mut connected = false;
    let endpoints = if kind == Some(Vertical::Open) {
        (gas_endpoint(vm, upper), gas_endpoint(vm, lower))
    } else {
        (Some(false), Some(false))
    };
    let (Some(upper_pass), Some(lower_pass)) = endpoints else {
        return;
    };
    if upper_pass && lower_pass {
        let (_, _, z) = tile_xyz(upper);
        let Some(lower_class) = tiles.class_of(lower) else {
            return;
        };
        let base = vm.text_to_path("/turf/open");
        let path = &vm.class_paths[lower_class as usize];
        if !path.starts_with("/turf/open/") && path != "/turf/open" {
            return;
        }
        // An undeclared lower class may implement a custom ceiling. Let SSair
        // invoke its hooks. Declared classes specify the aperture below only.
        if declared(tiles, lower).is_none()
            && ["zAirIn", "zAirOut"].iter().any(|p| {
                vm.class_method(lower_class as usize, p) != vm.class_method(base.data as usize, p)
            })
        {
            return;
        }
        if stack::traversable_planes(vm, z, z - 1) {
            let (Some(a), Some(b)) = (contents_pass(vm, upper), contents_pass(vm, lower)) else {
                return;
            };
            connected = a && b;
        }
    }
    let field = vm.alloc_string("atmos_adjacent_turfs".into());
    set_edge(vm, field, upper, lower, connected);
    set_edge(vm, field, lower, upper, connected);
}

/// Cut the surviving end before constructors can yield, fail, or replace this
/// coordinate a second time. A later DM recalculation may install its own edge.
pub(crate) fn retire_air(vm: &Vm, tiles: &TileMap, id: u32) {
    if !is_tile(id) || !tiles.vertical.active() {
        return;
    }
    let (x, y, z) = tile_xyz(id);
    if z > 1 && declared(tiles, id) == Some(Vertical::Open) {
        set_edge(
            vm,
            vm.alloc_string("atmos_adjacent_turfs".into()),
            tile_id(x, y, z - 1),
            id,
            false,
        );
    }
    if z < tiles.dims().2 {
        let above = tile_id(x, y, z + 1);
        if declared(tiles, above) == Some(Vertical::Open) {
            set_edge(
                vm,
                vm.alloc_string("atmos_adjacent_turfs".into()),
                above,
                id,
                false,
            );
        }
    }
}

/// Ordered recipe replay builds its stack bottom-up. At this point only the
/// current shaft's lower boundary is eligible on the ordinary constructor path.
pub(crate) fn eager_down(vm: &Vm, tiles: &TileMap, id: u32) -> bool {
    let (x, y, z) = tile_xyz(id);
    if z <= 1 || declared(tiles, id) != Some(Vertical::Open) {
        return false;
    }
    update_pair(vm, tiles, id, tile_id(x, y, z - 1));
    true
}

/// Both boundaries may have changed. Only an upper aperture owns a downward edge.
pub(crate) fn replaced(vm: &Vm, tiles: &TileMap, id: u32) {
    if !is_tile(id) || !tiles.vertical.active() {
        return;
    }
    let (x, y, z) = tile_xyz(id);
    if z > 1 && aperture(tiles, id) {
        vm.world.light_class_links(id);
        update_pair(vm, tiles, id, tile_id(x, y, z - 1));
    }
    if z < tiles.dims().2 {
        let above = tile_id(x, y, z + 1);
        if aperture(tiles, above) {
            vm.world.light_class_links(above);
            update_pair(vm, tiles, above, id);
        }
    }
}

pub(super) fn stats(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let r = bridge::rect(cx, a)?;
    let vm = cx.vm;
    let tiles = r.check(vm)?;
    let field = vm.alloc_string("atmos_adjacent_turfs".into());
    let mut images = 0;
    let mut reciprocal = 0;
    let mut air_refs = 0;
    let mut light = 0;
    let mut explicit = 0;
    let mut incoming = 0;
    for id in r.ids() {
        images += usize::from(tiles.installed_image(id) != 0);
        let (x, y, z) = tile_xyz(id);
        let links = |from, to| {
            vm.heap()
                .get(from, field)
                .is_some_and(|v| v.tag == 0x28 && vm.lists().contains(v.data, Val::object(to)))
        };
        for other_z in [
            z.checked_sub(1).filter(|&nz| nz > 0),
            (z < tiles.dims().2).then_some(z + 1),
        ]
        .into_iter()
        .flatten()
        {
            let other = tile_id(x, y, other_z);
            air_refs += usize::from(links(id, other)) + usize::from(links(other, id));
            if other_z < z && links(id, other) && links(other, id) {
                reciprocal += 1;
            }
        }
        let (down, stored, targets) = vm.world.light_vertical_counts(id);
        light += usize::from(down);
        explicit += usize::from(stored);
        incoming += targets;
    }
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("images", Val::num(images as f32)),
            (
                "eager",
                Val::num((usize::from(r.w) * usize::from(r.h) - images) as f32),
            ),
            ("air_down", Val::num(reciprocal as f32)),
            ("air_refs", Val::num(air_refs as f32)),
            ("light_down", Val::num(light as f32)),
            ("light_rows", Val::num(explicit as f32)),
            ("light_incoming", Val::num(incoming as f32)),
        ],
    )))
}
