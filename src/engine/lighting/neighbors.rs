//! Read the live neighborhood without constructing a DM block list. Only
//! immutable method dispatch is cached; each query reads today's area,
//! registered receiver and light settings before the next shuttle callback.
use super::{Coords, Lighting, Vm, bridge::turf};
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::runtime::{Val, val_eq};
use std::cell::OnceCell;

#[derive(Clone, Copy)]
struct Methods {
    enable_sky: bool,
    enable_ambient: bool,
    update_ambient: bool,
    receiver: bool,
}

pub(crate) struct NeighborFields {
    ambient: Vec<u32>,
    static_lighting: Vec<u32>,
    alpha: Vec<u32>,
    base_color: Vec<u32>,
    holder: Vec<u32>,
    light_on: Vec<u32>,
    range: Vec<u32>,
    power: Vec<u32>,
    color: Vec<u32>,
    space: Val,
    cordon: Val,
    classes: Vec<OnceCell<Methods>>,
}

impl NeighborFields {
    fn get<'a>(vm: &'a Vm) -> &'a Self {
        vm.engine.light_neighbors.get_or_init(|| Self {
            ambient: vm.string_ids("ambient_lighting"),
            static_lighting: vm.string_ids("static_lighting"),
            alpha: vm.string_ids("base_lighting_alpha"),
            base_color: vm.string_ids("base_lighting_color"),
            holder: vm.string_ids(super::names::HOLDER),
            light_on: vm.string_ids("light_on"),
            range: vm.string_ids("light_range"),
            power: vm.string_ids("light_power"),
            color: vm.string_ids("light_color"),
            space: vm.text_to_path("/turf/open/space"),
            cordon: vm.text_to_path("/turf/cordon"),
            classes: (0..vm.class_paths.len()).map(|_| OnceCell::new()).collect(),
        })
    }

    fn methods(&self, vm: &Vm, class: u32) -> Methods {
        *self.classes[class as usize].get_or_init(|| {
            let standard = |name: &str, path: &str| match vm.class_method(class as usize, name) {
                Some(p) if vm.proc_paths[p] == path && vm.previous_proc[p].is_none() => true,
                Some(p) => {
                    crate::engine::report::fallback(vm, "lighting.ambient_neighbors", u64::from(class), || {
                        format!("{} uses {} for {name}", vm.class_paths[class as usize], vm.proc_paths[p])
                    });
                    false
                }
                None => false,
            };
            let enable_ambient =
                standard("enable_ambient_bleed", "/turf/proc/enable_ambient_bleed");
            Methods {
                enable_sky: standard("enable_starlight", "/turf/open/space/proc/enable_starlight"),
                enable_ambient,
                update_ambient: enable_ambient
                    && standard("update_ambient_bleed", "/turf/proc/update_ambient_bleed")
                    && standard("ambient_bleed_area", "/turf/proc/ambient_bleed_area")
                    && standard("disable_ambient_bleed", "/turf/proc/disable_ambient_bleed"),
                receiver: standard("rd_light_receiver", "/turf/proc/rd_light_receiver"),
            }
        })
    }

    fn ambient(&self, vm: &Vm, area: u32) -> bool {
        vm.truthy(&read(vm, area, &self.ambient))
            && !vm.truthy(&read(vm, area, &self.static_lighting))
            && vm.truthy(&read(vm, area, &self.alpha))
    }
}

fn read(vm: &Vm, id: u32, fields: &[u32]) -> Val {
    fields
        .iter()
        .find_map(|&f| vm.heap().get(id, f))
        .unwrap_or_else(Val::null)
}

fn neighborhood((cx, cy, z): Coords) -> impl Iterator<Item = Coords> {
    (cy - 1..=cy + 1).flat_map(move |y| (cx - 1..=cx + 1).map(move |x| (x, y, z)))
}

fn result(value: bool) -> BridgeResult {
    Ok(BridgeOut::Value(Val::num(u8::from(value) as f32)))
}

pub(super) fn sky_target_near(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let p = turf(cx, a, 0)?;
    api::arg_class(cx, a, 1)?;
    api::arg_class(cx, a, 2)?;
    result(neighborhood(p).any(|(x, y, z)| {
        cx.vm.turf_at(x, y, z).is_some_and(|id| {
            let obj = Val::object(id);
            !cx.vm.istype_value(cx.frame, obj, a[1]) && !cx.vm.istype_value(cx.frame, obj, a[2])
        })
    }))
}

fn target(cx: &BridgeCx, f: &NeighborFields, id: u32, excluded: Val) -> bool {
    cx.vm
        .heap()
        .loc_of(id)
        .is_some_and(|area| !f.ambient(cx.vm, area))
        && !cx.vm.istype_value(cx.frame, Val::object(id), excluded)
}

fn native_target_near(
    cx: &BridgeCx,
    f: &NeighborFields,
    lights: &Lighting,
    p: Coords,
    excluded: Val,
) -> bool {
    neighborhood(p).any(|(x, y, z)| {
        lights.receivers.has((x, y, z))
            && cx
                .vm
                .turf_at(x, y, z)
                .is_some_and(|id| target(cx, f, id, excluded))
    })
}

pub(super) fn bleed_target_near(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let p = turf(cx, a, 0)?;
    api::arg_class(cx, a, 1)?;
    let vm = cx.vm;
    let fields = NeighborFields::get(vm);
    if a.get(2).is_some_and(Val::truthy) {
        // A custom receiver can change another neighbor in the original loop.
        // Check the entire footprint before returning even an early positive.
        if vm.world.has_planned_light_holders.get() {
            return Ok(BridgeOut::Value(Val::null()));
        }
        let mut found = false;
        for (x, y, z) in neighborhood(p) {
            let Some(id) = vm.turf_at(x, y, z) else {
                continue;
            };
            let Some(class) = vm.heap().class_of(id) else {
                continue;
            };
            if !fields.methods(vm, class).receiver {
                return Ok(BridgeOut::Value(Val::null()));
            }
            if !found && vm.truthy(&read(vm, id, &fields.holder)) {
                found = target(cx, fields, id, a[1]);
            }
        }
        return result(found);
    }
    result(
        vm.world
            .lighting
            .get()
            .is_some_and(|r| native_target_near(cx, fields, &r.borrow(), p, a[1])),
    )
}

/// Can enable_ambient_bleed or disable_ambient_bleed reach set_light? The
/// caller supplies its actual constants and its current configured sky color.
fn ambient_work(
    cx: &BridgeCx,
    f: &NeighborFields,
    p: Coords,
    id: u32,
    area: u32,
    a: &[Val],
) -> bool {
    let vm = cx.vm;
    let class = vm.heap().class_of(id).expect("mapped turf");
    let methods = f.methods(vm, class);
    let added = a[1].truthy();
    if !(if added {
        methods.enable_ambient
    } else {
        methods.update_ambient
    }) {
        return true;
    }
    let range = read(vm, id, &f.range);
    let on = vm.truthy(&read(vm, id, &f.light_on));
    let marker = a[3];
    let self_lit = vm.truthy(&range) && !val_eq(&range, &marker);
    if self_lit {
        // Neither operation changes a turf's independent light.
        return false;
    }
    let object = Val::object(id);
    let eligible =
        !vm.istype_value(cx.frame, object, f.space) && !vm.istype_value(cx.frame, object, f.cordon);
    let wants_light = eligible
        && (added
            || vm
                .world
                .lighting
                .get()
                .is_some_and(|r| native_target_near(cx, f, &r.borrow(), p, f.cordon)));
    if !wants_light {
        return !added && on && val_eq(&range, &marker);
    }
    let alpha = read(vm, area, &f.alpha);
    let overlap = a[4];
    if !on || alpha.tag != 0x2a || overlap.tag != 0x2a || overlap.as_f32() == 0. {
        return true;
    }
    let power = Val::num(alpha.as_f32() / 255. / overlap.as_f32());
    let base = read(vm, area, &f.base_color);
    let color = if val_eq(&base, &a[5]) { a[6] } else { base };
    !val_eq(&read(vm, id, &f.power), &power) || !val_eq(&read(vm, id, &f.color), &color)
}

/// If any virtual method might make a change, run the whole DM loop. A later
/// callback must see every change made by an earlier one.
pub(super) fn boundary_work(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let center = turf(cx, a, 0)?;
    if !matches!(a.len(), 3 | 7) {
        return Err("expected 3 or 7 arguments".into());
    }
    let vm = cx.vm;
    let f = NeighborFields::get(vm);
    let sky = a[1].truthy();
    let ambient = a[2].truthy();
    for p @ (x, y, z) in neighborhood(center) {
        if !sky && p == center {
            continue;
        }
        let Some(id) = vm.turf_at(x, y, z) else {
            continue;
        };
        if sky && vm.istype_value(cx.frame, Val::object(id), f.space) {
            let class = vm.heap().class_of(id).expect("mapped turf");
            if !f.methods(vm, class).enable_sky || !vm.truthy(&read(vm, id, &f.light_on)) {
                return result(true);
            }
        } else if ambient
            && let Some(area) = vm.heap().loc_of(id)
            && f.ambient(vm, area)
            && (a.len() == 3 || ambient_work(cx, f, p, id, area, a))
        {
            return result(true);
        }
    }
    result(false)
}
