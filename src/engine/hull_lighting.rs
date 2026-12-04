//! Discover legacy lighting work on the two docking footprints. Each stage is
//! sampled after the preceding DM callbacks have returned. No live objects,
//! queue positions or dirty bits are cached across those callbacks.
use super::bridge::{BridgeCx, BridgeEntry, BridgeOut, BridgeResult, list_items, make_list};
use crate::runtime::{Val, Vm};
use std::collections::HashSet;

const CORNERS: [&str; 4] = [
    "lighting_corner_SW",
    "lighting_corner_SE",
    "lighting_corner_NW",
    "lighting_corner_NE",
];

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_hull_light_sources",
            system: "hull_lighting",
            min_args: 2,
            max_args: 2,
            call: sources,
        },
        BridgeEntry {
            name: "rd_hull_light_corners",
            system: "hull_lighting",
            min_args: 1,
            max_args: 1,
            call: corners,
        },
        BridgeEntry {
            name: "rd_hull_light_holders",
            system: "hull_lighting",
            min_args: 1,
            max_args: 1,
            call: holders,
        },
    ]
}

fn field(vm: &Vm, obj: Val, name: &str) -> Val {
    vm.field_by_name(obj, name).unwrap_or_else(Val::null)
}

fn dirty(vm: &Vm, obj: Val) -> bool {
    obj.tag == 0x29 && vm.truthy(&field(vm, obj, "needs_update"))
}

fn insert(cx: &BridgeCx, set: Val, obj: Val) {
    cx.frame.lists().set(set.data, obj, Val::num(1.));
}

fn sources(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let tiles = list_items(cx, args[0])?;
    let carriers = list_items(cx, args[1])?;
    let result = make_list(cx, &[]);
    let append_dirty = |list: Val| {
        if list.tag == 0x28 {
            for lamp in cx.frame.list_keys(list.data) {
                if dirty(cx.vm, lamp) {
                    insert(cx, result, lamp);
                }
            }
        }
    };
    for carrier in carriers {
        if carrier.tag == 0x29 && !cx.vm.truthy(&field(cx.vm, carrier, "gc_destroyed")) {
            append_dirty(field(cx.vm, carrier, "light_sources"));
        }
    }
    let mut seen = HashSet::new();
    let mut affecting = Vec::new();
    for tile in tiles {
        let lamp = field(cx.vm, tile, "light");
        if dirty(cx.vm, lamp) {
            insert(cx, result, lamp);
        }
        for name in CORNERS {
            let corner = field(cx.vm, tile, name);
            if corner.tag == 0x29 && seen.insert(corner.data) {
                let lamps = field(cx.vm, corner, "affecting");
                if lamps.tag == 0x28 {
                    affecting.push(lamps);
                }
            }
        }
    }
    // Preserve first encounter of each corner, after all turf emitters.
    for lamps in affecting {
        append_dirty(lamps);
    }
    Ok(BridgeOut::Value(result))
}

fn corners(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let result = make_list(cx, &[]);
    for tile in list_items(cx, args[0])? {
        for name in CORNERS {
            let corner = field(cx.vm, tile, name);
            if dirty(cx.vm, corner) {
                insert(cx, result, corner);
            }
        }
    }
    Ok(BridgeOut::Value(result))
}

fn holders(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let mut selected = Vec::new();
    for tile in list_items(cx, args[0])? {
        // A normal DM field read exposes a planned renderer holder on demand.
        // This also covers switching back to legacy lighting in a live world.
        if tile.tag == 0x29 {
            super::lighting::materialize_holder(cx.vm, tile.data);
        }
        let holder = field(cx.vm, tile, crate::engine::lighting::names::HOLDER);
        if dirty(cx.vm, holder) {
            selected.push(holder);
        }
    }
    // Holders are an ordinary sequence. Two turfs can point to the same datum.
    Ok(BridgeOut::Value(make_list(cx, &selected)))
}

/// Boot rows for `engine::report`: `needs_update` reads as false when it is missing.
pub(crate) fn boot_rows(vm: &Vm, off: Option<String>) -> Vec<(String, super::report::State, String)> {
    use super::report::{all, declares, row};
    vec![row(vm, "hull_lighting", "hull_lighting", off, || {
        all(["/datum/light_source", "/datum/lighting_corner", "/datum/lighting_object"]
            .map(|c| declares(vm, c, "needs_update")))
    })]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lighting::{test_light_call, with_lighting_fixture};

    #[test]
    fn discovers_live_work_between_callbacks_in_footprint_order() {
        with_lighting_fixture(0, |vm, _| {
            let list = |items: &[Val]| Val {
                tag: 0x28,
                data: vm.lists().create(items.to_vec(), false),
            };
            let obj = || Val::object(vm.heap().alloc(vm.world.default_area, &[]));
            let a = Val::object(vm.turf_at(1, 1, 1).unwrap());
            let b = Val::object(vm.turf_at(2, 1, 1).unwrap());
            let tiles = list(&[a, b]);
            let [
                carrier,
                deleted,
                carried,
                direct,
                outside,
                corner,
                fresh,
                holder,
            ] = std::array::from_fn(|_| obj());
            for lamp in [carried, direct, outside] {
                vm.set_field_by_name(lamp, "needs_update", Val::num(1.));
            }
            vm.set_field_by_name(carrier, "light_sources", list(&[carried]));
            vm.set_field_by_name(deleted, "light_sources", list(&[outside]));
            vm.set_field_by_name(deleted, "gc_destroyed", Val::num(-2.));
            vm.set_field_by_name(b, "light", direct);
            vm.set_field_by_name(a, CORNERS[3], corner);
            vm.set_field_by_name(b, CORNERS[0], corner);
            vm.set_field_by_name(corner, "affecting", list(&[outside, carried]));
            let read = |name, args: &[Val]| {
                vm.lists()
                    .items(test_light_call(vm, name, args).unwrap().data)
            };
            assert_eq!(
                read("rd_hull_light_sources", &[tiles, list(&[deleted, carrier])]),
                [carried, direct, outside]
            );
            // A source callback creates a new corner ahead of the shared one.
            vm.set_field_by_name(a, CORNERS[0], fresh);
            for c in [corner, fresh] {
                vm.set_field_by_name(c, "needs_update", Val::num(1.));
            }
            assert_eq!(read("rd_hull_light_corners", &[tiles]), [fresh, corner]);
            // A corner callback dirties a holder shared by both tiles.
            vm.set_field_by_name(a, crate::engine::lighting::names::HOLDER, holder);
            vm.set_field_by_name(b, crate::engine::lighting::names::HOLDER, holder);
            vm.set_field_by_name(holder, "needs_update", Val::num(1.));
            assert_eq!(read("rd_hull_light_holders", &[tiles]), [holder, holder]);
        });
    }
}
