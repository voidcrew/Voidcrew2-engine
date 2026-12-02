use super::*;
use crate::engine::world_read::WorldRead;
use crate::runtime::{VisSide, set_loc};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Barrier;
use std::thread;

fn value(v: Val) -> (u8, u32) {
    (v.tag, v.data)
}

// Field visitation order is a storage detail. Mix each (field, value) before
// adding it to its object's digest. List order and object/tile IDs are ordered.
fn field_hash(field: u32, v: Val) -> u64 {
    let mut h = DefaultHasher::new();
    (field, value(v)).hash(&mut h);
    h.finish()
}

fn vm_checksum(vm: &Vm<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    let mut row = Vec::new();
    vm.heap().for_each(&mut |id, class| {
        vm.heap().own_fields(id, &mut row);
        let sum = row
            .iter()
            .fold(0u64, |s, &(f, v)| s.wrapping_add(field_hash(f, v)));
        (id, class, row.len(), sum).hash(&mut h);
        vm.world.contents.borrow().get(id).hash(&mut h);
    });
    let lists = vm.lists();
    let rows = lists.items.borrow();
    let assoc = lists.assoc.borrow();
    for id in 0..rows.len() as u32 {
        (id, lists.is_live(id), lists.is_alist(id)).hash(&mut h);
        if !lists.is_live(id) {
            continue;
        }
        for &v in &rows[id as usize] {
            value(v).hash(&mut h);
        }
        for (k, v) in assoc[id as usize].iter() {
            (value(k), value(v)).hash(&mut h);
        }
    }
    for &v in vm.world.globals.borrow().iter() {
        value(v).hash(&mut h);
    }
    h.finish()
}

fn reader_checksum(read: &WorldRead<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    let tiles = read
        .tile_ids()
        .filter_map(|id| Some((id, read.tile(id)?.class)));
    for (id, class) in read.objects().chain(tiles) {
        let (mut count, mut sum) = (0usize, 0u64);
        read.own_fields(id, |field, v| {
            assert_eq!(read.field(id, field), Some(v));
            count += 1;
            sum = sum.wrapping_add(field_hash(field, v));
        });
        (id, class, count, sum).hash(&mut h);
        read.contents(id).hash(&mut h);
    }
    let lists = read.lists();
    for id in 0..lists.len() as u32 {
        let row = lists.positions(id);
        (id, row.is_some(), lists.is_alist(id)).hash(&mut h);
        if let Some(row) = row {
            for &v in row {
                value(v).hash(&mut h);
            }
            for (k, v) in lists.associations(id).unwrap() {
                (value(k), value(v)).hash(&mut h);
            }
        }
    }
    for &v in read.globals() {
        value(v).hash(&mut h);
    }
    h.finish()
}

#[test]
fn frozen_workers_match_serial_world_checksum() {
    with_tiles(|vm, tiles, proto| {
        let label = Val {
            tag: 0x06,
            data: vm.alloc_string("frozen fixture".into()),
        };
        let other = Val {
            tag: 0x06,
            data: vm.alloc_string("image fixture".into()),
        };
        let obj = vm.heap().alloc(4, &[(vm.name_id, label)]);
        let tag = vm.alloc_string("tag".into());
        vm.heap().set(obj, tag, label);
        let first = tile_id(1, 1, 1);
        let last = tile_id(WIDTH, HEIGHT, 1);
        let image = tiles
            .define_image(proto.class, vec![(vm.name_id, other)], HashMap::new())
            .unwrap();
        let rect = level::Rect {
            z: 1,
            x: 1,
            y: 1,
            w: 2,
            h: 1,
        };
        let look = level::LookKey {
            class: proto.class,
            image,
            junction: 3,
            variant: 2,
        };
        tiles.replace_rect(
            rect,
            proto,
            Some((
                &[level::Cell {
                    image,
                    ..Default::default()
                }; 2],
                &[proto.class],
                &[proto.area],
                &[look],
            )),
        );
        bind(vm, "name", "palette8");
        vm.heap().set(first, vm.name_id, label);
        let field = vm.alloc_string("extra field".into());
        vm.heap().set(last, field, Val::num(44.0));
        let frame = vm.standalone_frame(Val::object(obj), 0);
        set_loc(&frame, obj, Val::object(first));
        let vis = vm.alloc_string("vis_contents".into());
        frame.cache.set(Val::object(obj));
        assert!(vm.ensure_vis_field(&frame, vis));
        let vis_list = vm.heap().get(obj, vis).unwrap();
        assert!(vm.vis_add_value(vis_list, Val::object(last)));

        let plain = vm.lists().create(vec![Val::null(), label, label], false);
        vm.lists().set(plain, label, Val::object(obj));
        let tree = vm.lists().create(Vec::new(), true);
        vm.lists().set(tree, Val::num(7.0), Val::num(11.0));
        vm.lists().set(tree, Val::object(first), label);
        let empty = vm.lists().create(Vec::new(), false);
        let dead = vm.lists().create(vec![other], false);
        vm.lists().kill(dead);
        vm.world.globals.borrow_mut()[1] = Val::num(123.0);

        let expected = vm_checksum(vm);
        let census = || {
            (
                vm.world.dmlists.borrow().header_bytes(),
                vm.world.assoc.borrow().header_bytes(),
                vm.world.dyn_strings.borrow().len(),
                vm.world.vars_proxies.borrow().len(),
                vm.world.ref_counts.borrow().object(obj),
            )
        };
        let before = census();
        let name = vm.name_id;
        vm.world.shared().freeze(|token, read| {
            token.check();
            assert_eq!(reader_checksum(read), expected);
            assert_eq!(read.dimensions(), (WIDTH.into(), HEIGHT.into(), 1));
            assert_eq!(read.turf_at(1, 1, 1), Some(first));
            assert_eq!(read.turf_at(0, 1, 1), None);
            assert_eq!(
                read.coordinates(last),
                Some((WIDTH.into(), HEIGHT.into(), 1))
            );
            assert_eq!(
                read.area_tiles(proto.area).count(),
                usize::from(WIDTH) * usize::from(HEIGHT)
            );
            assert_eq!(read.field(tile_id(2, 1, 1), name), Some(other));
            assert_eq!(read.tile(tile_id(2, 1, 1)).unwrap().look, Some(look));
            assert_eq!(
                read.tile_column(first, read.column_id("name").unwrap()),
                Some(label)
            );
            assert_eq!(read.contents(first), &[obj]);
            assert_ne!(
                read.tile(last).unwrap().flags & crate::engine::tiles::F_OWN,
                0
            );
            assert_eq!(read.locate_by_tag("frozen fixture"), Some(obj));
            assert_eq!(read.area_coordinates(proto.area), Some((1, 1, 1)));
            assert!(read.area_arrival(last).is_some());
            assert_eq!(read.string_ids("tag").collect::<Vec<_>>(), [tag]);
            assert_eq!(read.list_field(obj, vis), &[Val::object(last)]);
            let mut locs = Vec::new();
            read.visit_locs(obj, |loc| locs.push(loc));
            assert_eq!(locs, [first]);
            assert_eq!(
                read.visual_members(obj, VisSide::Contents),
                &[Val::object(last)]
            );
            assert_eq!(read.visual_members(first, VisSide::Contents), &[]);
            assert_eq!(
                read.visual_members(last, VisSide::Locs),
                &[Val::object(obj)]
            );
            assert_eq!(read.lists().positions(empty), Some(&[][..]));
            assert_eq!(read.lists().positions(dead), None);
            assert!(read.classes().var_names(proto.class).any(|id| id == name));
            assert_eq!(read.classes().parents[4], 3);
            assert_eq!(read.string(name), Some("name"));
            assert_eq!(read.find_string("frozen fixture"), Some(label.data));
            assert_eq!(read.find_string("absent fixture"), None);

            const WORKERS: usize = 4;
            let start = Barrier::new(WORKERS + 1);
            thread::scope(|scope| {
                let handles: [_; WORKERS] = std::array::from_fn(|_| {
                    scope.spawn(|| {
                        start.wait();
                        reader_checksum(read)
                    })
                });
                start.wait();
                for h in handles {
                    assert_eq!(h.join().unwrap(), expected);
                }
            });
        });
        assert_eq!(census(), before);
    });
}

#[test]
fn frozen_window_rejects_live_borrows_and_recovers_from_unwind() {
    with_test_vm(|vm| {
        let world = vm.world.shared();
        let serial_cell = crate::engine::phase::PhaseCell::new(83u32);
        let freeze = || world.freeze(|_, _| ());
        let busy = vm.world.globals.borrow();
        assert!(catch_unwind(AssertUnwindSafe(freeze)).is_err());
        drop(busy);
        let busy = vm.world.ref_counts.borrow_mut();
        assert!(catch_unwind(AssertUnwindSafe(freeze)).is_err());
        drop(busy);

        // This is an independent alias acquired before the window.
        let globals = &vm.world.globals;
        world.freeze(|token, read| {
            let reservation = serial_cell.reserve(token);
            let frozen = reservation.frozen();
            thread::scope(|s| assert_eq!(s.spawn(|| *frozen.read(token)).join().unwrap(), 83));
            with_test_vm(|other| {
                other.world.shared().freeze(|other_token, _| {
                    assert!(catch_unwind(AssertUnwindSafe(|| frozen.read(other_token))).is_err());
                })
            });
            assert!(catch_unwind(AssertUnwindSafe(freeze)).is_err());
            assert!(catch_unwind(AssertUnwindSafe(|| globals.borrow_mut())).is_err());
            thread::scope(|s| {
                assert!(
                    s.spawn(|| catch_unwind(AssertUnwindSafe(freeze)).is_err())
                        .join()
                        .unwrap()
                );
            });
            assert_eq!(read.globals().len(), 4);
            assert_eq!(read.find_string("name"), Some(vm.name_id));
        });
        assert!(vm.world.intern.borrow().is_empty());
        assert!(
            catch_unwind(AssertUnwindSafe(
                || world.freeze(|_, _| panic!("worker failure"))
            ))
            .is_err()
        );
        globals.borrow_mut()[0] = Val::num(7.0);
        world.freeze(|_, r| assert_eq!(r.globals()[0], Val::num(7.0)));
    });
}
