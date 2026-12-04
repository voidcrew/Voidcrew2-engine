use super::{BridgeCx, BridgeOut, BridgeResult, arg_class, list_items, make_list};
use crate::runtime::{Val, classes_under};
use std::collections::HashSet;
use std::sync::OnceLock;

/// Return the distinct objects of either class on the supplied client screens.
/// Only class ancestry is cached. Membership, deletion and the contents of a
/// shared display can change between two calls in the same DM tick.
pub(super) fn objects(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let roots = [arg_class(cx, args, 1)?, arg_class(cx, args, 2)?];
    let mut screens = Vec::new();
    for viewer in list_items(cx, args[0])? {
        match cx.vm.field_by_name(viewer, "screen") {
            Some(screen) if screen.tag == 0x28 => screens.push(screen.data),
            None | Some(Val { tag: 0, .. }) => {}
            _ => return Ok(BridgeOut::Value(Val::null())),
        }
    }
    if screens.is_empty() {
        return Ok(BridgeOut::Value(make_list(cx, &[])));
    }
    let mut cache = cx.vm.engine.bridge.screen_classes.borrow_mut();
    if cache.as_ref().is_none_or(|(key, _)| *key != roots) {
        let paths = roots.map(|id| cx.vm.class_paths[id as usize].as_str());
        *cache = Some((roots, classes_under(cx.vm.class_paths, &cx.vm.world.class_parents, &paths)));
    }
    let classes = &cache.as_ref().unwrap().1;
    const CHUNK: usize = 8;
    let chunks: Vec<_> = (0..screens.len().div_ceil(CHUNK)).map(|_| OnceLock::new()).collect();
    cx.vm.engine.jobs.with_frozen_world(cx.vm.world.shared(), |world, workers| {
        workers.par_for(screens.len(), CHUNK, |index, range, _| {
            chunks[index].get_or_init(|| {
                let mut found = Vec::new();
                for &screen in &screens[range] {
                    // The ordinary client.screen setter produces a positional
                    // list. Let DM iterate any unusual native list view.
                    if world.lists().is_alist(screen) || screen == crate::runtime::WORLD_CONTENTS.data
                        || world.area_of_view(screen).is_some() || world.vars_proxy(screen).is_some()
                    {
                        return None;
                    }
                    for item in world.lists().positions(screen)? {
                        if item.tag == 0x29
                            && let Some(class) = world.class_of(item.data)
                            && classes.get(class as usize) == Some(&true)
                        {
                            found.push(*item);
                        }
                    }
                }
                Some(found)
            });
        });
    });
    let mut seen = HashSet::new();
    let mut displays = Vec::new();
    for chunk in chunks {
        let Some(objects) = chunk.into_inner().expect("joined screen scan") else {
            return Ok(BridgeOut::Value(Val::null()));
        };
        displays.extend(objects.into_iter().filter(|v| seen.insert(v.data)));
    }
    Ok(BridgeOut::Value(make_list(cx, &displays)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{BUILTIN_CLIENT_CLASS, with_test_vm};

    #[test]
    fn shared_display_is_returned_once_and_screen_changes_are_immediate() {
        with_test_vm(|vm| {
            let frame = vm.standalone_frame(Val::null(), 0);
            let cx = BridgeCx { vm, frame: &frame, depth: 0, func: "rd_screen_objects" };
            let viewers: Vec<_> = (0..10)
                .map(|_| Val::object(vm.heap().alloc(BUILTIN_CLIENT_CLASS, &[]))).collect();
            let display = Val::object(vm.heap().alloc(4, &[])); // /obj/probe
            let picture = Val::object(vm.heap().alloc(10, &[])); // /mob
            let other = Val::object(vm.heap().alloc(7, &[])); // /image
            let screens: Vec<_> = viewers.iter().map(|&v| {
                let screen = make_list(&cx, &[other, display]);
                vm.set_field_by_name(v, "screen", screen);
                screen
            }).collect();
            let args = [make_list(&cx, &viewers), Val { tag: 9, data: 3 }, Val { tag: 8, data: 10 }];
            let read = || match objects(&cx, &args).unwrap() {
                BridgeOut::Value(result) => list_items(&cx, result).unwrap(),
                _ => unreachable!(),
            };
            assert_eq!(read(), [display]);
            vm.lists().append(screens[9].data, &[picture], &[]);
            assert_eq!(read(), [display, picture]);
            for v in viewers {
                vm.set_field_by_name(v, "screen", Val::null());
            }
            assert!(read().is_empty());
        });
    }
}
