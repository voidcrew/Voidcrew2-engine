//! Multi-client scaling and work-counting regression tests.
use super::*;

fn multi_client_world(depth: u16) -> WireWorld {
    let mut world = crate::net::wire::capture_world_for_tests();
    world.resize_grid(64, 64, depth);
    world.appids.reserve_boot(0..16);
    for id in 0u32..16 {
        world.set_appearance_body(id, [id.to_le_bytes().as_slice(), &[id as u8]].concat());
    }
    world
}

fn setup_active_clients(server: &mut Server, count: usize) -> Vec<(u64, u32)> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let (mut c, _peer) = loopback_client();
        let conn_id = 100 + i as u64;
        let mob_id = 5000 + i as u32;
        c.conn_id = conn_id;
        c.key = Some(0x2030_4000 + i as u32);
        c.phase = Phase::Active;
        c.sent_refresh = true;
        c.skin_sent = true;
        c.res_listed = true;
        c.self_mob = Some(mob_id);
        c.player_x = 16 + (i % 8) as u16 * 3;
        c.player_y = 16 + (i / 8) as u16 * 3;
        c.player_z = (i % 2) as u16;
        let view = Viewport::from_view(15, 15);
        c.assume_bounds(server.world.as_ref().unwrap(), view);
        let (ox, oy, w, h) = server.world.as_ref().unwrap().cache_rect(c.player_x, c.player_y, view);
        c.cache = Some((ox, oy, c.player_z, w, h));
        c.cache_centre = Some((c.player_x, c.player_y, c.player_z));
        c.set_hud(Arc::new(WireHud::default()));
        server.push_client(c);
        out.push((conn_id, mob_id));
    }
    out
}

fn alloc_obj_on_turf(vm: &mut Vm<'_>, x: i32, y: i32, z: i32) -> u32 {
    let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
    let turf = vm.turf_at(x, y, z).expect("turf exists");
    let loc_field = vm.strings.iter().position(|s| s == "loc").unwrap() as u32;
    vm.heap().alloc(obj_class, &[
        (vm.type_field, Val { tag: 0x3f, data: obj_class }),
        (loc_field, Val::object(turf)),
    ])
}

fn build_vm_grid(vm: &mut Vm<'_>, w: i32, h: i32, d: i32) {
    let turf_class = vm.world.default_turf;
    let area_class = vm.world.default_area;
    let area = vm.heap().alloc(area_class, &[(vm.type_field, Val { tag: 0x3f, data: area_class })]);
    let loc_field = vm.strings.iter().position(|s| s == "loc").unwrap() as u32;
    let mut grid = vm.world.grid.borrow_mut();
    grid.dimensions = (w, h, d);
    grid.turfs = vec![0; (w * h * d) as usize];
    for &(x, y, z) in &[(17, 17, 1), (20, 20, 4), (21, 21, 3), (21, 21, 4)] {
        let turf = vm.heap().alloc(turf_class, &[
            (vm.type_field, Val { tag: 0x3f, data: turf_class }),
            (loc_field, Val::object(area)),
        ]);
        let idx = (((z - 1) * h + (y - 1)) * w + (x - 1)) as usize;
        grid.turfs[idx] = turf;
        grid.positions.insert(turf, (x, y, z));
    }
}

/// Regression test for the quadratic `resolve_pending_vis_zs` scan:
/// with 60 connected clients, pending objects on an unviewed z-level must not
/// scan all clients inside every client's `resolve_tiles` / `resync_view` call.
/// Verified by counting scans directly (never by timing) and comparing serial
/// vs parallel wire streams byte-for-byte.
#[test]
fn unviewed_pending_objects_do_not_cause_quadratic_vis_scans() {
    fn run_case(serial: bool) -> (Vec<Vec<u8>>, usize, usize, usize, usize) {
        let mut out_bytes = Vec::new();
        let mut isolated_client_scans = 0;
        let mut isolated_view_scans = 0;
        let mut stacked_client_scans = 0;
        let mut stacked_view_scans = 0;
        crate::runtime::with_test_vm(|vm| {
            vm.engine.jobs = crate::engine::jobs::JobSystem::new(4);
            build_vm_grid(vm, 64, 64, 4);

            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            }).unwrap();
            server.capture_serial = serial;
            server.set_world(multi_client_world(4));
            let clients = setup_active_clients(&mut server, 60);

            // Active vis holder on z=0 (viewed) pointing to a viewed turf on z=0.
            let viewed_holder = vm.turf_at(17, 17, 1).unwrap();
            let viewed_cell = (16u32 * 64) + 16;
            server.vis.set(viewed_holder, Some(VisHolder {
                place: VisPlace::Turf(16, 16, 0),
                items: vec![VisEntry::Turf { cell: viewed_cell, x: 16, y: 16, z: 0 }],
            }));
            server.vis_scanned = true;

            // Phase 1: pending objects on an isolated unviewed z-level (z=3, e.g. overmap).
            let isolated_obj = alloc_obj_on_turf(vm, 20, 20, 4);
            server.place_movable(vm, isolated_obj);
            assert!(server.pending_object_z.contains_key(&isolated_obj), "unviewed z=3 object stays pending");

            server.test_vis_pending_client_scans = 0;
            server.test_vis_pending_view_scans = 0;
            for tick in 0..3 {
                if !serial { server.begin_map_tick(vm); }
                server.flush_vis_contents(vm);
                for &(conn, mob) in &clients {
                    let idx = server.client_index_by_conn(conn).unwrap();
                    let pos = (server.clients[idx].player_x, server.clients[idx].player_y, server.clients[idx].player_z);
                    let target = ViewTarget {
                        mob, eye: mob, mob_mapped: true, eye_perspective: false,
                        dir: 2, pos: Some(pos), view: (15, 15),
                    };
                    server.resync_view(vm, conn, target);
                }
                if !serial { server.finish_map_tick(vm); }
                let _ = tick;
            }
            isolated_client_scans = server.test_vis_pending_client_scans;
            isolated_view_scans = server.test_vis_pending_view_scans;
            assert!(server.pending_object_z.contains_key(&isolated_obj), "isolated z=3 stays pending");

            // Phase 2: stacked unviewed planet (z=3 turfs project z=2 turfs via vis_contents),
            // while all 60 clients remain on z=0 and z=1.
            let lower_obj = alloc_obj_on_turf(vm, 21, 21, 3); // wire z=2
            server.place_movable(vm, lower_obj);
            assert!(server.pending_object_z.contains_key(&lower_obj));
            let upper_turf = vm.turf_at(21, 21, 4).unwrap(); // wire (20, 20, 3)
            let lower_cell = (2u32 * 64 + 20) * 64 + 20;
            server.vis.set(upper_turf, Some(VisHolder {
                place: VisPlace::Turf(20, 20, 3),
                items: vec![VisEntry::Turf { cell: lower_cell, x: 20, y: 20, z: 2 }],
            }));

            server.test_vis_pending_client_scans = 0;
            server.test_vis_pending_view_scans = 0;
            for _ in 0..3 {
                if !serial { server.begin_map_tick(vm); }
                server.flush_vis_contents(vm);
                for &(conn, mob) in &clients {
                    let idx = server.client_index_by_conn(conn).unwrap();
                    let pos = (server.clients[idx].player_x, server.clients[idx].player_y, server.clients[idx].player_z);
                    let target = ViewTarget {
                        mob, eye: mob, mob_mapped: true, eye_perspective: false,
                        dir: 2, pos: Some(pos), view: (15, 15),
                    };
                    server.resync_view(vm, conn, target);
                }
                if !serial { server.finish_map_tick(vm); }
            }
            stacked_client_scans = server.test_vis_pending_client_scans;
            stacked_view_scans = server.test_vis_pending_view_scans;
            assert!(server.pending_object_z.contains_key(&lower_obj), "unviewed z=2 stays pending");

            // Phase 3: client 0 lands on z=3 at (20, 20, 3) in the real tick order
            // (`flush_vis_contents` before `resync_view` on tick N, then `flush_vis_contents` on tick N+1).
            let (conn0, mob0) = clients[0];
            let landed = ViewTarget {
                mob: mob0, eye: mob0, mob_mapped: true, eye_perspective: false,
                dir: 2, pos: Some((20, 20, 3)), view: (15, 15),
            };
            if !serial { server.begin_map_tick(vm); }
            server.flush_vis_contents(vm);
            server.resync_view(vm, conn0, landed);
            if !serial { server.finish_map_tick(vm); }

            assert!(!server.pending_object_z.contains_key(&isolated_obj), "z=3 resolved on landing");
            assert!(!server.pending_object_z.contains_key(&lower_obj), "vis-projected z=2 resolved on landing");
            assert!(server.world.as_ref().unwrap().objects.get(isolated_obj).is_some());
            assert!(server.world.as_ref().unwrap().objects.get(lower_obj).is_some());

            // Next tick publishes the projected z=2 vis_contents to client 0.
            if !serial { server.begin_map_tick(vm); }
            server.flush_vis_contents(vm);
            if !serial { server.finish_map_tick(vm); }

            out_bytes = server.clients.iter().map(|c| c.out.to_vec()).collect();
        });
        (out_bytes, isolated_client_scans, isolated_view_scans, stacked_client_scans, stacked_view_scans)
    }

    let (serial_bytes, iso_c_s, iso_v_s, stack_c_s, stack_v_s) = run_case(true);
    let (par_bytes, iso_c_p, iso_v_p, stack_c_p, stack_v_p) = run_case(false);

    assert_eq!(serial_bytes, par_bytes, "serial and parallel wire streams must match byte-for-byte");
    // Isolated unviewed z-level: zero client or view vis scans across all 3 ticks (old code: 3 * 61 * 60 = 10,980).
    assert_eq!(iso_c_s, 0);
    assert_eq!(iso_v_s, 0);
    assert_eq!(iso_c_p, 0);
    assert_eq!(iso_v_p, 0);
    // Stacked unviewed z-level: at most O(C) = 60 scans across 3 ticks (never O(C^2) = 10,980).
    assert!(stack_c_s <= 60, "expected <= 60 client scans across 3 ticks, got {stack_c_s}");
    assert!(stack_c_p <= 60, "expected <= 60 client scans across 3 ticks, got {stack_c_p}");
    assert!(stack_v_s <= 60, "expected <= 60 view scans across 3 ticks, got {stack_v_s}");
    assert!(stack_v_p <= 60, "expected <= 60 view scans across 3 ticks, got {stack_v_p}");
}
