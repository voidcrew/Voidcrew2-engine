use super::*;
use crate::engine::level::{Cell as TileCell, ColumnData, LevelData, LookKey};
use std::time::Instant;

fn synthetic(width: u16, height: u16, class: u32) -> LevelData {
    let n = usize::from(width) * usize::from(height);
    LevelData {
        width,
        height,
        classes: vec![class],
        area_keys: vec![0, 1],
        looks: vec![LookKey {
            class,
            image: 0,
            junction: 0,
            variant: 0,
        }],
        cells: (0..n)
            .map(|i| TileCell {
                area: (i % 7 == 0) as u16,
                ..TileCell::default()
            })
            .collect(),
        columns: vec![ColumnData {
            name: "name",
            bytes: (0..n).map(|i| (i % 11) as u8).collect(),
        }],
    }
}

use crate::engine::bridge::{BridgeCx, BridgeOut};
use crate::engine::jobs::{JobHandle, JobSpec, JobStatus};
use crate::engine::level::bands::Fixture;

fn call(vm: &Vm, name: &str, args: &[Val]) -> Result<Val, String> {
    let entry = level::bridge::entries()
        .iter()
        .find(|e| e.name == name)
        .unwrap();
    let frame = vm.standalone_frame(WORLD, 0);
    let cx = BridgeCx {
        vm,
        frame: &frame,
        depth: 0,
        func: entry.name,
    };
    match (entry.call)(&cx, args)? {
        BridgeOut::Value(v) => Ok(v),
        _ => panic!("level call parked"),
    }
}
fn job(vm: &Vm, w: u16, h: u16, depths: usize) -> Val {
    let class = vm.world.default_turf;
    let handle = vm
        .engine
        .jobs
        .submit(
            vm.now.get(),
            JobSpec {
                system: "level",
                seed: 0,
                latency_ticks: Some(1),
                deadline_tick: None,
                bytes_hint: usize::from(w) * usize::from(h) * 32 * depths,
                run: Box::new(move |_| {
                    let levels = (0..depths)
                        .map(|_| Fixture::prepare(synthetic(w, h, class)))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(Box::new(levels))
                }),
            },
        )
        .unwrap();
    vm.now.set(vm.now.get() + 1);
    vm.engine.jobs.pump(vm);
    assert_eq!(vm.engine.jobs.status(handle).unwrap(), JobStatus::Done);
    Val::num(handle.0 as f32)
}
fn field(vm: &Vm, list: Val, name: &str) -> Val {
    vm.lists()
        .get(
            list.data,
            Val {
                tag: 6,
                data: vm.alloc_string(name.into()),
            },
        )
        .unwrap()
}
fn target(vm: &Vm, job: Val, depth: u16, z: u16, area: u32, other: u32) -> Vec<Val> {
    vec![
        job,
        Val::num(depth as f32),
        Val::num(z as f32),
        Val::num(1.),
        Val::num(1.),
        Val {
            tag: 0x28,
            data: vm
                .lists()
                .create(vec![Val::object(area), Val::object(other)], false),
        },
    ]
}

fn ready(vm: &Vm, name: &str, args: &[Val]) -> Val {
    for _ in 0..100 {
        let receipt = call(vm, name, args).unwrap();
        if field(vm, receipt, "ready").truthy() {
            return receipt;
        }
    }
    panic!("{name} never became ready");
}

#[test]
fn checked_release_pages_large_incoming_tables_and_bounds_exception_samples() {
    with_tiles(|vm, _, proto| {
        let source = datum(vm);
        let signal = vm.alloc_string("_signal_procs".into());
        let list = Val {
            tag: 0x28,
            data: vm.lists().create(Vec::new(), false),
        };
        vm.heap().set(source.data, signal, list);
        let args = [1., 1., 1., 19., 9.].map(Val::num);
        let targets: Vec<_> = (0..150)
            .map(|i| Val::object(tile_id(1 + i % 19, 1 + i / 19, 1)))
            .collect();
        for &t in &targets {
            vm.lists().set(list.data, t, Val::num(1.));
        }
        let first = ready(vm, "rd_region_obligations", &args);
        assert_eq!(field(vm, first, "registration_count"), Val::num(150.));
        assert_eq!(vm.lists().len(field(vm, first, "registrations").data), 64);
        let mut page = args.to_vec();
        page.push(Val::num(128.));
        let last = ready(vm, "rd_region_obligations", &page);
        let named: Vec<_> = vm
            .lists()
            .items(field(vm, last, "registrations").data)
            .into_iter()
            .map(|row| vm.lists().items(row.data)[0])
            .collect();
        assert_eq!(named, targets[128..]);
        let mut begin = args.to_vec();
        begin.extend([
            Val {
                tag: 10,
                data: proto.class,
            },
            Val::object(proto.area),
        ]);
        let h = call(vm, "rd_level_release_checked_begin", &begin).unwrap();
        ready(vm, "rd_level_band", &[h, Val::num(9.)]);
        let result = ready(vm, "rd_level_finish", &[h]);
        let cert = field(vm, result, "certificate");
        assert_eq!(field(vm, cert, "exception_count"), Val::num(150.));
        assert_eq!(vm.lists().len(field(vm, cert, "exceptions").data), 64);
        vm.heap().unset(source.data, signal);
        let cleared = ready(vm, "rd_region_obligations", &args);
        assert_eq!(field(vm, cleared, "registration_count"), Val::num(0.));
    });
}

#[test]
fn release_certifies_incoming_tables_and_final_writes_before_reuse() {
    with_tiles(|vm, tiles, proto| {
        let t = |x, y| Val::object(tile_id(x, y, 1));
        let make_list = |items: Vec<Val>| Val {
            tag: 0x28,
            data: vm.lists().create(items, false),
        };
        let args = [1., 1., 1., 8., 4.].map(Val::num);
        let mut release = args.to_vec();
        release.extend([
            Val {
                tag: 10,
                data: proto.class,
            },
            Val::object(proto.area),
        ]);
        let signal = vm.alloc_string("_signal_procs".into());
        let listener = datum(vm);
        let inner = make_list(vec![]);
        let tables = make_list(vec![inner]);
        vm.heap().set(listener.data, signal, tables);
        let holder = vm.alloc_string("lighting_object".into());
        let other = vm.alloc_string("future_datum".into());
        vm.heap().set(t(3, 2).data, holder, datum(vm));
        vm.heap().set(t(4, 2).data, other, datum(vm));
        vm.heap().set(t(6, 1).data, vm.name_id, Val::num(17.));
        let row_tiles = |r| {
            vm.lists()
                .items(field(vm, r, "rows").data)
                .into_iter()
                .map(|v| vm.lists().items(v.data))
                .collect::<Vec<_>>()
        };
        let q = ready(vm, "rd_region_obligations", &args);
        let rows = row_tiles(q);
        assert_eq!(
            rows.iter().map(|r| (r[0], r[1])).collect::<Vec<_>>(),
            [(t(3, 2), Val::num(1.)), (t(4, 2), Val::num(512.))]
        );
        assert_eq!(
            vm.string_of(rows[0][2].data),
            format!("{:08x}", tiles.created_seq(t(3, 2).data))
        );
        vm.heap().unset(t(3, 2).data, holder);
        vm.heap().unset(t(4, 2).data, other);

        let h = call(vm, "rd_level_release_checked_begin", &release).unwrap();
        ready(vm, "rd_level_band", &[h, Val::num(1.)]);
        // A receiver on another heap datum edits an existing aliased table.
        vm.lists().set(inner.data, t(2, 1), Val::num(7.));
        vm.lists().set(inner.data, t(3, 3), Val::num(8.));
        vm.heap().set(t(4, 1).data, other, Val::num(13.));
        tiles.set_class(t(5, 1).data, proto.class);
        let frame = vm.standalone_frame(WORLD, 0);
        let box_id = vm.heap().alloc(3, &[]);
        let mob = vm.heap().alloc(4, &[]); // Nested movable. The DM fixture uses a living mob.
        set_loc(&frame, box_id, t(7, 4));
        set_loc(&frame, mob, Val::object(box_id));
        let b = ready(vm, "rd_level_band", &[h, Val::num(4.)]);
        assert!(vm.lists().contains(field(vm, b, "conflicts").data, t(7, 4)));
        assert!(vm.lists().contains(field(vm, b, "conflicts").data, t(3, 3)));
        let q = ready(vm, "rd_region_obligations", &args);
        let rows = row_tiles(q);
        let occupied = rows.iter().find(|row| row[0] == t(7, 4)).unwrap();
        assert_eq!(vm.lists().items(occupied[3].data), [Val::object(box_id)]);
        // Between the final band and finish a living entrant moves to an
        // already released tile. It and the containing box must both survive.
        set_loc(&frame, mob, t(1, 1));
        let r = ready(vm, "rd_level_finish", &[h]);
        let cert = field(vm, r, "certificate");
        assert!(!field(vm, cert, "clean").truthy());
        let behind = field(vm, cert, "written_behind");
        for x in [1, 2, 4, 5] {
            assert!(vm.lists().contains(behind.data, t(x, 1)));
        }
        assert_eq!(field(vm, cert, "registration_count"), Val::num(2.));
        for row in vm.lists().items(field(vm, cert, "registrations").data) {
            let v = vm.lists().items(row.data);
            assert_eq!(v[1], listener);
            assert_eq!(vm.string_of(v[2].data), "_signal_procs");
        }
        assert_eq!(vm.heap().loc_of(mob), Some(t(1, 1).data));
        vm.lists().cut(inner.data, 0..2);
        set_loc(&frame, mob, Val::null());
        set_loc(&frame, box_id, Val::null());
        let h = call(vm, "rd_level_release_checked_begin", &release).unwrap();
        ready(vm, "rd_level_band", &[h, Val::num(4.)]);
        let r = ready(vm, "rd_level_finish", &[h]);
        let cert = field(vm, r, "certificate");
        assert!(field(vm, cert, "clean").truthy());
        assert_eq!(field(vm, cert, "checked"), Val::num(32.));
        assert_eq!(field(vm, cert, "exception_count"), Val::num(0.));
    });
}

#[test]
fn pending_writes_originate_from_fields_columns_aliases_and_movables() {
    with_tiles(|vm, tiles, proto| {
        bind(vm, "name", "u8");
        let j = job(vm, 7, 6, 1);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let args = target(vm, j, 1, 1, proto.area, other);
        let listener = vm.alloc_string("_listen_lookup".into());
        let alias = vm.lists().create(vec![], false);
        let id = |x, y| tile_id(x, y, 1);
        vm.heap().set(
            id(2, 4),
            listener,
            Val {
                tag: 0x28,
                data: alias,
            },
        );
        let handle = call(vm, "rd_level_commit_begin", &args).unwrap();
        assert!(call(vm, "rd_level_finish", &[handle]).is_err());
        let member = tiles.bindings.member(proto.class, vm.name_id).unwrap();
        call(vm, "rd_level_band", &[handle, Val::num(1.)]).unwrap();
        assert_eq!(tiles.area_of(id(1, 1)), Some(other));
        assert_eq!(tiles.area_of(id(1, 2)), Some(proto.area));
        assert_eq!(tiles.own(id(6, 1), vm.name_id), Some(Val::num(5.)));
        vm.heap().set(id(1, 4), vm.name_id, Val::num(97.));
        vm.lists().set(alias, Val::object(id(7, 1)), Val::num(1.));
        tiles
            .set_bound(id(3, 4), member, Val::num(98.), false)
            .unwrap();
        tiles.move_member(id(4, 4), true);
        tiles.move_member(id(4, 4), false);
        let p = call(vm, "rd_level_band", &[handle, Val::num(1.)]).unwrap();
        assert_eq!(
            vm.lists().items(field(vm, p, "conflicts").data),
            (1..=4).map(|x| Val::object(id(x, 4))).collect::<Vec<_>>()
        );
        let p = call(vm, "rd_level_band", &[handle, Val::num(20.)]).unwrap();
        assert!(field(vm, p, "done").truthy());
        let receipt = call(vm, "rd_level_finish", &[handle]).unwrap();
        assert_eq!(field(vm, receipt, "tiles"), Val::num(38.));
        assert_eq!(tiles.own(id(1, 4), vm.name_id), Some(Val::num(97.)));
        assert_eq!(tiles.own(id(3, 4), vm.name_id), Some(Val::num(98.)));
        assert_eq!(vm.heap().get(id(2, 4), listener).unwrap().data, alias);
        assert!(call(vm, "rd_level_band", &[handle, Val::num(1.)]).is_err());
    });
}

#[test]
fn cancel_restores_only_owned_rows_and_release_leaves_unvisited_rows_live() {
    with_tiles(|vm, tiles, proto| {
        bind(vm, "name", "u8");
        let j = job(vm, 8, 5, 1);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let mut args = target(vm, j, 1, 1, proto.area, other);
        let class = Val {
            tag: 10,
            data: proto.class,
        };
        args.extend([class, Val::object(proto.area)]);
        let h = call(vm, "rd_level_commit_begin", &args).unwrap();
        assert!(vm.engine.jobs.free(JobHandle(j.as_f32() as u32)).is_err());
        call(vm, "rd_level_band", &[h, Val::num(2.)]).unwrap();
        tiles.set_movables(tile_id(8, 2, 1), 1);
        assert!(call(vm, "rd_level_cancel", &[h]).is_err());
        assert_eq!(tiles.area_of(tile_id(1, 1, 1)), Some(other));
        tiles.set_movables(tile_id(8, 2, 1), 0);
        let untouched = tile_id(7, 5, 1);
        vm.heap().set(untouched, vm.name_id, Val::num(77.));
        assert_eq!(call(vm, "rd_level_cancel", &[h]).unwrap(), Val::num(16.));
        assert_eq!(tiles.area_of(tile_id(1, 1, 1)), Some(proto.area));
        assert_eq!(tiles.own(untouched, vm.name_id), Some(Val::num(77.)));
        let rel = [
            Val::num(1.),
            Val::num(1.),
            Val::num(1.),
            Val::num(8.),
            Val::num(5.),
            class,
            Val::object(other),
        ];
        let h = call(vm, "rd_level_release_begin", &rel).unwrap();
        call(vm, "rd_level_band", &[h, Val::num(1.)]).unwrap();
        assert_eq!(tiles.area_of(tile_id(8, 1, 1)), Some(other));
        assert_eq!(tiles.area_of(tile_id(8, 2, 1)), Some(proto.area));
        assert_eq!(call(vm, "rd_level_cancel", &[h]).unwrap(), Val::num(8.));
    });
}

// Serialize contents and association order independently of fresh list IDs.
fn payload(vm: &Vm, v: Val, out: &mut Vec<u8>) {
    out.push(v.tag);
    if v.tag != 0x28 {
        out.extend(v.data.to_le_bytes());
        return;
    }
    let items = vm.lists().items(v.data);
    out.extend((items.len() as u32).to_le_bytes());
    for k in items {
        payload(vm, k, out);
        if let Some(value) = vm.lists().get(v.data, k) {
            if k.tag == 6 && matches!(vm.string_of(k.data).as_str(), "ms" | "convert_ms") {
                payload(vm, Val::num(0.), out);
            } else {
                payload(vm, value, out);
            }
        }
    }
}

#[test]
fn banded_receipt_preserves_bytes_order_and_tile_state_on_each_depth() {
    with_tiles(|vm, tiles, proto| {
        tiles.grow_z(3, proto);
        bind(vm, "name", "u8");
        let j = job(vm, 9, 8, 3);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        for depth in 1..=3 {
            let z = 4 - depth;
            let args = target(vm, j, depth, z, proto.area, other);
            let mut reference = Vec::new();
            payload(
                vm,
                call(vm, "rd_level_commit", &args).unwrap(),
                &mut reference,
            );
            let hash = level::world_hash(vm, z, 1, 1, 9, 8);
            level::release(vm, z, 1, 1, 9, 8, proto).unwrap();
            let handle = call(vm, "rd_level_commit_begin", &args).unwrap();
            for rows in [1., 3., 2., 2.] {
                call(vm, "rd_level_band", &[handle, Val::num(rows)]).unwrap();
                vm.heap().alloc(vm.world.default_area, &[]); // Break consecutive creation stamps.
            }
            let mut banded = Vec::new();
            payload(
                vm,
                call(vm, "rd_level_finish", &[handle]).unwrap(),
                &mut banded,
            );
            assert_eq!(banded, reference);
            assert_eq!(level::world_hash(vm, z, 1, 1, 9, 8), hash);
        }
    });
}

#[test]
#[ignore = "single-run 255x255x3 level probe"]
fn synthetic_level_stack() {
    with_tiles(|vm, tiles, proto| {
        tiles.resize_xy(255, 255);
        tiles.grow_z(3, proto);
        vm.world.grid.borrow_mut().dimensions = (255, 255, 3);
        bind(vm, "name", "u8");
        let j = job(vm, 255, 255, 3);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        for release in [false, true] {
            let mut total = 0.;
            let mut longest: f64 = 0.;
            let mut max_begin: f64 = 0.;
            let mut max_finish: f64 = 0.;
            let mut bands = 0;
            let wall = Instant::now();
            for depth in 1..=3 {
                let z = 4 - depth;
                let (name, args) = if release {
                    (
                        "rd_level_release_begin",
                        vec![
                            Val::num(z as f32),
                            Val::num(1.),
                            Val::num(1.),
                            Val::num(255.),
                            Val::num(255.),
                            Val {
                                tag: 10,
                                data: proto.class,
                            },
                            Val::object(proto.area),
                        ],
                    )
                } else {
                    (
                        "rd_level_commit_begin",
                        target(vm, j, depth, z, proto.area, other),
                    )
                };
                let start = Instant::now();
                let h = call(vm, name, &args).unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                max_begin = max_begin.max(ms);
                total += ms;
                loop {
                    let start = Instant::now();
                    let progress =
                        call(vm, "rd_level_band", &[h, Val::num(255.), Val::num(2000.)]).unwrap();
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    total += ms;
                    longest = longest.max(ms);
                    bands += 1;
                    if field(vm, progress, "done").truthy() {
                        break;
                    }
                    vm.now.set(vm.now.get() + 1);
                }
                let start = Instant::now();
                let receipt = call(vm, "rd_level_finish", &[h]).unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                max_finish = max_finish.max(ms);
                total += ms;
                assert_eq!(field(vm, receipt, "tiles"), Val::num(65025.));
            }
            eprintln!(
                "255x255x3 {} band_calls={bands} longest_begin_ms={max_begin:.3} longest_band_ms={longest:.3} longest_finish_ms={max_finish:.3} total_vm_ms={total:.3} wall_ms={:.3}",
                if release { "release" } else { "commit" },
                wall.elapsed().as_secs_f64() * 1000.
            );
        }
    });
}
