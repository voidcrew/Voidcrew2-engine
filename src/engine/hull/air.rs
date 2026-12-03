use super::{BridgeCx, BridgeOut, BridgeResult, Transfer};
use crate::runtime::{Frame, Val, Vm, WORLD_CONTENTS};

impl Transfer<'_, '_> {
    pub(super) fn update_blocked_air(&self, turf: Val, remove: Val) -> Result<(), String> {
        let name = "air_update_turf";
        let update = self.method(turf, name).ok_or("missing air_update_turf")?;
        let args = [Val::num(1.), remove, Val::num(1.)];
        // Old DMBs and custom overrides receive exactly the original arguments.
        let standard = self.vm.proc_paths[update] == "/turf/air_update_turf"
            && self.vm.previous_proc[update].is_none()
            && self.vm.named_arg_slot(update, "rd_hull_transfer") == Some(2)
            && self.is_base(
                turf,
                "immediate_calculate_adjacent_turfs",
                "/turf/proc/immediate_calculate_adjacent_turfs",
            );
        self.invoke(
            update,
            turf,
            name,
            if standard { &args } else { &args[..2] },
        )?;
        Ok(())
    }
}

// LINDA has already evaluated can_atmos_pass(src, src) and found it false.
// No neighbour passability callback is possible on this branch. Handle the
// horizontal prefix only if its signals have no subscribers, before the DM
// loop visits any vertical neighbours or sends the source's final signal.
pub(super) fn prune(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let [turf, adjacent, directions] = args else {
        unreachable!()
    };
    let open = cx.vm.text_to_path("/turf/open");
    let handled = prune_horizontal(cx.vm, cx.frame, *turf, *adjacent, *directions, open);
    Ok(BridgeOut::Value(Val::num(if handled { 1. } else { 0. })))
}

fn prune_horizontal(
    vm: &Vm,
    frame: &Frame,
    turf: Val,
    adjacent: Val,
    directions: Val,
    open: Val,
) -> bool {
    let lists = frame.lists();
    let ordinary = |v: Val| {
        v.tag == 0x28
            && v != WORLD_CONTENTS
            && lists.is_live(v.data)
            && !lists.is_alist(v.data)
            && frame.world.contents.borrow().area_of_view(v.data).is_none()
            && !frame.world.vars_proxies.borrow().contains_key(&v.data)
    };
    if turf.tag != 0x29
        || frame.heap().kind_of(turf.data) != 0x0a
        || open.tag != 0x0a
        || !ordinary(adjacent)
        || !ordinary(directions)
        || vm.field_by_name(turf, "atmos_adjacent_turfs") != Some(adjacent)
        || !vm
            .field_by_name(turf, "blocks_air")
            .is_some_and(|v| vm.truthy(&v))
        || frame.list_keys(directions.data) != [1., 2., 4., 8., 16., 32.].map(Val::num)
    {
        return false;
    }
    // The call is also reachable directly through call_ext. A custom self-pass
    // proc or a forced "yes" can ask neighbours about superconductivity even
    // when blocks_air is set. Only the ordinary blocked self-test is inert.
    let pass = vm.field_by_name(turf, "can_atmos_pass");
    if pass != Some(Val::num(0.)) {
        let method = vm
            .dispatch_classes(turf)
            .and_then(|c| vm.class_method(c, "can_atmos_pass"));
        if pass != Some(Val::num(-1.))
            || !method.is_some_and(|p| {
                vm.proc_paths[p] == "/turf/open/can_atmos_pass" && vm.previous_proc[p].is_none()
            })
        {
            return false;
        }
    }
    let notice = Val {
        tag: 6,
        data: vm.alloc_string("turf_calculated_adjacent_atmos".into()),
    };
    let mut neighbours = [Val::null(); 4];
    for (index, direction) in [1, 2, 4, 8].into_iter().enumerate() {
        let other = vm.step_dir(frame, turf, direction);
        if !vm.istype_value(frame, other, open) {
            continue;
        }
        let listeners = vm
            .field_by_name(other, "_listen_lookup")
            .unwrap_or_else(Val::null);
        if listeners.tag != 0
            && (!ordinary(listeners)
                || lists
                    .get(listeners.data, notice)
                    .is_some_and(|v| vm.truthy(&v)))
        {
            return false;
        }
        let edges = vm
            .field_by_name(other, "atmos_adjacent_turfs")
            .unwrap_or_else(Val::null);
        if edges.tag != 0 && !ordinary(edges) {
            return false;
        }
        neighbours[index] = other;
    }
    for other in neighbours.into_iter().filter(|v| v.tag != 0) {
        vm.dm_sub_inplace(frame, adjacent, other);
        // Read the live list each time in case adjacent turfs share a list.
        if let Some(edges) = vm
            .field_by_name(other, "atmos_adjacent_turfs")
            .filter(|v| v.tag == 0x28)
        {
            vm.dm_sub_inplace(frame, edges, turf);
            if lists.len(edges.data) == 0 {
                vm.set_field_by_name(other, "atmos_adjacent_turfs", Val::null());
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lighting::with_lighting_fixture;
    use crate::runtime::WORLD;

    #[test]
    fn rejects_before_pruning_a_previous_edge_and_preserves_the_live_list() {
        with_lighting_fixture(0, |vm, _| {
            let frame = vm.standalone_frame(WORLD, 0);
            let list = |values| Val {
                tag: 0x28,
                data: vm.lists().create(values, false),
            };
            let at = |x, y| Val::object(vm.turf_at(x, y, 1).unwrap());
            let (source, north, west, far) = (at(3, 3), at(3, 4), at(2, 3), at(1, 1));
            let source_edges = list(vec![north, west, far]);
            let north_edges = list(vec![source]);
            let west_edges = list(vec![source, far]);
            let directions = list([1., 2., 4., 8., 16., 32.].map(Val::num).to_vec());
            let signal = Val {
                tag: 6,
                data: vm.alloc_string("turf_calculated_adjacent_atmos".into()),
            };
            let listeners = list(vec![]);
            vm.lists().set(listeners.data, signal, source);
            vm.set_field_by_name(west, "_listen_lookup", listeners);
            vm.set_field_by_name(source, "blocks_air", Val::num(1.));
            vm.set_field_by_name(source, "can_atmos_pass", Val::num(0.));
            for (tile, edges) in [
                (source, source_edges),
                (north, north_edges),
                (west, west_edges),
            ] {
                vm.set_field_by_name(tile, "atmos_adjacent_turfs", edges);
            }
            let open = vm.text_to_path("/turf"); // All turfs are receivers in this synthetic world.
            let run = || prune_horizontal(vm, &frame, source, source_edges, directions, open);
            assert!(!run());
            assert_eq!(vm.lists().items(source_edges.data), [north, west, far]);
            assert_eq!(vm.lists().items(north_edges.data), [source]);
            vm.set_field_by_name(west, "_listen_lookup", Val::null());
            vm.set_field_by_name(source, "can_atmos_pass", Val::num(1.));
            assert!(!run());
            assert_eq!(vm.lists().items(source_edges.data), [north, west, far]);
            vm.set_field_by_name(source, "can_atmos_pass", Val::num(0.));
            assert!(run());
            assert_eq!(vm.lists().items(source_edges.data), [far]);
            assert_eq!(
                vm.field_by_name(north, "atmos_adjacent_turfs"),
                Some(Val::null())
            );
            assert_eq!(
                vm.field_by_name(west, "atmos_adjacent_turfs"),
                Some(west_edges)
            );
            assert_eq!(vm.lists().items(west_edges.data), [far]);
        });
    }
}
