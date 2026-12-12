//! Exercise real writes, physical reachability and scheduler reclamation on a coordinate map.
use super::*;
use crate::engine::{
    bridge, level,
    tiles::{Proto, TileMap, tile_id},
};
use crate::runtime::state::multi_vm_tests::with_test_vm;
use std::cell::Cell;
use std::rc::Rc;

mod frozen_read;

thread_local! {
    pub(super) static GUARDED: Cell<bool> = const { Cell::new(false) };
}

const WIDTH: u16 = 19;
const HEIGHT: u16 = 18;

fn with_tiles(test: impl FnOnce(&mut Vm<'_>, &TileMap, Proto)) {
    with_test_vm(|vm| {
        let class = vm.world.default_turf;
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto { class, area };
        let air = vm.alloc_name("atmos_adjacent_turfs");
        let listener = vm.alloc_name("_listen_lookup");
        let world = Rc::get_mut(&mut vm.world).unwrap();
        let mut map = TileMap::new(
            vm.type_field,
            vm.density_id,
            vm.opacity_id,
            vec![],
            world.ref_counts.clone(),
            world.next_object_creation.clone(),
        );
        map.listener_fields.push(listener);
        map.adj_fields.push(air);
        let tiles=Rc::new(map);
        tiles.resize_xy(WIDTH, HEIGHT);
        tiles.grow_z(1, proto);
        world.bindings = tiles.bindings.clone();
        world.tiles = Some(tiles.clone());
        let grid = world.grid.get_mut();
        grid.dimensions = (WIDTH.into(), HEIGHT.into(), 1);
        grid.turfs.clear();
        grid.positions.tiles = Some(tiles.clone());
        world.contents.get_mut().tiles = Some(tiles.clone());
        world.class_var_order[class as usize].extend([vm.name_id, air]);

        let _binding = vm.exec.bind_world(&vm.world);
        GUARDED.set(true);
        vm.rebuild_ref_counts();
        test(vm, &tiles, proto);
        GUARDED.set(false);
    });
}

#[test]
fn memory_census_counts_grid_turfs_separately_from_arena_slots() {
    with_tiles(|vm, _, _| {
        let heap = vm.heap();
        let slots = heap.arena_len();
        let live = (0..slots).filter(|&id| heap.class_of(id).is_some()).count();
        let turfs = usize::from(WIDTH) * usize::from(HEIGHT);
        assert!(turfs > slots as usize);
        let detail = vm.memory_sample("tile-census-test", None, None);
        assert_eq!(detail["object_slots"], slots);
        assert_eq!(detail["live_objects"], live);
        assert_eq!(detail["dead_objects"], slots as usize - live);
        assert_eq!(detail["virtual_turfs"], turfs);
        assert!(detail["stores"]["zero_stored_counts"]["live_objects"].as_u64().unwrap() <= live as u64);
    });
}

fn with_large_tiles(test: impl FnOnce(&Vm<'_>, &TileMap, Proto)) {
    with_tiles(|vm, tiles, proto| {
        vm.world.ref_counts.borrow_mut().enter_large_world();
        test(vm, tiles, proto);
    });
}

fn datum(vm: &Vm) -> Val {
    let class = vm.class_paths.iter().position(|s| s == "/datum").unwrap();
    Val::object(vm.heap().alloc(class as u32, &[]))
}

#[test]
fn ephemeral_native_datums_release_after_the_last_owner_and_preserve_queued_sound() {
    with_large_tiles(|vm, _, _| {
        let frame = vm.standalone_frame(WORLD, 0);
        let sound = vm.builtin_datum_new("/sound", &[], &frame).unwrap();
        let volume = vm.alloc_name("volume");
        vm.heap().set(sound.data, volume, Val::num(37.0));
        let play = vm.sound_fields(sound).unwrap();
        let expected = play.volume;
        vm.outbound.borrow_mut().push(Outbound::Sound { clients: vec![14], sound: play });
        let icon = Val::object(vm.heap().alloc(vm.class_by_path("/icon").unwrap() as u32, &[]));
        let sound_ref = vm.ref_text(sound);
        let icon_ref = vm.ref_text(icon);
        let holder = vm.lists().create_pinned(vec![sound, icon], false);
        tick(vm);
        assert_eq!(vm.locate_text_ref(&sound_ref, false).0, sound);
        assert_eq!(vm.locate_text_ref(&icon_ref, false).0, icon);
        vm.lists().kill(holder);
        let roots = HostRoots::enter(&vm.exec);
        roots.add(icon);
        tick(vm);
        assert!(!vm.heap().exists(sound.data));
        assert!(vm.heap().exists(icon.data));
        assert!(matches!(&vm.outbound.borrow()[0], Outbound::Sound { clients, sound }
            if clients == &[14] && sound.volume == expected));
        drop(roots);
        tick(vm);
        assert_eq!(vm.locate_text_ref(&sound_ref, false).0, Val::null());
        assert_eq!(vm.locate_text_ref(&icon_ref, false).0, Val::null());
    });
}

fn tick(vm: &Vm) {
    vm.now.set(vm.now.get() + 1);
    vm.collect_tick();
}

fn assert_ownership(vm: &Vm, value: Val, expected: u32) {
    let mut counts = vm.world.ref_counts.borrow_mut();
    let stored = if value.tag == 0x29 {
        counts.object(value.data)
    } else {
        counts.list(value.data)
    };
    assert_eq!(stored, expected, "maintained count");
    counts.refresh_edges(vm);
    assert_eq!(
        counts.edges.might_hold(value),
        expected != 0,
        "incremental physical index"
    );
    // Also exercise initial indexing of an already-populated map.
    let mut cold = edges::Edges::default();
    cold.refresh(vm, &counts.vars_memos);
    assert_eq!(cold.might_hold(value), expected != 0, "cold physical index");
    drop(counts);
    let mut walk = vm.walk();
    walk.run(|_| {});
    assert_eq!(
        walk.reachable(value.tag, value.data),
        expected != 0,
        "forward mark"
    );
    let frame = vm.standalone_frame(WORLD, 0);
    assert_eq!(
        vm.refcount_walk(&frame, &[], value),
        expected,
        "physical reference count"
    );
}

fn bind(vm: &Vm, field: &str, kind: &str) {
    let frame = vm.standalone_frame(WORLD, 0);
    let text = |s: &str| Val {
        tag: 0x06,
        data: vm.alloc_string(s.to_owned()),
    };
    let list = |items| Val {
        tag: 0x28,
        data: vm.lists().create(items, false),
    };
    let row = list(vec![
        Val {
            tag: 0x0a,
            data: vm.world.default_turf,
        },
        text(field),
        text("tile"),
        text(kind),
    ]);
    bridge::try_call(
        vm,
        &frame,
        0,
        text("rustdream"),
        text("byond:rd_var_bind"),
        &[list(vec![row])],
    )
    .expect("binding bridge")
    .expect("valid turf binding");
}

fn release(vm: &Vm, proto: Proto) {
    assert_eq!(
        level::release(vm, 1, 1, 1, WIDTH, HEIGHT, proto)
            .unwrap()
            .tiles,
        usize::from(WIDTH) * usize::from(HEIGHT)
    );
}

#[test]
fn tile_field_owns_a_datum_until_class_replacement() {
    with_large_tiles(|vm, _, proto| {
        let tile = tile_id(WIDTH, HEIGHT, 1);
        let target = datum(vm);
        assert_ownership(vm, target, 0);
        vm.heap().allocated_set(tile, vm.name_id, target);
        assert_ownership(vm, target, 1);
        tick(vm);
        assert!(vm.heap().exists(target.data));
        vm.heap().replace(tile, proto.class, &[]);
        assert_ownership(vm, target, 0);
        tick(vm);
        assert!(!vm.heap().exists(target.data));
        assert!(vm.heap().exists(tile));
    });
}

#[test]
fn image_is_held_by_its_aliased_view_until_the_alias_drops() {
    with_large_tiles(|vm, _, _| {
        let tile = tile_id(1, 1, 1);
        let class = vm.world.dir_set.image_class().unwrap();
        let loc = vm.alloc_name("loc");
        let id = vm.heap().alloc(class, &[(loc, Val::object(tile)), (vm.type_field, Val { tag: 0x3f, data: class })]);
        let frame = vm.standalone_frame(WORLD, 0);
        vm.own_installed_underlay(&frame, id, Val::null());
        let view = vm.heap().own(id, vm.special_list_ids()[1]).unwrap();
        vm.heap().set(tile, vm.name_id, view);
        tick(vm);
        assert!(vm.heap().exists(id));
        vm.record_image_update(id, Fields::default(), 0);
        vm.heap().unset(tile, vm.name_id);
        tick(vm);
        assert!(!vm.heap().exists(id));
        drop(vm.take_plain_image_events());
        tick(vm);
        assert!(!vm.heap().exists(id));
        assert!(!vm.lists().is_live(view.data));
        assert!(vm.heap().exists(tile));
        assert!(vm.world.dir_set.take_attached_images(tile).is_none());
    });
}

fn column_lifetime(kind: &str, packed: bool) {
    with_large_tiles(|vm, tiles, proto| {
        let tile = tile_id(WIDTH, HEIGHT, 1);
        let target = datum(vm);
        // Bind after the DM write to exercise migration as well as direct writes.
        vm.heap().set(tile, vm.name_id, target);
        bind(vm, "name", kind);
        let member = tiles.bindings.member(proto.class, vm.name_id).unwrap();
        assert_eq!(tiles.bindings.own(tile, member), packed.then_some(target));
        assert_eq!(tiles.raw_own(tile, vm.name_id), (!packed).then_some(target));
        assert_ownership(vm, target, 1);
        tick(vm);
        assert!(vm.heap().exists(target.data));
        release(vm, proto);
        assert_ownership(vm, target, 0);
        tick(vm);
        assert!(!vm.heap().exists(target.data));
    });
}

#[test]
fn bound_val_column_owns_a_datum_until_level_release() {
    column_lifetime("val", true);
}

#[test]
fn spilled_integer_binding_owns_a_datum_until_level_release() {
    column_lifetime("u8", false);
}

#[test]
fn palette_column_counts_shared_cells_and_preserves_the_outside_cell() {
    with_large_tiles(|vm, _, proto| {
        bind(vm, "name", "palette8");
        let target = datum(vm);
        vm.heap().set(tile_id(1, 1, 1), vm.name_id, target);
        vm.heap().set(tile_id(WIDTH, HEIGHT, 1), vm.name_id, target);
        assert_ownership(vm, target, 2);
        level::release(vm, 1, 1, 1, 1, 1, proto).unwrap();
        assert_ownership(vm, target, 1);
        tick(vm);
        assert!(vm.heap().exists(target.data));
        release(vm, proto);
        assert_ownership(vm, target, 0);
        tick(vm);
        assert!(!vm.heap().exists(target.data));
    });
}

#[test]
fn registered_image_owns_one_reference_across_install_override_and_release() {
    with_large_tiles(|vm, tiles, proto| {
        let shared = datum(vm);
        let field = vm.name_id;
        let define = || {
            tiles
                .define_image(proto.class, vec![(field, shared)], HashMap::new())
                .unwrap()
        };
        assert_ownership(vm, shared, 0);
        let image = define();
        assert_eq!(define(), image);
        assert_ownership(vm, shared, 1);
        tick(vm);
        let rect = level::Rect {
            z: 1,
            x: 1,
            y: 1,
            w: WIDTH,
            h: HEIGHT,
        };
        let cells = vec![
            level::Cell {
                image,
                ..Default::default()
            };
            rect.ids().count()
        ];
        let look = level::LookKey {
            class: proto.class,
            image,
            junction: 0,
            variant: 0,
        };
        let install = || {
            tiles.replace_rect(
                rect,
                proto,
                Some((&cells, &[proto.class], &[proto.area], &[look])),
            )
        };
        install();
        let local = datum(vm);
        let tile = tile_id(WIDTH, HEIGHT, 1);
        assert_eq!(vm.heap().set(tile, field, local), Some(shared));
        assert_ownership(vm, local, 1);
        assert_ownership(vm, shared, 1);
        let mut holders = Vec::new();
        vm.debug_holders(shared, |id| holders.push(id));
        assert!(holders.is_empty(), "the registered row owns the shared value");
        vm.debug_holders(local, |id| holders.push(id));
        assert_eq!(holders, [tile]);
        tick(vm);
        release(vm, proto);
        assert_ownership(vm, local, 0);
        assert_ownership(vm, shared, 1);
        tick(vm);
        assert!(!vm.heap().exists(local.data));
        assert!(vm.heap().exists(shared.data));
        install();
        assert_eq!(vm.heap().own(tile, field), Some(shared));
        assert_ownership(vm, shared, 1);
    });
}

#[test]
fn published_image_survives_its_dm_owners_and_notifies_the_wire_on_death() {
    with_large_tiles(|vm, _, _| {
        let f = vm.standalone_frame(WORLD, 0);
        let image = vm.new_image(&f, &[], Val::null()).unwrap();
        let tile = tile_id(1, 1, 1);
        vm.heap().set(image.data, vm.world.loc_id_spatial, Val::object(tile));
        let list = vm.lists().create_pinned(vec![], false);
        vm.register_client_images(100, list);
        vm.client_images_add(&f, list, image).unwrap();
        vm.watch_wire_image(image.data);
        drop(vm.take_plain_image_events());
        tick(vm);
        assert_eq!(vm.ref_target(0x0d, image.data), image);
        vm.heap().set(tile, vm.name_id, image);
        assert!(vm.client_images_remove(&f, list, image));
        drop(vm.take_plain_image_events());
        vm.released_wire_image(image.data);
        vm.client_images_add(&f, list, image).unwrap();
        vm.watch_wire_image(image.data);
        assert!(vm.client_images_remove(&f, list, image));
        vm.record_image_update(image.data, vm.fields_of(image.data), 8);
        tick(vm);
        assert_eq!(vm.ref_target(0x0d, image.data), image, "a DM holder can still re-add it");
        vm.heap().unset(tile, vm.name_id);
        for _ in 0..4 { tick(vm); }
        assert_eq!(vm.ref_target(0x0d, image.data), Val::null());
        assert_eq!(vm.take_deleted_wire_images(), [image.data]);
        assert!(vm.world.dir_set.take_attached_images(tile).is_none());
        assert_eq!(vm.world.dir_set.bits(image.data), Default::default());
    });
}

#[test]
fn released_image_preserves_overlay_and_vars_aliases_and_retires_its_vis_view() {
    with_large_tiles(|vm, _, _| {
        let world_frame = vm.standalone_frame(WORLD, 0);
        let image = vm.new_image(&world_frame, &[], Val::null()).unwrap();
        let f = vm.standalone_frame(image, 0);
        let [over, _, _, _, vis, ..] = vm.special_list_ids();
        vm.ensure_overlay_list(&f, &Var::Field(over));
        let old_view = vm.heap().own(image.data, over).unwrap();
        let replacement = Val { tag: 0x28, data: vm.lists().create(vec![], false) };
        let new_view = vm.overlay_assign(&f, &Var::Field(over), replacement).unwrap();
        vm.heap().set(image.data, over, new_view);
        assert_ne!(old_view, new_view);
        let vars = make_vars_list(&f);
        assert!(vm.ensure_vis_field(&f, vis));
        let visual = vm.heap().own(image.data, vis).unwrap();
        let child = Val::object(vm.heap().alloc(3, &[]));
        assert!(vm.vis_add_value(visual, child));
        let child_locs = vm.world.contents.borrow().vis.locs_list(child.data).unwrap();

        let tiles = [tile_id(1, 1, 1), tile_id(2, 1, 1), tile_id(3, 1, 1), tile_id(4, 1, 1)];
        for (id, value) in tiles.into_iter().zip([old_view, vars, visual, child]) {
            vm.heap().set(id, vm.name_id, value);
        }
        vm.watch_wire_image(image.data);
        vm.released_wire_image(image.data);
        tick(vm);
        assert!(vm.heap().exists(image.data));
        vm.heap().unset(tiles[1], vm.name_id);
        tick(vm);
        assert!(vm.heap().exists(image.data), "the alias to a replaced overlay still targets the owner");
        assert_eq!(vm.overlay_list_owner(old_view.data), Some((image.data, false)));
        vm.heap().unset(tiles[0], vm.name_id);
        tick(vm);
        assert!(vm.heap().exists(image.data), "the stored vis_contents alias holds its owner");
        vm.heap().unset(tiles[2], vm.name_id);
        for _ in 0..4 { tick(vm); }
        assert!(!vm.heap().exists(image.data));
        assert!(vm.overlay_list_owner(old_view.data).is_none());
        assert!(vm.overlay_list_owner(new_view.data).is_none());
        assert!(vm.world.contents.borrow().vis.view(visual.data).is_none());
        assert!(!vm.lists().contains(child_locs, image));
        assert_eq!(vm.take_deleted_wire_images(), [image.data]);
    });
}

#[test]
fn only_the_remembered_animation_operand_holds_an_unlinked_image() {
    with_large_tiles(|vm, _, _| {
        let mut f = vm.standalone_frame(WORLD, 0);
        let start = |f: &mut Frame| {
            let image = vm.new_image(f, &[], Val::null()).unwrap();
            let args = vm.lists().create(vec![image, Val::num(100.0)], false);
            vm.animate_op(f, Val { tag: 0x28, data: args }, 0).unwrap();
            vm.lists().cut(args, 0..2);
            vm.watch_wire_image(image.data);
            vm.released_wire_image(image.data);
            image
        };
        let active = start(&mut f);
        super::super::animate::clear_last_target(&vm.world);
        tick(vm);
        assert!(!vm.heap().exists(active.data));
        assert!(!vm.world.animations.has_steps(active.data));
        let remembered = start(&mut f);
        vm.null_animate_op(&mut f, remembered).unwrap();
        tick(vm);
        assert!(vm.heap().exists(remembered.data), "an implicit continuation still names its target");
        super::super::animate::clear_last_target(&vm.world);
        drop(vm.take_animate_image_events());
        for _ in 0..4 { tick(vm); }
        assert!(!vm.heap().exists(active.data));
        assert!(!vm.heap().exists(remembered.data));
    });
}

#[test]
fn queued_and_parked_input_choices_keep_the_original_image_alive() {
    with_large_tiles(|vm, _, _| {
        let f = vm.standalone_frame(WORLD, 0);
        let image = vm.new_image(&f, &[], Val::null()).unwrap();
        vm.watch_wire_image(image.data);
        vm.released_wire_image(image.data);
        vm.outbound.borrow_mut().push(Outbound::InputPrompt {
            client: 100, id: 9, title: String::new(), default: String::new(),
            message: String::new(), mask: 0, filter: 0, filter_kind: 0,
            choices: vec![("image".into(), 0x0d, image.data, image)],
        });
        tick(vm);
        assert!(vm.heap().exists(image.data));
        vm.pending.borrow_mut().push(TaskState {
            frames: vec![], wake: u64::MAX, winget: None,
            prompt: Some(PromptWait { id: 9, choices: vec![image] }),
        });
        vm.outbound.borrow_mut().clear();
        tick(vm);
        assert_eq!(vm.ref_target(0x0d, image.data), image);
        vm.resolve_prompt(9, PromptValue::ListIndex(0));
        for _ in 0..4 { tick(vm); }
        assert!(!vm.heap().exists(image.data));
    });
}

#[test]
fn a_tag_holds_an_unowned_image_and_a_private_filters_list_expires() {
    with_large_tiles(|vm, _, _| {
        let f = vm.standalone_frame(WORLD, 0);
        let unannounced = vm.new_image(&f, &[], Val::null()).unwrap();
        let tagged = vm.new_image(&f, &[], Val::null()).unwrap();
        let tag = vm.alloc_name("tag");
        vm.heap().set(tagged.data, tag, Val { tag: 0x06, data: vm.alloc_name("published") });
        let filtered = vm.new_image(&f, &[], Val::null()).unwrap();
        let filters = vm.special_list_ids()[3];
        vm.ensure_overlay_list(&vm.standalone_frame(filtered, 0), &Var::Field(filters));
        for image in [tagged, filtered] {
            vm.watch_wire_image(image.data);
            vm.released_wire_image(image.data);
        }
        for _ in 0..4 { tick(vm); }
        assert!(!vm.heap().exists(unannounced.data));
        assert!(vm.heap().exists(tagged.data));
        assert!(!vm.heap().exists(filtered.data));
    });
}

#[test]
fn tile_contents_and_native_views_survive_only_while_owned() {
    with_large_tiles(|vm, _, proto| {
        let tile = tile_id(WIDTH, HEIGHT, 1);
        let frame = vm.standalone_frame(Val::object(tile), 0);
        let member = Val::object(vm.heap().alloc(3, &[])); // /obj in the fixture.
        set_loc(&frame, member.data, Val::object(tile));
        let vars = make_vars_list(&frame);
        let vis_field = vm.alloc_name("vis_contents");
        assert!(vm.ensure_vis_field(&frame, vis_field));
        let vis = vm.heap().get(tile, vis_field).unwrap();
        vm.heap().unset(tile, vis_field); // Only the native vis slot remains.
        for value in [member, vars, vis] {
            assert_ownership(vm, value, 1);
        }
        tick(vm);
        assert!(
            vm.heap().exists(member.data)
                && vm.lists().is_live(vars.data)
                && vm.lists().is_live(vis.data)
        );
        set_loc(&frame, member.data, Val::null());
        release(vm, proto);
        for value in [member, vars, vis] {
            assert_ownership(vm, value, 0);
        }
        tick(vm);
        assert!(!vm.heap().exists(member.data));
        assert!(
            !vm.lists().is_live(vars.data) && !vm.world.vars_proxies.borrow().contains_key(&vars.data)
        );
        assert!(!vm.lists().is_live(vis.data));
    });
}

#[test]
#[should_panic(expected = "reachable collector candidate")]
fn guard_rejects_a_false_zero_on_a_bound_tile_field() {
    with_large_tiles(|vm, _, _| {
        bind(vm, "name", "val");
        let target = datum(vm);
        let tile = tile_id(WIDTH, HEIGHT, 1);
        vm.world.ref_counts.borrow_mut().refresh_edges(vm);
        vm.heap().set(tile, vm.name_id, target);
        vm.world.ref_counts.borrow_mut().remove(target); // Only the maintained count is wrong.
        tick(vm);
    });
}

#[test]
fn releasing_image_air_adjacency_drops_only_the_removed_lists() {
    with_large_tiles(|vm, tiles, proto| {
        let name = "atmos_adjacent_turfs";
        bind(vm, name, "val");
        let field = vm.string_ids(name)[0];
        let mut lists = Vec::new();
        // Three image turfs have one mutable adjacency list each. Their keys
        // are stable coordinate handles, including the coordinate being released.
        for x in 1..=3 {
            let id = vm.lists().create(Vec::new(), false);
            for neighbour in [x - 1, x + 1].into_iter().filter(|n| (1..=3).contains(n)) {
                vm.lists()
                    .set(id, Val::object(tile_id(neighbour, 1, 1)), Val::num(1.));
            }
            let value = Val {
                tag: 0x28,
                data: id,
            };
            vm.heap().set(tile_id(x, 1, 1), field, value);
            lists.push(value);
        }
        tick(vm);
        for &list in &lists {
            assert_ownership(vm, list, 1);
        }

        level::release(vm, 1, 1, 1, 1, 1, proto).unwrap();
        assert_ownership(vm, lists[0], 0);
        assert_ownership(vm, lists[1], 1);
        assert_eq!(
            vm.lists().items(lists[1].data),
            [Val::object(tile_id(3, 1, 1))]
        );
        tick(vm);
        assert!(!vm.lists().is_live(lists[0].data));

        level::release(vm, 1, 2, 1, 1, 1, proto).unwrap();
        assert_eq!(tiles.own(tile_id(3, 1, 1), field), Some(Val::null()));
        for &list in &lists[1..] {
            assert_ownership(vm, list, 0);
        }
        tick(vm);
        assert!(lists.iter().all(|list| !vm.lists().is_live(list.data)));
    });
}

#[test]
fn a_small_world_releases_a_replaced_vars_view_after_its_external_alias() {
    with_tiles(|vm, _, proto| {
        let tile = tile_id(1, 1, 1);
        let outside = tile_id(WIDTH, HEIGHT, 1);
        let frame = vm.standalone_frame(Val::object(tile), 0);
        let old = make_vars_list(&frame);
        let other = make_vars_list(&vm.standalone_frame(Val::object(outside), 0));
        vm.heap().set(outside, vm.name_id, old);
        level::release(vm, 1, 1, 1, WIDTH - 1, HEIGHT, proto).unwrap();
        let new = make_vars_list(&frame);
        assert_ne!(old, new);
        tick(vm);
        for value in [old, new, other] {
            assert_ownership(vm, value, 1);
        }
        vm.heap().unset(outside, vm.name_id);
        tick(vm);
        assert!(!vm.lists().is_live(old.data) && !vm.world.vars_proxies.borrow().contains_key(&old.data));
        assert!(vm.lists().is_live(new.data) && vm.lists().is_live(other.data));
    });
}

#[test]
fn finished_air_pairs_have_independent_counted_lists() {
    with_large_tiles(|vm, _, _| {
        use crate::engine::planet::bridge::v2::air::publish;
        use crate::engine::level::reciprocal;
        assert!(reciprocal(4, 8, 2));
        assert!(!reciprocal(4, 4, 2));
        bind(vm, "atmos_adjacent_turfs", "val");
        let field = vm.string_ids("atmos_adjacent_turfs")[0];
        let a = tile_id(2,2,1);
        let b = tile_id(3,2,1);
        let shared = Val { tag: 0x28, data: vm.lists().create(vec![], false) };
        for id in [a,b] { vm.heap().set(id, field, shared); }
        publish(vm, [(a, vec![b]), (b, vec![a])].into());
        let left = vm.heap().get(a, field).unwrap();
        let right = vm.heap().get(b, field).unwrap();
        assert_ne!(left, right);
        assert_eq!(right, shared);
        assert_ownership(vm, shared, 1);
        for (value, target) in [(left,b),(right,a)] {
            assert_ownership(vm, value, 1);
            assert_eq!(vm.lists().get(value.data, Val::object(target)), Some(Val::num(1.)));
        }
        vm.lists().cut(left.data, 0..1);
        assert_eq!(vm.lists().len(right.data), 1);
    });
}

#[test]
fn releasing_upper_turf_unlinks_below_and_horizontal_without_losing_other_edges() {
    with_large_tiles(|vm, tiles, proto| {
        tiles.grow_z(3, proto);
        bind(vm, "atmos_adjacent_turfs", "val");
        let field = vm.string_ids("atmos_adjacent_turfs")[0];
        let upper = tile_id(2,2,2);
        let below = tile_id(2,2,1);
        let above = tile_id(2,2,3);
        let side = tile_id(3,2,2);
        let retained = tile_id(3,2,1);
        let mut original = Vec::new();
        for (id, edges) in [(upper,vec![below,side,above]),(side,vec![upper]),
            (below,vec![upper,retained]),(above,vec![upper])] {
            let list = Val { tag: 0x28, data: vm.lists().create(vec![], false) };
            for other in edges { vm.lists().set(list.data,Val::object(other),Val::num(1.)); }
            vm.heap().set(id,field,list);
            original.push(list);
        }
        level::release(vm,2,2,2,1,1,proto).unwrap();
        assert_eq!(vm.heap().get(below,field),Some(original[2]));
        assert_eq!(vm.lists().items(original[2].data),[Val::object(retained)]);
        assert_eq!(vm.lists().get(original[2].data,Val::object(retained)),Some(Val::num(1.)));
        for id in [side,above] { assert_eq!(vm.heap().get(id,field),Some(Val::null())); }
        for (i,list) in original.into_iter().enumerate() { assert_ownership(vm,list,u32::from(i==2)); }
    });
}

mod level_bands;

#[test]
fn parallel_value_scan_marks_tile_fields_bound_columns_and_objects() {
    with_large_tiles(|vm, tiles, proto| {
        let statics = vm.strings.len() as u32;
        let text = |s: &str| Val { tag: 0x06, data: vm.alloc_string(s.into()) };
        let (on_tile, in_column, on_object) = (text("wp202 tile field"), text("wp202 bound column"), text("wp202 object"));
        let tile = tile_id(WIDTH, HEIGHT, 1);
        let other = tile_id(1, 1, 1);
        let field = vm.alloc_name("wp202_tile_field");
        vm.heap().set(tile, field, on_tile);
        vm.heap().set(other, vm.name_id, in_column);
        bind(vm, "name", "val");
        vm.heap().alloc(vm.world.default_area, &[(field, on_object)]);
        vm.request_unload_collection();
        vm.warm_field_pages();
        // In tests the parallel mark is followed by the serial one and must cover it (M11).
        // Job pool, then own threads (RUSTYOND_VALUE_GC_THREADS); each also checked against the serial mark.
        for threads in [0, 1, 3] {
            let (m, _, _, _) = vm.mark_values_on(threads).expect("quiescent");
            for v in [on_tile, in_column, on_object] {
                assert!(m.strings[0].get((v.data - statics) as usize), "{} not marked with {threads} threads", vm.string_of(v.data));
            }
        }
        // Writes into an already-set sparse row or a bound column often leave
        // the tile's flags unchanged. Old and new IDs must match a fresh walk.
        let changed = text("wp221 replaced column");
        vm.heap().set(other, vm.name_id, changed);
        vm.heap().unset(tile, field);
        let marked = |value: Val| {
            use crate::runtime::reclaim::ListWalk;
            let i = (value.data - statics) as usize;
            let cached = vm.mark_values_with(0, ListWalk::SkipClean).unwrap().0.strings[0].get(i);
            assert_eq!(cached, vm.mark_values_with(0, ListWalk::Rows).unwrap().0.strings[0].get(i));
            cached
        };
        assert!(marked(changed));
        assert!(!marked(in_column));
        assert!(!marked(on_tile));
        vm.now.set(vm.now.get() + 1);
        vm.warm_field_pages();
        tiles.replace_rect(level::Rect { z: 1, x: 1, y: 1, w: WIDTH, h: HEIGHT }, proto, None);
        assert!(!marked(changed));
    });
}

#[test]
fn value_scan_rollback_preserves_the_serial_marks() {
    crate::engine::with_feature_disabled("value_gc_page_cache", parallel_value_scan_marks_tile_fields_bound_columns_and_objects);
}

#[test]
fn bulk_image_locations_use_live_link_list_contents_and_preserve_delete_notifications() {
    for snapshot in [false, true] {
        with_tiles(|vm, _, _| {
            let f = vm.standalone_frame(WORLD, 0);
            let target = vm.heap().alloc(vm.class_by_path("/obj").unwrap() as u32, &[]);
            let image = vm.new_image(&f, &[], Val::null()).unwrap();
            let ordinary = datum(vm);
            let loc = vm.alloc_name("loc");
            for member in [image, ordinary] {
                vm.heap().set(member.data, loc, Val::object(target));
            }
            let list = vm.lists().create_pinned(vec![], false);
            vm.register_client_images(100, list);
            vm.client_images_add(&f, list, image).unwrap();
            // Ordinary aliased list writes can bypass the image-specific methods.
            vm.lists().append(list, &[ordinary], &[]);
            vm.take_plain_image_events();
            let locations = snapshot.then(|| vm.client_image_locations(&f));
            let empty = vm.heap().alloc(vm.class_by_path("/obj").unwrap() as u32, &[]);
            vm.delete_movable_with_image_locations(&f, empty, locations.as_ref());
            assert!(vm.take_plain_image_events().is_empty());
            vm.delete_movable_with_image_locations(&f, target, locations.as_ref());
            let changed: Vec<_> = vm.take_plain_image_events().into_iter().filter_map(|event| match event {
                crate::runtime::client_images::ImageEvent::Update { image, .. } => Some(image),
                _ => None,
            }).collect();
            assert_eq!(changed, [image.data, ordinary.data]);
            for member in [image, ordinary] {
                assert_eq!(vm.heap().get(member.data, loc), Some(Val::null()));
            }
        });
    }
}
