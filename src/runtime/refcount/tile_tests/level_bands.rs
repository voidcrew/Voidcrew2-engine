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
                data: vm.alloc_name(name),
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
        let signal = vm.alloc_name("_signal_procs");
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
        let signal = vm.alloc_name("_signal_procs");
        let listener = datum(vm);
        let inner = make_list(vec![]);
        let tables = make_list(vec![inner]);
        vm.heap().set(listener.data, signal, tables);
        let holder = vm.alloc_name("lighting_object");
        let other = vm.alloc_name("future_datum");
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
        let listener = vm.alloc_name("_listen_lookup");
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

#[test]
fn chunk_band_release_clears_bound_pages_updates_areas_and_verifies_births() {
    with_tiles(|vm, tiles, proto| {
        let air_field = vm.alloc_name("atmos_adjacent_turfs");
        bind(vm, "name", "palette8");
        bind(vm, "atmos_adjacent_turfs", "val");
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let kept_obj = datum(vm);
        let dropped_obj = datum(vm);
        let frame = vm.standalone_frame(WORLD, 0);
        // Populate an aligned 16x16 chunk plus edge columns (19x18 plane).
        for y in 1..=HEIGHT {
            for x in 1..=WIDTH {
                let id = tile_id(x, y, 1);
                if x <= 17 && y <= 17 {
                    tiles.set_area(id, other);
                    vm.heap().set(id, vm.name_id, Val { tag: 6, data: vm.alloc_name("sand") });
                    let list = vm.lists().create(vec![Val::object(tile_id(1, 1, 1))], false);
                    vm.heap().set(id, air_field, Val { tag: 0x28, data: list });
                } else {
                    vm.heap().set(id, vm.name_id, kept_obj);
                }
            }
        }
        let list_inside = vm.lists().create(vec![dropped_obj], false);
        let release_rect = crate::engine::level::Rect { z: 1, x: 1, y: 1, w: 17, h: 17 };
        assert!(!tiles.matches_pristine(release_rect, proto));
        assert_eq!(tiles.areas_in(release_rect), vec![other]);
        // Release 17x17 in bounded slices (16 rows + 1 row), leaving row 18 & cols 18..19 intact.
        let args = [
            Val::num(1.),
            Val::num(1.),
            Val::num(1.),
            Val::num(17.),
            Val::num(17.),
            Val { tag: 10, data: proto.class },
            Val::object(proto.area),
        ];
        let h = call(vm, "rd_level_release_checked_begin", &args).unwrap();
        loop {
            let step = ready(vm, "rd_level_band", &[h, Val::num(17.), Val::num(2000.)]);
            if field(vm, step, "done").truthy() {
                break;
            }
        }
        let finished = ready(vm, "rd_level_finish", &[h]);
        let cert = field(vm, finished, "certificate");
        assert!(field(vm, cert, "clean").truthy());
        assert_eq!(field(vm, cert, "exception_count"), Val::num(0.));
        assert!(tiles.matches_pristine(release_rect, proto));
        assert_eq!(tiles.area_tile_count(other, 1), 0);
        assert_eq!(tiles.area_tile_count(proto.area, 1), u32::from(WIDTH) * u32::from(HEIGHT));
        // Bound palette refcount outside the released rect survives intact.
        let outside_count = u32::from(WIDTH) * u32::from(HEIGHT) - 17 * 17;
        assert_eq!(vm.world.ref_counts.borrow().object(kept_obj.data), outside_count);
        // Read-only release seal succeeds on the released sub-rect.
        let status = call(vm, "rd_region_released", &args).unwrap();
        assert_eq!(status, Val::num(1.));
        let _ = (frame, list_inside);
    });
}

#[test]
fn sparse_boundary_air_and_forget_tile_rect_preserve_outside_state() {
    with_tiles(|vm, tiles, proto| {
        bind(vm, "atmos_adjacent_turfs", "val");
        tiles.grow_z(2, proto);
        let air_field = vm.alloc_name("atmos_adjacent_turfs");
        let inside_z1 = tile_id(4, 5, 1);
        let outside_z2 = tile_id(4, 5, 2);
        let untouched_z2 = tile_id(10, 10, 2);
        let list_vertical = vm.lists().create(vec![Val::object(inside_z1)], false);
        let list_horizontal = vm.lists().create(vec![Val::object(tile_id(11, 10, 2))], false);
        vm.heap().set(outside_z2, air_field, Val { tag: 0x28, data: list_vertical });
        vm.heap().set(untouched_z2, air_field, Val { tag: 0x28, data: list_horizontal });
        // Mark dir_set on one tile inside and one tile outside the released rect on z=1.
        let outside_z1 = tile_id(19, 18, 1);
        vm.world.dir_set.set_dir_valid(inside_z1, true);
        vm.world.dir_set.set_dir_valid(outside_z1, true);
        // Release (1,1)-(16,16) on z=1.
        let args = [
            Val::num(1.),
            Val::num(1.),
            Val::num(1.),
            Val::num(16.),
            Val::num(16.),
            Val { tag: 10, data: proto.class },
            Val::object(proto.area),
        ];
        call(vm, "rd_level_release", &args).unwrap();
        // Vertical link on z=2 pointing at inside_z1 was unlinked and cleared; unrelated z=2 link kept.
        assert_eq!(vm.heap().get(outside_z2, air_field), Some(Val::null()));
        assert_eq!(vm.lists().items(list_horizontal), vec![Val::object(tile_id(11, 10, 2))]);
        // dir_set inside cleared, outside preserved.
        assert!(!vm.world.dir_set.bits(inside_z1).dir_valid);
        assert!(vm.world.dir_set.bits(outside_z1).dir_valid);
    });
}

#[test]
fn cleanup_allows_plain_matrix_and_scalar_traits_but_flags_dirty_values() {
    with_tiles(|vm, _tiles, _proto| {
        let frame = vm.standalone_frame(WORLD, 0);
        let transform = vm.alloc_name("transform");
        let traits = vm.alloc_name("_status_traits");
        let t_ok_matrix = tile_id(2, 2, 1);
        let t_bad_transform = tile_id(3, 2, 1);
        let t_ok_traits = tile_id(4, 2, 1);
        let t_bad_traits = tile_id(5, 2, 1);
        let m = vm.new_matrix(&frame, [1.0, 0.0, 0.0, 1.0, 2.0, 3.0]).unwrap();
        vm.heap().set(t_ok_matrix, transform, m);
        vm.heap().set(t_bad_transform, transform, datum(vm));
        let ok_list = vm.lists().create(vec![], false);
        let src_list = vm.lists().create(vec![Val { tag: 6, data: vm.alloc_name("innate") }], false);
        vm.lists().set(ok_list, Val { tag: 6, data: vm.alloc_name("catch_and_release") }, Val { tag: 0x28, data: src_list });
        vm.heap().set(t_ok_traits, traits, Val { tag: 0x28, data: ok_list });
        let bad_list = vm.lists().create(vec![], false);
        vm.lists().set(bad_list, Val { tag: 6, data: vm.alloc_name("obj_trait") }, datum(vm));
        vm.heap().set(t_bad_traits, traits, Val { tag: 0x28, data: bad_list });
        let args = [1., 1., 1., 8., 4.].map(Val::num);
        let q = ready(vm, "rd_region_obligations", &args);
        let rows: Vec<_> = vm
            .lists()
            .items(field(vm, q, "rows").data)
            .into_iter()
            .map(|r| {
                let items = vm.lists().items(r.data);
                (items[0], items[1])
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (Val::object(t_bad_transform), Val::num(512.)),
                (Val::object(t_bad_traits), Val::num(512.)),
            ]
        );
    });
}

#[test]
fn scrub_safe_signals_detaches_self_and_safe_elements_but_skips_unsafe() {
    with_tiles(|vm, _tiles, _proto| {
        // Add a safe element class and an unsafe element class directly to a fresh world?
        // Reuse the test world's existing datum class for external non-qdeleting listener,
        // self-signals, and an unsafe COMSIG_QDELETING listener (unknown datum class).
        let listen = vm.alloc_name("_listen_lookup");
        let sigproc = vm.alloc_name("_signal_procs");
        let comps = vm.alloc_name("_datum_components");
        let sig_fish = Val { tag: 6, data: vm.alloc_name("fishing_rod_cast") };
        let sig_dir = Val { tag: 6, data: vm.alloc_name("atom_dir_change") };
        let sig_qdel = Val { tag: 6, data: vm.alloc_name("parent_qdeleting") };
        let sig_star = Val { tag: 6, data: vm.alloc_name("starlight_changed") };

        let t_self = tile_id(2, 2, 1);
        let t_ext = tile_id(3, 2, 1);
        let t_unsafe_qdel = tile_id(4, 2, 1);
        let t_has_comp = tile_id(5, 2, 1);
        let t_outside = tile_id(10, 2, 1);

        // External listener (like SSdcs) listening to t_ext and t_outside on atom_dir_change.
        let ext_listener = datum(vm);
        let ext_sp = vm.lists().create(vec![], false);
        let ext_tp_in = vm.lists().create(vec![], false);
        vm.lists().set(ext_tp_in, sig_dir, Val::num(1.));
        let ext_tp_out = vm.lists().create(vec![], false);
        vm.lists().set(ext_tp_out, sig_dir, Val::num(1.));
        vm.lists().set(ext_sp, Val::object(t_ext), Val { tag: 0x28, data: ext_tp_in });
        vm.lists().set(ext_sp, Val::object(t_outside), Val { tag: 0x28, data: ext_tp_out });
        vm.heap().set(ext_listener.data, sigproc, Val { tag: 0x28, data: ext_sp });

        // External target that t_ext listens to on starlight_changed (with t_outside also listening).
        let ext_target = datum(vm);
        let target_lookup = vm.lists().create(vec![], false);
        let pair_list = vm.lists().create(vec![Val::object(t_ext), Val::object(t_outside)], false);
        vm.lists().set(target_lookup, sig_star, Val { tag: 0x28, data: pair_list });
        vm.heap().set(ext_target.data, listen, Val { tag: 0x28, data: target_lookup });

        // t_self: self-signal only (like add_lazy_fishing).
        let self_ll = vm.lists().create(vec![], false);
        vm.lists().set(self_ll, sig_fish, Val::object(t_self));
        let self_sp = vm.lists().create(vec![], false);
        let self_tp = vm.lists().create(vec![], false);
        vm.lists().set(self_tp, sig_fish, Val::num(1.));
        vm.lists().set(self_sp, Val::object(t_self), Val { tag: 0x28, data: self_tp });
        vm.heap().set(t_self, listen, Val { tag: 0x28, data: self_ll });
        vm.heap().set(t_self, sigproc, Val { tag: 0x28, data: self_sp });

        // t_ext: external non-qdel listener + listening to ext_target.
        let ext_ll = vm.lists().create(vec![], false);
        vm.lists().set(ext_ll, sig_dir, ext_listener);
        let t_ext_sp = vm.lists().create(vec![], false);
        let t_ext_tp = vm.lists().create(vec![], false);
        vm.lists().set(t_ext_tp, sig_star, Val::num(1.));
        vm.lists().set(t_ext_sp, ext_target, Val { tag: 0x28, data: t_ext_tp });
        vm.heap().set(t_ext, listen, Val { tag: 0x28, data: ext_ll });
        vm.heap().set(t_ext, sigproc, Val { tag: 0x28, data: t_ext_sp });

        // t_unsafe_qdel: uncertified external listener on parent_qdeleting -> must be skipped!
        let unsafe_ll = vm.lists().create(vec![], false);
        vm.lists().set(unsafe_ll, sig_qdel, ext_listener);
        vm.heap().set(t_unsafe_qdel, listen, Val { tag: 0x28, data: unsafe_ll });

        // t_has_comp: has _datum_components -> must be skipped!
        let comp_ll = vm.lists().create(vec![], false);
        vm.lists().set(comp_ll, sig_fish, Val::object(t_has_comp));
        let comp_list = vm.lists().create(vec![datum(vm)], false);
        vm.heap().set(t_has_comp, listen, Val { tag: 0x28, data: comp_ll });
        vm.heap().set(t_has_comp, comps, Val { tag: 0x28, data: comp_list });

        let res = call(
            vm,
            "rd_region_scrub_safe_signals",
            &[1., 1., 1., 8., 4., 5000.].map(Val::num),
        )
        .unwrap();
        assert_eq!(field(vm, res, "scrubbed"), Val::num(2.));
        assert_eq!(field(vm, res, "skipped"), Val::num(2.));
        assert_eq!(field(vm, res, "done"), Val::num(1.));

        // t_self and t_ext are completely cleared (unbound fields removed).
        assert_eq!(vm.heap().get(t_self, listen).unwrap_or_else(Val::null), Val::null());
        assert_eq!(vm.heap().get(t_self, sigproc).unwrap_or_else(Val::null), Val::null());
        assert_eq!(vm.heap().get(t_ext, listen).unwrap_or_else(Val::null), Val::null());
        assert_eq!(vm.heap().get(t_ext, sigproc).unwrap_or_else(Val::null), Val::null());

        // ext_listener._signal_procs dropped t_ext and preserved t_outside.
        assert_eq!(vm.lists().get(ext_sp, Val::object(t_ext)), None);
        assert!(vm.lists().get(ext_sp, Val::object(t_outside)).is_some());

        // ext_target._listen_lookup[sig_star] collapsed from 2-element list to single scalar t_outside.
        assert_eq!(vm.lists().get(target_lookup, sig_star), Some(Val::object(t_outside)));

        // Unsafe tiles were left completely intact for DM cleanup.
        assert_eq!(vm.heap().get(t_unsafe_qdel, listen), Some(Val { tag: 0x28, data: unsafe_ll }));
        assert_eq!(vm.heap().get(t_has_comp, listen), Some(Val { tag: 0x28, data: comp_ll }));
    });
}

#[test]
fn scrub_safe_signals_preserves_other_registration_paths_to_the_same_tile() {
    with_tiles(|vm, _tiles, _proto| {
        let listen = vm.alloc_name("_listen_lookup");
        let sigproc = vm.alloc_name("_signal_procs");
        let sig_dir = Val { tag: 0x06, data: vm.alloc_name("dir_change") };
        let t_in = tile_id(2, 2, 1);
        let t_out = tile_id(10, 10, 1);
        let ext_listener = datum(vm);
        let ext_sp = vm.lists().create(vec![], false);
        let tp_in = vm.lists().create(vec![], false);
        let tp_out = vm.lists().create(vec![], false);
        vm.lists().set(tp_in, sig_dir, Val::num(1.));
        vm.lists().set(tp_out, sig_dir, Val::num(1.));
        vm.lists().set(ext_sp, Val::object(t_in), Val { tag: 0x28, data: tp_in });
        vm.lists().set(ext_sp, Val::object(t_out), Val { tag: 0x28, data: tp_out });
        vm.heap().set(ext_listener.data, sigproc, Val { tag: 0x28, data: ext_sp });

        let ll_in = vm.lists().create(vec![], false);
        vm.lists().set(ll_in, sig_dir, ext_listener);
        vm.heap().set(t_in, listen, Val { tag: 0x28, data: ll_in });
        let ll_out = vm.lists().create(vec![], false);
        vm.lists().set(ll_out, sig_dir, ext_listener);
        vm.heap().set(t_out, listen, Val { tag: 0x28, data: ll_out });

        // Another target's registration table also holds the first turf.
        vm.lists().append(tp_out, &[Val::object(t_in)], &[]);

        // Drain cleanup index before scrubbing.
        while call(vm, "rd_cleanup_sync", &[]).unwrap() == Val::num(0.) {}
        let before_in = call(vm, "rd_region_obligations", &[1., 1., 1., 4., 4., 0.].map(Val::num)).unwrap();
        assert!(field(vm, before_in, "registration_count").as_f32() >= 1.0);

        let res = call(vm, "rd_region_scrub_safe_signals", &[1., 1., 1., 4., 4., 5000.].map(Val::num)).unwrap();
        assert_eq!(field(vm, res, "scrubbed"), Val::num(1.));

        while call(vm, "rd_cleanup_sync", &[]).unwrap() == Val::num(0.) {}
        let after_in = call(vm, "rd_region_obligations", &[1., 1., 1., 4., 4., 0.].map(Val::num)).unwrap();
        assert_eq!(field(vm, after_in, "registration_count"), Val::num(1.));
        let after_out = call(vm, "rd_region_obligations", &[1., 9., 9., 4., 4., 0.].map(Val::num)).unwrap();
        assert!(field(vm, after_out, "registration_count").as_f32() >= 1.0);
    });
}

#[test]
fn movable_unload_certification_and_bulk_delete_enforce_contract_and_fallbacks() {
    with_tiles(|vm, _tiles, _proto| {
        let obj_class = vm.class_paths.iter().position(|s| s == "/obj").unwrap() as u32;
        let obj_type = Val { tag: 0x09, data: obj_class };
        let frame = vm.standalone_frame(WORLD, 0);

        let spawn_on = |tile: u32| -> u32 {
            let id = vm.heap().alloc(obj_class, &[]);
            set_loc(&frame, id, Val::object(tile));
            id
        };

        let make_report = |events: &[(&str, &str, &str, f32)]| -> Val {
            let other_items: Vec<Val> = events
                .iter()
                .map(|&(t, m, s, l)| {
                    let row = vm.lists().create(
                        vec![
                            Val { tag: 6, data: vm.alloc_name(t) },
                            Val { tag: 6, data: vm.alloc_name(m) },
                            Val { tag: 6, data: vm.alloc_name(s) },
                            Val::num(l),
                        ],
                        false,
                    );
                    Val { tag: 0x28, data: row }
                })
                .collect();
            let other = vm.lists().create(other_items, false);
            let self_l = vm.lists().create(vec![], false);
            let rep = vm.lists().create(vec![], false);
            vm.lists().set(rep, Val { tag: 6, data: vm.alloc_name("self") }, Val { tag: 0x28, data: self_l });
            vm.lists().set(rep, Val { tag: 6, data: vm.alloc_name("other") }, Val { tag: 0x28, data: other });
            Val { tag: 0x28, data: rep }
        };

        let t_clean = tile_id(2, 2, 1);
        let t_non_exit_sig = tile_id(3, 2, 1);
        let t_ext_ref = tile_id(4, 2, 1);
        let t_damaged = tile_id(5, 2, 1);
        let t_uprooted = tile_id(6, 2, 1);
        let t_nested = tile_id(2, 3, 1);
        let t_turf_exit = tile_id(3, 3, 1);
        let t_rooted = tile_id(4, 3, 1);
        let t_processing = tile_id(5, 3, 1);

        let id_clean = spawn_on(t_clean);
        let id_non_exit = spawn_on(t_non_exit_sig);
        let id_ext_ref = spawn_on(t_ext_ref);
        let id_damaged = spawn_on(t_damaged);
        let id_uprooted = spawn_on(t_uprooted);
        let id_nested = spawn_on(t_nested);
        let id_child = vm.heap().alloc(obj_class, &[]);
        set_loc(&frame, id_child, Val::object(id_nested));
        let id_turf_exit = spawn_on(t_turf_exit);
        let id_rooted = spawn_on(t_rooted);
        let id_processing = spawn_on(t_processing);

        // Clean movable with plain matrix and scalar _status_traits still qualifies.
        let m = vm.new_matrix(&frame, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]).unwrap();
        vm.heap().set(id_clean, vm.alloc_name("transform"), m);
        let traits_l = vm.lists().create(vec![], false);
        vm.lists().set(traits_l, Val { tag: 6, data: vm.alloc_name("innate") }, Val::num(1.));
        vm.heap().set(id_clean, vm.alloc_name("_status_traits"), Val { tag: 0x28, data: traits_l });

        // Non-exit turf listener (e.g. decal dir change) does not block bulk delete.
        let listen = vm.alloc_name("_listen_lookup");
        let benign_ll = vm.lists().create(vec![], false);
        vm.lists().set(benign_ll, Val { tag: 6, data: vm.alloc_name("atom_dir_change") }, datum(vm));
        vm.heap().set(t_non_exit_sig, listen, Val { tag: 0x28, data: benign_ll });

        // Exit turf listener blocks bulk delete on that turf.
        let exit_ll = vm.lists().create(vec![], false);
        vm.lists().set(exit_ll, Val { tag: 6, data: vm.alloc_name("atom_exited") }, datum(vm));
        vm.heap().set(t_turf_exit, listen, Val { tag: 0x28, data: exit_ll });

        // External stored reference raises counts.object(id_ext_ref) to 2.
        let ext_holder = vm.lists().create(vec![Val::object(id_ext_ref)], false);

        // Damaged / uprooted / processing flags force DM fallback.
        vm.heap().set(id_damaged, vm.alloc_name("max_integrity"), Val::num(100.));
        vm.heap().set(id_damaged, vm.alloc_name("atom_integrity"), Val::num(50.));
        vm.heap().set(id_uprooted, vm.alloc_name("uprooted"), Val::num(1.));
        vm.heap().set(id_processing, vm.alloc_name("datum_flags"), Val::num(4.));

        // Before certification, candidates lists /obj.
        let cands = call(vm, "rd_region_movable_candidates", &[1., 1., 1., 8., 4.].map(Val::num)).unwrap();
        assert_eq!(vm.lists().items(cands.data), vec![obj_type]);

        // Dirty probe is rejected.
        let bad_claim = vm.lists().create(vec![], false);
        vm.lists().set(bad_claim, Val { tag: 6, data: vm.alloc_name("evidence") }, Val { tag: 6, data: vm.alloc_name("probe") });
        vm.lists().set(bad_claim, Val { tag: 6, data: vm.alloc_name("ctor_probe") }, make_report(&[("/datum/controller", "list", "/obj/New", 1.)]));
        vm.lists().set(bad_claim, Val { tag: 6, data: vm.alloc_name("dtor_probe") }, make_report(&[]));
        let reject = call(vm, "rd_movable_unload_certify", &[obj_type, Val { tag: 0x28, data: bad_claim }]).unwrap();
        assert_eq!(reject.tag, 6);

        // Clean probe certifies /obj.
        let good_claim = vm.lists().create(vec![], false);
        vm.lists().set(good_claim, Val { tag: 6, data: vm.alloc_name("evidence") }, Val { tag: 6, data: vm.alloc_name("probe") });
        vm.lists().set(good_claim, Val { tag: 6, data: vm.alloc_name("ctor_probe") }, make_report(&[
            ("/mutable_appearance/emissive_blocker", "icon", "/atom/movable/Initialize", 171.),
            ("/list (new)", "list", "/atom/movable/Initialize", 181.),
        ]));
        vm.lists().set(good_claim, Val { tag: 6, data: vm.alloc_name("dtor_probe") }, make_report(&[
            ("/list", "list", "/atom/Destroy", 172.),
        ]));
        let ok = call(vm, "rd_movable_unload_certify", &[obj_type, Val { tag: 0x28, data: good_claim }]).unwrap();
        assert_eq!(ok, Val::num(1.));

        // After certification, candidates is empty.
        let cands2 = call(vm, "rd_region_movable_candidates", &[1., 1., 1., 8., 4.].map(Val::num)).unwrap();
        assert!(vm.lists().items(cands2.data).is_empty());

        // Hold id_rooted in the calling frame's locals so active-frame root check protects it.
        let mut caller = vm.standalone_frame(WORLD, 0);
        caller.locals.push(Val::object(id_rooted));
        let entry = level::bridge::entries()
            .iter()
            .find(|e| e.name == "rd_region_bulk_delete_movables")
            .unwrap();
        let cx = BridgeCx {
            vm,
            frame: &caller,
            depth: 0,
            func: entry.name,
        };
        let res = match (entry.call)(&cx, &[1., 1., 1., 8., 4., 5000.].map(Val::num)).unwrap() {
            BridgeOut::Value(v) => v,
            _ => panic!("bulk delete parked"),
        };

        assert_eq!(field(vm, res, "deleted"), Val::num(2.));
        assert_eq!(field(vm, res, "skipped"), Val::num(7.));
        assert_eq!(field(vm, res, "done"), Val::num(1.));

        // Eligible movables were tombstoned and removed from their turfs.
        assert!(!vm.heap().exists(id_clean));
        assert!(!vm.heap().exists(id_non_exit));
        assert!(vm.world.contents.borrow().get(t_clean).is_empty());
        assert!(vm.world.contents.borrow().get(t_non_exit_sig).is_empty());

        // Every fallback case survived untouched for DM qdel.
        for survived in [id_ext_ref, id_damaged, id_uprooted, id_nested, id_child, id_turf_exit, id_rooted, id_processing] {
            assert!(vm.heap().exists(survived), "expected object {survived} to survive fallback");
        }
        let _ = ext_holder;
    });
}

#[test]
fn overlay_watchers_are_per_z_and_signal_scrub_updates_index_in_place() {
    with_test_vm(|vm| {
        vm.engine.jobs = crate::engine::jobs::JobSystem::new(1);
        let area = vm.heap().alloc(vm.world.default_area, &[]);
        let proto = Proto {
            class: vm.world.default_turf,
            area,
        };
        let watcher_name = vm.alloc_name("rd_overlay_watchers");
        let watcher_list = vm.lists().create(vec![Val::object(tile_id(1, 1, 1))], false);
        let world = Rc::get_mut(&mut vm.world).unwrap();
        let tiles = Rc::new(TileMap::new(
            vm.type_field,
            vm.density_id,
            vm.opacity_id,
            vec![],
            world.ref_counts.clone(),
            world.next_object_creation.clone(),
        ));
        tiles.resize_xy(16, 16);
        tiles.grow_z(2, proto);
        world.tiles = Some(tiles.clone());
        world.bindings = tiles.bindings.clone();
        let grid = world.grid.get_mut();
        grid.dimensions = (16, 16, 2);
        grid.positions.tiles = Some(tiles.clone());
        grid.turfs.clear();
        world.contents.get_mut().tiles = Some(tiles.clone());
        let slot = world.globals.get_mut().len();
        world.globals.get_mut().push(Val { tag: 0x28, data: watcher_list });
        if let Err(pos) = world.global_vars.entries.binary_search_by_key(&watcher_name, |e| e.0) {
            world.global_vars.entries.insert(pos, (watcher_name, slot, 0));
        }
        let _binding = vm.exec.bind_world(&vm.world);
        vm.rebuild_ref_counts();
        crate::engine::lighting::test_light_call(
            vm,
            "rd_light_stack",
            &[2., 1., 1., 0.].map(Val::num),
        )
        .unwrap();

        let holder_class = vm
            .class_paths
            .iter()
            .position(|p| p == "/datum/lighting_object")
            .expect("lighting_object class in test vm") as u32;
        let holder_field = vm.alloc_name("lighting_object");
        let affected_field = vm.alloc_name("affected_turf");
        let make_holder = |tile: u32| {
            let h = vm.heap().alloc(holder_class, &[]);
            vm.heap().set(h, affected_field, Val::object(tile));
            vm.heap().set(tile, holder_field, Val::object(h));
            h
        };
        let t_z1 = tile_id(2, 2, 1);
        let t_z2 = tile_id(2, 2, 2);
        let t_z2_unknown = tile_id(4, 2, 2);
        let _h1 = make_holder(t_z1);
        let _h2 = make_holder(t_z2);
        let _h3 = make_holder(t_z2_unknown);
        // An unknown datum field on t_z2_unknown forces DM retirement, so HOLDER
        // must NOT be suppressed on that tile even under native_mode=2.
        let unknown_field = vm.alloc_name("custom_turf_datum");
        let extra = vm.heap().alloc(vm.world.default_area, &[]);
        vm.heap().set(t_z2_unknown, unknown_field, Val::object(extra));

        // Sync cleanup index, then verify native_mode=2 blocks z=1 (HOLDER=1),
        // suppresses HOLDER on clean t_z2, and keeps HOLDER|UNKNOWN (513) on t_z2_unknown.
        while call(vm, "rd_cleanup_sync", &[]).unwrap() == Val::num(0.) {}
        let z1_ob = call(
            vm,
            "rd_region_obligations",
            &[1., 1., 1., 16., 16., 0., 2.].map(Val::num),
        )
        .unwrap();
        let z2_ob = call(
            vm,
            "rd_region_obligations",
            &[2., 1., 1., 16., 16., 0., 2.].map(Val::num),
        )
        .unwrap();
        assert_eq!(vm.lists().items(field(vm, z1_ob, "rows").data).len(), 1);
        let z2_rows = vm.lists().items(field(vm, z2_ob, "rows").data);
        assert_eq!(z2_rows.len(), 1);
        let row = vm.lists().items(z2_rows[0].data);
        assert_eq!(row[0], Val::object(t_z2_unknown));
        assert_eq!(row[1], Val::num(513.));
        vm.heap().set(t_z2_unknown, unknown_field, Val::null());
        vm.heap().set(t_z2_unknown, holder_field, Val::null());

        // Self-signal on a clean turf on z=2: scrub removes it from level.fields
        // and updates cleanup::Index in place.
        let t_sig = tile_id(3, 2, 2);
        let listen = vm.alloc_name("_listen_lookup");
        let sig_list = vm.lists().create(vec![], false);
        vm.lists().set(sig_list, Val { tag: 6, data: vm.alloc_name("atom_entered") }, Val::object(t_sig));
        vm.heap().set(t_sig, listen, Val { tag: 0x28, data: sig_list });
        while call(vm, "rd_cleanup_sync", &[]).unwrap() == Val::num(0.) {}
        let scrub = call(
            vm,
            "rd_region_scrub_safe_signals",
            &[2., 1., 1., 16., 16., 5000.].map(Val::num),
        )
        .unwrap();
        assert_eq!(field(vm, scrub, "scrubbed"), Val::num(1.));
        assert_eq!(vm.heap().get(t_sig, listen).unwrap_or_else(Val::null), Val::null());
        // Cleanup index is already synced (in-place removal left 0 pending work).
        assert_eq!(call(vm, "rd_cleanup_sync", &[]).unwrap(), Val::num(1.));
        let z2_after = call(
            vm,
            "rd_region_obligations",
            &[2., 1., 1., 16., 16., 0., 2.].map(Val::num),
        )
        .unwrap();
        assert!(vm.lists().items(field(vm, z2_after, "rows").data).is_empty());
    });
}

#[test]
fn movable_probe_allows_obj_stop_processing_in_dtor_and_overlay_stats_in_ctor() {
    use crate::engine::level::bridge::movable_unload::validate_probe_report;
    with_tiles(|vm, _, _| {
        let make_report = |entries: &[(&str, &str, &str, i32)]| {
            let mut rows = Vec::with_capacity(entries.len());
            for &(target, member, site, line) in entries {
                let row = vm.lists().create(
                    vec![
                        Val { tag: 0x06, data: vm.alloc_name(target) },
                        Val { tag: 0x06, data: vm.alloc_name(member) },
                        Val { tag: 0x06, data: vm.alloc_name(site) },
                        Val::num(line as f32),
                    ],
                    false,
                );
                rows.push(Val { tag: 0x28, data: row });
            }
            let other = vm.lists().create(rows, false);
            let report = vm.lists().create(vec![], false);
            vm.lists().set(
                report,
                Val { tag: 0x06, data: vm.alloc_name("other") },
                Val { tag: 0x28, data: other },
            );
            Val { tag: 0x28, data: report }
        };

        let dtor_ok = make_report(&[
            ("/datum/controller/subsystem/processing/obj", "processing", "/obj/Destroy", 69),
            ("/datum/controller/subsystem/processing/obj", "currentrun", "/obj/Destroy", 69),
            ("/list", "list", "/obj/Destroy", 69),
            ("/list", "list", "/atom/Destroy", 172),
        ]);
        assert!(validate_probe_report(vm, dtor_ok, false).is_ok());
        assert!(validate_probe_report(vm, dtor_ok, true).is_err());

        let ctor_overlay = make_report(&[
            ("/mutable_appearance", "<new>", "/proc/fast_emissive_blocker", 39),
            ("/list", "list", "/atom/proc/add_overlay", 86),
        ]);
        assert!(validate_probe_report(vm, ctor_overlay, true).is_ok());

        let dtor_bad = make_report(&[("/list", "list", "/datum/proc/UnregisterSignal", 42)]);
        assert!(validate_probe_report(vm, dtor_bad, false).is_err());
    });
}

#[test]
fn wp255_native_deletion_paths_keep_holder_index_and_live_counts_consistent() {
    with_tiles(|vm, _, _| {
        let frame = vm.standalone_frame(WORLD, 0);
        let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
        let datum_class = vm.class_paths.iter().position(|p| p == "/datum").unwrap() as u32;
        let shared = Val::object(vm.heap().alloc(datum_class, &[]));
        let tag_field = vm.alloc_name("wp262_ref");
        let base_atoms = vm.heap().live_atom_count();

        // 1. Bulk-deleted movables (delete_movable -> tombstone) decrement live_atom_count
        //    and mark dead_holders[1] so HolderTable compacts them out without overflowing.
        for i in 0..160u32 {
            let m = vm.heap().alloc(obj_class, &[(tag_field, shared)]);
            let tile = tile_id((i % 16) as u16 + 1, (i / 16) as u16 + 1, 1);
            crate::runtime::state::set_loc(&frame, m, Val::object(tile));
            assert_eq!(vm.heap().live_atom_count(), base_atoms + 1);
            vm.delete_movable(&frame, m);
            assert_eq!(vm.heap().live_atom_count(), base_atoms);
            assert_eq!(vm.world.ref_counts.borrow().object(m), 0);
        }
        let live_holder = vm.heap().alloc(obj_class, &[(tag_field, shared)]);
        let holders = vm.world.ref_counts.borrow().holders_for(&[shared]);
        assert!(holders.overflow.is_empty(), "bulk-deleted movables should compact out of HolderTable");
        assert!(holders.objects.contains(&live_holder));

        // 2. collect_ordinary_batch marks dead_holders[0] so temporary lists also compact
        //    out of HolderTable without overflowing across repeated <=64-list batches.
        let mut di = Vec::new();
        let mut da = Vec::new();
        for _ in 0..4 {
            let mut batch = Vec::with_capacity(50);
            for _ in 0..50 {
                batch.push(vm.lists().create(vec![shared], false));
            }
            assert_eq!(vm.lists().collect_ordinary_batch(&batch, &mut di, &mut da), 50);
        }
        let live_list = vm.lists().create(vec![shared], false);
        let holders = vm.world.ref_counts.borrow().holders_for(&[shared]);
        assert!(holders.overflow.is_empty(), "batch-collected lists should compact out of HolderTable");
        assert!(holders.lists.contains(&live_list));
        assert!(holders.objects.contains(&live_holder));

        // 3. rd_region_scrub_safe_signals collapsing a 2-element listener list into 1 sole
        //    surviving datum records Holder::List(tl_id) so HolderTable tracks the promoted datum.
        let tile = tile_id(4, 4, 1);
        let target_obj = vm.heap().alloc(datum_class, &[]);
        let survivor = Val::object(vm.heap().alloc(datum_class, &[]));
        let sig = Val { tag: 0x06, data: vm.alloc_name("wp262_sig") };
        let listen_f = vm.alloc_name("_listen_lookup");
        let sigproc_f = vm.alloc_name("_signal_procs");

        let pair_list = vm.lists().create(vec![Val::object(tile), survivor], false);
        let target_lookup = vm.lists().create(vec![], false);
        vm.lists().set(target_lookup, sig, Val { tag: 0x28, data: pair_list });
        vm.heap().set(target_obj, listen_f, Val { tag: 0x28, data: target_lookup });

        let tile_procs = vm.lists().create(vec![sig], false);
        let tile_sigprocs = vm.lists().create(vec![], false);
        vm.lists().set(tile_sigprocs, Val::object(target_obj), Val { tag: 0x28, data: tile_procs });
        vm.heap().set(tile, sigproc_f, Val { tag: 0x28, data: tile_sigprocs });

        while call(vm, "rd_cleanup_sync", &[]).unwrap() == Val::num(0.) {}
        let scrub = call(vm, "rd_region_scrub_safe_signals", &[1., 1., 1., 16., 16., 5000.].map(Val::num)).unwrap();
        assert_eq!(field(vm, scrub, "scrubbed"), Val::num(1.));
        assert_eq!(vm.lists().get(target_lookup, sig), Some(survivor));
        let surv_holders = vm.world.ref_counts.borrow().holders_for(&[survivor]);
        assert!(surv_holders.lists.contains(&target_lookup));
        // Deleting the promoted survivor via del() must scrub target_lookup cleanly.
        vm.delete_object(&frame, survivor, 0).unwrap();
        assert_eq!(vm.lists().get(target_lookup, sig), Some(Val::null()));
    });
}

#[test]
fn concurrent_disjoint_bands_commit_and_isolate_watches() {
    with_tiles(|vm, tiles, proto| {
        tiles.grow_z(3, proto);
        bind(vm, "name", "u8");
        let j1 = job(vm, 8, 6, 1);
        let j2 = job(vm, 8, 6, 1);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let args1 = target(vm, j1, 1, 1, proto.area, other);
        let args2 = target(vm, j2, 1, 2, proto.area, other);

        // Reference one-shot hashes.
        call(vm, "rd_level_commit", &args1).unwrap();
        call(vm, "rd_level_commit", &args2).unwrap();
        let h1_ref = level::world_hash(vm, 1, 1, 1, 8, 6);
        let h2_ref = level::world_hash(vm, 2, 1, 1, 8, 6);
        level::release(vm, 1, 1, 1, 8, 6, proto).unwrap();
        level::release(vm, 2, 1, 1, 8, 6, proto).unwrap();

        // Open both disjoint Z-level bands simultaneously.
        let b1 = call(vm, "rd_level_commit_begin", &args1).unwrap();
        let b2 = call(vm, "rd_level_commit_begin", &args2).unwrap();
        // Overlapping rect on z=1 must still be rejected.
        assert!(call(vm, "rd_level_commit_begin", &args1).is_err());
        // Disjoint rect on z=1 (x=10..=15) is allowed concurrently!
        let mut args3 = args1.clone();
        args3[3] = Val::num(10.);
        let b3 = call(vm, "rd_level_commit_begin", &args3).unwrap();

        // Both jobs are held while active; j1 is held twice (b1 and b3).
        assert!(vm.engine.jobs.free(JobHandle(j1.as_f32() as u32)).is_err());
        assert!(vm.engine.jobs.free(JobHandle(j2.as_f32() as u32)).is_err());

        // Interleave stepping all three bands.
        for _ in 0..3 {
            let s1 = call(vm, "rd_level_band", &[b1, Val::num(2.)]).unwrap();
            let s2 = call(vm, "rd_level_band", &[b2, Val::num(2.)]).unwrap();
            let s3 = call(vm, "rd_level_band", &[b3, Val::num(2.)]).unwrap();
            assert_eq!(vm.lists().len(field(vm, s1, "conflicts").data), 0);
            assert_eq!(vm.lists().len(field(vm, s2, "conflicts").data), 0);
            assert_eq!(vm.lists().len(field(vm, s3, "conflicts").data), 0);
        }

        // Finishing b1 leaves j1 still held by b3 until b3 finishes.
        call(vm, "rd_level_finish", &[b1]).unwrap();
        assert!(vm.engine.jobs.free(JobHandle(j1.as_f32() as u32)).is_err());
        call(vm, "rd_level_finish", &[b3]).unwrap();
        call(vm, "rd_level_finish", &[b2]).unwrap();
        assert!(vm.engine.jobs.free(JobHandle(j1.as_f32() as u32)).is_ok());
        assert!(vm.engine.jobs.free(JobHandle(j2.as_f32() as u32)).is_ok());

        assert_eq!(level::world_hash(vm, 1, 1, 1, 8, 6), h1_ref);
        assert_eq!(level::world_hash(vm, 2, 1, 1, 8, 6), h2_ref);
    });
}

#[test]
fn concurrent_commit_and_checked_release_stay_isolated() {
    with_tiles(|vm, tiles, proto| {
        tiles.grow_z(2, proto);
        bind(vm, "name", "u8");
        let j = job(vm, 8, 6, 1);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let commit_args = target(vm, j, 1, 2, proto.area, other);
        let rel_args = [
            Val::num(1.),
            Val::num(1.),
            Val::num(1.),
            Val::num(8.),
            Val::num(6.),
            Val { tag: 10, data: proto.class },
            Val::object(proto.area),
        ];

        while call(vm, "rd_cleanup_sync", &[]).unwrap() == Val::num(0.) {}
        let rel = call(vm, "rd_level_release_checked_begin", &rel_args).unwrap();
        assert!(rel.truthy());
        let com = call(vm, "rd_level_commit_begin", &commit_args).unwrap();

        // Interleave checked release on z=1 with commit + live tile write on z=2.
        for row in 0..3 {
            let sr = call(vm, "rd_level_band", &[rel, Val::num(2.)]).unwrap();
            assert_eq!(field(vm, sr, "ready"), Val::num(1.));
            assert_eq!(vm.lists().len(field(vm, sr, "conflicts").data), 0);
            let sc = call(vm, "rd_level_band", &[com, Val::num(2.)]).unwrap();
            assert_eq!(vm.lists().len(field(vm, sc, "conflicts").data), 0);
            // External write on z=2 behind cursor must not taint z=1's checked watch.
            vm.heap().set(tile_id(1, row * 2 + 1, 2), vm.name_id, Val::num(99.));
        }

        call(vm, "rd_level_finish", &[com]).unwrap();
        let fin = call(vm, "rd_level_finish", &[rel]).unwrap();
        assert_eq!(field(vm, fin, "ready"), Val::num(1.));
        let cert = field(vm, fin, "certificate");
        assert_eq!(field(vm, cert, "clean"), Val::num(1.));
        assert_eq!(vm.lists().len(field(vm, cert, "written_behind").data), 0);
        assert_eq!(vm.lists().len(field(vm, cert, "conflicts").data), 0);
    });
}

#[test]
fn bulk_commit_matches_scalar_commit_on_non_aligned_multi_level_map() {
    with_tiles(|vm, tiles, proto| {
        tiles.resize_xy(35, 35);
        tiles.grow_z(2, proto);
        vm.world.grid.borrow_mut().dimensions = (35, 35, 2);
        bind(vm, "name", "u8");
        let j = job(vm, 35, 35, 2);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let class = Val { tag: 10, data: proto.class };
        for depth in 1..=2 {
            let z = 3 - depth;
            let mut args = target(vm, j, depth, z, proto.area, other);
            args.extend([class, Val::object(proto.area), class]);

            // Scalar path (bulk = 0)
            let hs = call(vm, "rd_level_commit_begin", &args).unwrap();
            loop {
                let s = call(vm, "rd_level_band", &[hs, Val::num(8.), Val::num(2000.), Val::num(0.)]).unwrap();
                if field(vm, s, "done").truthy() {
                    break;
                }
            }
            let mut scalar_payload = Vec::new();
            payload(vm, call(vm, "rd_level_finish", &[hs]).unwrap(), &mut scalar_payload);
            let scalar_hash = level::world_hash(vm, z, 1, 1, 35, 35);

            // Reset level back to pristine
            level::release(vm, z, 1, 1, 35, 35, proto).unwrap();

            // Bulk path (bulk = 1)
            let hb = call(vm, "rd_level_commit_begin", &args).unwrap();
            loop {
                let s = call(vm, "rd_level_band", &[hb, Val::num(35.), Val::num(2000.), Val::num(1.)]).unwrap();
                if field(vm, s, "done").truthy() {
                    break;
                }
            }
            let mut bulk_payload = Vec::new();
            payload(vm, call(vm, "rd_level_finish", &[hb]).unwrap(), &mut bulk_payload);
            let bulk_hash = level::world_hash(vm, z, 1, 1, 35, 35);

            assert_eq!(bulk_payload, scalar_payload, "depth {depth} receipt mismatch");
            assert_eq!(bulk_hash, scalar_hash, "depth {depth} world_hash mismatch");
        }
    });
}

#[test]
fn bulk_commit_with_bound_adj_matches_scalar_and_unlinks_cross_z() {
    with_tiles(|vm, tiles, proto| {
        tiles.resize_xy(35, 35);
        tiles.grow_z(2, proto);
        vm.world.grid.borrow_mut().dimensions = (35, 35, 2);
        bind(vm, "name", "u8");
        bind(vm, "atmos_adjacent_turfs", "val");
        let j = job(vm, 35, 35, 2);
        let other = vm.heap().alloc(vm.world.default_area, &[]);
        let class = Val { tag: 10, data: proto.class };
        for depth in 1..=2 {
            let z = 3 - depth;
            let mut args = target(vm, j, depth, z, proto.area, other);
            args.extend([class, Val::object(proto.area), class]);

            let hs = call(vm, "rd_level_commit_begin", &args).unwrap();
            loop {
                let s = call(vm, "rd_level_band", &[hs, Val::num(8.), Val::num(2000.), Val::num(0.)]).unwrap();
                if field(vm, s, "done").truthy() {
                    break;
                }
            }
            let mut scalar_payload = Vec::new();
            payload(vm, call(vm, "rd_level_finish", &[hs]).unwrap(), &mut scalar_payload);
            let scalar_hash = level::world_hash(vm, z, 1, 1, 35, 35);

            level::release(vm, z, 1, 1, 35, 35, proto).unwrap();

            let hb = call(vm, "rd_level_commit_begin", &args).unwrap();
            loop {
                let s = call(vm, "rd_level_band", &[hb, Val::num(35.), Val::num(2000.), Val::num(1.)]).unwrap();
                if field(vm, s, "done").truthy() {
                    break;
                }
            }
            let mut bulk_payload = Vec::new();
            payload(vm, call(vm, "rd_level_finish", &[hb]).unwrap(), &mut bulk_payload);
            let bulk_hash = level::world_hash(vm, z, 1, 1, 35, 35);

            assert_eq!(bulk_payload, scalar_payload, "bound adj depth {depth} receipt mismatch");
            assert_eq!(bulk_hash, scalar_hash, "bound adj depth {depth} world_hash mismatch");
        }

        // Now add a cross-Z adjacency entry from z=2 tile (2,2,2) to z=1 tile (2,2,1),
        // then release z=1 and confirm boundary_air scrubs the cross-Z pointer.
        let adj_field = vm.alloc_name("atmos_adjacent_turfs");
        let t_z2 = tile_id(2, 2, 2);
        let t_z1 = tile_id(2, 2, 1);
        let list_val = vm.heap().get(t_z2, adj_field).filter(|v| v.tag == 0x28).unwrap_or_else(|| {
            let l = Val { tag: 0x28, data: vm.lists().create(Vec::new(), false) };
            vm.heap().set(t_z2, adj_field, l);
            l
        });
        vm.lists().set(list_val.data, Val::object(t_z1), Val::num(1.));
        assert!(vm.lists().contains(list_val.data, Val::object(t_z1)));
        level::release(vm, 1, 1, 1, 35, 35, proto).unwrap();
        let after = vm.heap().get(t_z2, adj_field).unwrap();
        assert!(!vm.lists().contains(after.data, Val::object(t_z1)));

        // Also test a freshly assigned custom vertical adj list on z=2 after
        // unrelated non-adj fields tainted level_only_horizontal_adj.
        let t2_b = tile_id(5, 5, 2);
        let t1_b = tile_id(5, 5, 1);
        let unrelated = vm.alloc_name("planet_river");
        vm.heap().set(tile_id(10, 10, 2), unrelated, Val::num(1.));
        let custom_list = Val { tag: 0x28, data: vm.lists().create(Vec::new(), false) };
        vm.lists().set(custom_list.data, Val::object(t1_b), Val::num(1.));
        vm.heap().set(t2_b, adj_field, custom_list);
        assert_eq!(
            call(vm, "rd_region_released", &[
                Val::num(1.), Val::num(1.), Val::num(1.), Val::num(35.), Val::num(35.),
                Val { tag: 10, data: proto.class }, Val::object(proto.area),
            ]).unwrap(),
            Val::num(0.),
            "sparse vertical_adj_index must detect custom vertical adj link on z+1"
        );
        level::release(vm, 1, 1, 1, 35, 35, proto).unwrap();
        assert!(!vm.lists().contains(custom_list.data, Val::object(t1_b)));
        assert_eq!(
            call(vm, "rd_region_released", &[
                Val::num(1.), Val::num(1.), Val::num(1.), Val::num(35.), Val::num(35.),
                Val { tag: 10, data: proto.class }, Val::object(proto.area),
            ]).unwrap(),
            Val::num(1.),
            "sparse vertical_adj_index must certify clean once vertical link is unlinked"
        );
    });
}

#[test]
fn unload_rollback_paths_match_the_live_contracts() {
    use crate::engine::with_feature_disabled;
    // The corresponding ordinary tests check the same state with each optimization active.
    with_feature_disabled("cleanup_fast_cert", release_certifies_incoming_tables_and_final_writes_before_reuse);
    with_feature_disabled("vertical_adj_index", bulk_commit_with_bound_adj_matches_scalar_and_unlinks_cross_z);
    with_feature_disabled("movable_bulk_fast", movable_unload_certification_and_bulk_delete_enforce_contract_and_fallbacks);
    with_feature_disabled("movable_bulk_fast", scrub_safe_signals_detaches_self_and_safe_elements_but_skips_unsafe);
    with_feature_disabled("cleanup_inc_sync", scrub_safe_signals_preserves_other_registration_paths_to_the_same_tile);
    with_feature_disabled("cleanup_list_index", checked_release_pages_large_incoming_tables_and_bounds_exception_samples);
    with_feature_disabled("cleanup_list_index", release_certifies_incoming_tables_and_final_writes_before_reuse);
    with_feature_disabled("cleanup_list_index", scrub_safe_signals_preserves_other_registration_paths_to_the_same_tile);
    with_feature_disabled("cleanup_list_index", overlay_watchers_are_per_z_and_signal_scrub_updates_index_in_place);
}
