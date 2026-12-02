//! Exercise real writes, physical reachability and scheduler reclamation on a coordinate map.
use super::*;
use crate::engine::{
    bridge, level,
    tiles::{Proto, TileMap, tile_id},
};
use crate::runtime::state::multi_vm_tests::with_test_vm;
use std::cell::Cell;
use std::rc::Rc;

thread_local! {
    pub(super) static GUARDED: Cell<bool> = const { Cell::new(false) };
}

const WIDTH: u16 = 19;
const HEIGHT: u16 = 18;

fn with_tiles(test: impl FnOnce(&Vm<'_>, &TileMap, Proto)) {
    with_test_vm(|vm| {
        let class = vm.world.default_turf;
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto { class, area };
        let world = Rc::get_mut(&mut vm.world).unwrap();
        let tiles = Rc::new(TileMap::new(
            vm.type_field,
            vm.density_id,
            vm.opacity_id,
            vec![],
            world.ref_counts.clone(),
            world.next_object_creation.clone(),
        ));
        tiles.resize_xy(WIDTH, HEIGHT);
        tiles.grow_z(1, proto);
        world.bindings = tiles.bindings.clone();
        world.tiles = Some(tiles.clone());
        let grid = world.grid.get_mut();
        grid.dimensions = (WIDTH.into(), HEIGHT.into(), 1);
        grid.turfs.clear();
        grid.positions.tiles = Some(tiles.clone());
        vm.contents.borrow_mut().tiles = Some(tiles.clone());
        Rc::make_mut(&mut vm.class_var_order)[class as usize].push(vm.name_id);

        let _binding = vm.exec.bind_world(&vm.world);
        GUARDED.set(true);
        vm.rebuild_ref_counts();
        vm.world.ref_counts.borrow_mut().enter_large_world();
        test(vm, &tiles, proto);
        GUARDED.set(false);
    });
}

fn datum(vm: &Vm) -> Val {
    let class = vm.class_paths.iter().position(|s| s == "/datum").unwrap();
    Val::object(vm.heap().alloc(class as u32, &[]))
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

fn bind(vm: &Vm, kind: &str) {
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
        text("name"),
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
    with_tiles(|vm, _, proto| {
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

fn column_lifetime(kind: &str, packed: bool) {
    with_tiles(|vm, tiles, proto| {
        let tile = tile_id(WIDTH, HEIGHT, 1);
        let target = datum(vm);
        // Bind after the DM write to exercise migration as well as direct writes.
        vm.heap().set(tile, vm.name_id, target);
        bind(vm, kind);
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
    with_tiles(|vm, _, proto| {
        bind(vm, "palette8");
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
    with_tiles(|vm, tiles, proto| {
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
fn tile_contents_and_native_views_survive_only_while_owned() {
    with_tiles(|vm, _, proto| {
        let tile = tile_id(WIDTH, HEIGHT, 1);
        let frame = vm.standalone_frame(Val::object(tile), 0);
        let member = Val::object(vm.heap().alloc(3, &[])); // /obj in the fixture.
        set_loc(&frame, member.data, Val::object(tile));
        let vars = make_vars_list(&frame);
        let vis_field = vm.alloc_string("vis_contents".to_owned());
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
            !vm.lists().is_live(vars.data) && !vm.vars_proxies.borrow().contains_key(&vars.data)
        );
        assert!(!vm.lists().is_live(vis.data));
    });
}

#[test]
#[should_panic(expected = "reachable collector candidate")]
fn guard_rejects_a_false_zero_on_a_bound_tile_field() {
    with_tiles(|vm, _, _| {
        bind(vm, "val");
        let target = datum(vm);
        let tile = tile_id(WIDTH, HEIGHT, 1);
        vm.world.ref_counts.borrow_mut().refresh_edges(vm);
        vm.heap().set(tile, vm.name_id, target);
        vm.world.ref_counts.borrow_mut().remove(target); // Only the maintained count is wrong.
        tick(vm);
    });
}
