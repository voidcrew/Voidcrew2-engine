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
            assert!(server.pending_objects.contains(isolated_obj), "unviewed z=3 object stays pending");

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
            assert!(server.pending_objects.contains(isolated_obj), "isolated z=3 stays pending");

            // Phase 2: stacked unviewed planet (z=3 turfs project z=2 turfs via vis_contents),
            // while all 60 clients remain on z=0 and z=1.
            let lower_obj = alloc_obj_on_turf(vm, 21, 21, 3); // wire z=2
            server.place_movable(vm, lower_obj);
            assert!(server.pending_objects.contains(lower_obj));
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
            assert!(server.pending_objects.contains(lower_obj), "unviewed z=2 stays pending");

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

            assert!(!server.pending_objects.contains(isolated_obj), "z=3 resolved on landing");
            assert!(!server.pending_objects.contains(lower_obj), "vis-projected z=2 resolved on landing");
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

/// Regression test for `refresh_client_huds` (`span:hud_screens`):
/// with 60 clients holding 50 screen objects each, mutating 1 screen object per
/// client must rebuild only those 60 objects (not all 3,000) while producing
/// byte-identical wire output to a full uncached rebuild.
#[test]
fn incremental_hud_refresh_only_rebuilds_changed_screen_objects() {
    fn run_hud(serial: bool, clear_cache_before_update: bool) -> (Vec<Vec<u8>>, usize, usize, usize) {
        let mut out_bytes = Vec::new();
        let mut init_rebuilt = 0;
        let mut idle_rebuilt = 0;
        let mut delta_rebuilt = 0;
        crate::runtime::with_test_vm(|vm| {
            vm.engine.jobs = crate::engine::jobs::JobSystem::new(4);
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            }).unwrap();
            server.capture_serial = serial;
            server.set_world(multi_client_world(2));

            let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
            let client_class = vm.class_paths.iter().position(|p| p == "/client").unwrap_or(0) as u32;
            let screen_field = vm.alloc_name("screen");
            let icon_state_field = vm.alloc_name("icon_state");
            let state_a = Val { tag: 0x06, data: vm.alloc_name("hud_a") };
            let state_b = Val { tag: 0x06, data: vm.alloc_name("hud_b") };

            let mut first_screen_objs = Vec::with_capacity(60);
            for i in 0..60 {
                let mut screen_items = Vec::with_capacity(50);
                for j in 0..50 {
                    let obj = vm.heap().alloc(obj_class, &[
                        (vm.type_field, Val { tag: 0x3f, data: obj_class }),
                        (icon_state_field, state_a),
                    ]);
                    if j == 0 {
                        first_screen_objs.push(obj);
                    }
                    screen_items.push(Val::object(obj));
                }
                let list_id = vm.lists().create(screen_items, false);
                let vm_client = vm.heap().alloc(client_class, &[
                    (screen_field, Val { tag: 0x28, data: list_id }),
                ]);
                let (mut c, _peer) = loopback_client();
                c.conn_id = 200 + i as u64;
                c.key = Some(0x3040_5000 + i as u32);
                c.phase = Phase::Active;
                c.sent_refresh = true;
                c.skin_sent = true;
                c.res_listed = true;
                c.vm_client = Some(vm_client);
                server.push_client(c);
            }

            // Pass 1: initial build of 60 * 50 = 3,000 screen objects.
            server.test_hud_objects_rebuilt = 0;
            if !serial { server.begin_map_tick(vm); }
            server.refresh_client_huds(vm, &[]);
            if !serial { server.finish_map_tick(vm); }
            init_rebuilt = server.test_hud_objects_rebuilt;

            // Pass 2: idle tick, nothing changed.
            server.test_hud_objects_rebuilt = 0;
            if !serial { server.begin_map_tick(vm); }
            server.refresh_client_huds(vm, &[]);
            if !serial { server.finish_map_tick(vm); }
            idle_rebuilt = server.test_hud_objects_rebuilt;

            // Pass 3: mutate 1 screen object per client (simulating SSmobs/Life).
            for &obj in &first_screen_objs {
                vm.heap().allocated_set(obj, icon_state_field, state_b);
            }
            if clear_cache_before_update {
                for c in &mut server.clients {
                    c.hud_object_digests.clear();
                }
            }
            server.test_hud_objects_rebuilt = 0;
            if !serial { server.begin_map_tick(vm); }
            server.refresh_client_huds(vm, &[]);
            if !serial { server.finish_map_tick(vm); }
            delta_rebuilt = server.test_hud_objects_rebuilt;

            out_bytes = server.clients.iter().map(|c| c.out.to_vec()).collect();
        });
        (out_bytes, init_rebuilt, idle_rebuilt, delta_rebuilt)
    }

    let (full_bytes, full_init, full_idle, full_delta) = run_hud(true, true);
    let (inc_serial, inc_s_init, inc_s_idle, inc_s_delta) = run_hud(true, false);
    let (inc_par, inc_p_init, inc_p_idle, inc_p_delta) = run_hud(false, false);

    assert_eq!(full_init, 3000);
    assert_eq!(full_idle, 0);
    assert_eq!(full_delta, 3000, "uncached baseline rebuilds all 3,000 objects");

    assert_eq!(inc_s_init, 3000);
    assert_eq!(inc_s_idle, 0);
    assert_eq!(inc_s_delta, 60, "incremental serial must rebuild only the 60 changed objects");
    assert_eq!(inc_p_init, 3000);
    assert_eq!(inc_p_idle, 0);
    assert_eq!(inc_p_delta, 60, "incremental parallel must rebuild only the 60 changed objects");

    assert_eq!(full_bytes, inc_serial, "incremental serial HUD wire stream must match full rebuild byte-for-byte");
    assert_eq!(full_bytes, inc_par, "incremental parallel HUD wire stream must match full rebuild byte-for-byte");
}

/// Regression test for `sync_player_identities`: unchanged mobs must not rebuild
/// full appearances every tick, while changed mobs rebuild and emit `0x0026`+`0x0009`.
#[test]
fn sync_player_identities_skips_unchanged_mobs_and_rebuilds_on_change() {
    crate::runtime::with_test_vm(|vm| {
        vm.engine.jobs = crate::engine::jobs::JobSystem::new(4);
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        }).unwrap();
        server.set_world(multi_client_world(2));

        let mob_class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
        let client_class = vm.class_paths.iter().position(|p| p == "/client").unwrap_or(0) as u32;
        let mob_field = vm.alloc_name("mob");
        let icon_state_field = vm.alloc_name("icon_state");
        let state_a = Val { tag: 0x06, data: vm.alloc_name("mob_a") };
        let state_b = Val { tag: 0x06, data: vm.alloc_name("mob_b") };

        let mut mobs = Vec::with_capacity(60);
        for i in 0..60 {
            let mob = vm.heap().alloc(mob_class, &[
                (vm.type_field, Val { tag: 0x3f, data: mob_class }),
                (icon_state_field, state_a),
            ]);
            let vm_client = vm.heap().alloc(client_class, &[
                (mob_field, Val::object(mob)),
            ]);
            let (mut c, _peer) = loopback_client();
            c.conn_id = 300 + i as u64;
            c.key = Some(0x4050_6000 + i as u32);
            c.phase = Phase::Active;
            c.sent_refresh = true;
            c.skin_sent = true;
            c.res_listed = true;
            c.vm_client = Some(vm_client);
            server.push_client(c);
            mobs.push(mob);
        }

        // Tick 1: builds all 60 identities.
        server.test_identity_rebuilds = 0;
        crate::sync_player_identities(vm, &mut server, &[]);
        assert_eq!(server.test_identity_rebuilds, 60);
        for c in &mut server.clients {
            c.out.clear();
        }

        // Tick 2: nothing changed -> zero rebuilds, zero bytes sent.
        server.test_identity_rebuilds = 0;
        crate::sync_player_identities(vm, &mut server, &[]);
        assert_eq!(server.test_identity_rebuilds, 0);
        assert!(server.clients.iter().all(|c| c.out.is_empty()));

        // Tick 3: 2 mobs change icon_state -> exactly 2 rebuilds and 2 clients emit frames.
        vm.heap().allocated_set(mobs[5], icon_state_field, state_b);
        vm.heap().allocated_set(mobs[42], icon_state_field, state_b);
        server.test_identity_rebuilds = 0;
        crate::sync_player_identities(vm, &mut server, &[]);
        assert_eq!(server.test_identity_rebuilds, 2);
        for (i, c) in server.clients.iter().enumerate() {
            if i == 5 || i == 42 {
                assert!(!c.out.is_empty(), "changed mob {i} must send identity update");
            } else {
                assert!(c.out.is_empty(), "unchanged mob {i} must emit nothing");
            }
        }
    });
}

/// Regression test for the 510x510 first-landing and deferred-ruin hitches:
/// landing on a 510x510 level with thousands of scattered pending objects must
/// materialize only the viewport's nearby 16x16 chunks (plus potentially wide
/// objects), far-away ruins spawned while a viewer is elsewhere on the same z
/// must stay deferred, and moving near them must materialize the exact same
/// visible objects as eager placement.
#[test]
fn first_landing_on_510_level_resolves_only_viewport_chunks() {
    fn run_510(eager: bool) -> (Vec<u32>, Vec<u32>, usize, usize) {
        let mut held_at_center = Vec::new();
        let mut held_at_ruin = Vec::new();
        let mut landing_resolved = 0usize;
        let mut ruin_still_pending = 0usize;
        crate::runtime::with_test_vm(|vm| {
            let (w, h, d) = (510i32, 510i32, 2i32);
            let turf_class = vm.world.default_turf;
            let area_class = vm.world.default_area;
            let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
            let loc_field = vm.strings.iter().position(|s| s == "loc").unwrap() as u32;
            let pixel_x_field = vm.alloc_name("pixel_x");
            let area = vm.heap().alloc(area_class, &[(vm.type_field, Val { tag: 0x3f, data: area_class })]);
            {
                let mut grid = vm.world.grid.borrow_mut();
                grid.dimensions = (w, h, d);
                grid.turfs = vec![0; (w * h * d) as usize];
            }
            let ensure_turf = |vm: &mut Vm<'_>, x: i32, y: i32, z: i32| -> u32 {
                if let Some(existing) = vm.turf_at(x, y, z)
                    && existing != 0
                {
                    return existing;
                }
                let turf = vm.heap().alloc(turf_class, &[
                    (vm.type_field, Val { tag: 0x3f, data: turf_class }),
                    (loc_field, Val::object(area)),
                ]);
                let mut grid = vm.world.grid.borrow_mut();
                let idx = (((z - 1) * h + (y - 1)) * w + (x - 1)) as usize;
                grid.turfs[idx] = turf;
                grid.positions.insert(turf, (x, y, z));
                turf
            };

            let mut world = crate::net::wire::capture_world_for_tests();
            world.resize_grid(510, 510, 2);
            world.appids.reserve_boot(0..16);
            for id in 0u32..16 {
                world.set_appearance_body(id, [id.to_le_bytes().as_slice(), &[id as u8]].concat());
            }
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            }).unwrap();
            server.capture_serial = true;
            server.set_world(world);
            let clients = setup_active_clients(&mut server, 1);
            let (conn, mob) = clients[0];

            // Scatter 4 normal objects in each of 31x31 chunks across z=2 (wire z=1).
            let mut corner_obj = 0u32;
            let mut center_obj = 0u32;
            let mut all_objs = Vec::new();
            for cy in 0..31i32 {
                for cx in 0..31i32 {
                    let tx = cx * 16 + 8;
                    let ty = cy * 16 + 8;
                    let turf = ensure_turf(vm, tx, ty, 2);
                    for k in 0..4 {
                        let obj = vm.heap().alloc(obj_class, &[
                            (vm.type_field, Val { tag: 0x3f, data: obj_class }),
                            (loc_field, Val::object(turf)),
                        ]);
                        if cx == 0 && cy == 0 && k == 0 { corner_obj = obj; }
                        if cx == 15 && cy == 15 && k == 0 { center_obj = obj; }
                        all_objs.push(obj);
                    }
                }
            }
            // Two potentially wide objects (pixel_x = 400) in far corners of z=2.
            let wide_turf_a = ensure_turf(vm, 10, 490, 2);
            let wide_turf_b = ensure_turf(vm, 490, 10, 2);
            let wide_a = vm.heap().alloc(obj_class, &[
                (vm.type_field, Val { tag: 0x3f, data: obj_class }),
                (loc_field, Val::object(wide_turf_a)),
                (pixel_x_field, Val::num(400.0)),
            ]);
            let wide_b = vm.heap().alloc(obj_class, &[
                (vm.type_field, Val { tag: 0x3f, data: obj_class }),
                (loc_field, Val::object(wide_turf_b)),
                (pixel_x_field, Val::num(400.0)),
            ]);
            all_objs.push(wide_a);
            all_objs.push(wide_b);

            for &obj in &all_objs {
                if eager {
                    server.place_movable_now(vm, obj);
                } else {
                    server.place_movable(vm, obj);
                }
            }
            if !eager {
                assert_eq!(server.pending_objects.len(), all_objs.len());
            }

            // Land at center (248, 248, 1) -> wire (247, 247, 1), right next to chunk (15, 15).
            server.test_pending_objects_resolved = 0;
            let land_center = ViewTarget {
                mob, eye: mob, mob_mapped: true, eye_perspective: false,
                dir: 2, pos: Some((247, 247, 1)), view: (15, 15),
            };
            server.resync_view(vm, conn, land_center);
            server.flush_vm_object_deltas(vm);
            landing_resolved = server.test_pending_objects_resolved;

            if !eager {
                assert!(server.world.as_ref().unwrap().objects.get(center_obj).is_some(), "viewport object materialized");
                assert!(server.world.as_ref().unwrap().objects.get(wide_a).is_some(), "wide object materialized");
                assert!(server.world.as_ref().unwrap().objects.get(wide_b).is_some(), "wide object materialized");
                assert!(server.pending_objects.contains(corner_obj), "far corner object remains deferred");
            }
            held_at_center = server.clients[0].held_by_object.keys().copied().collect();
            held_at_center.sort_unstable();

            // Stamp a 200-object deferred ruin far away at (10, 10, 2) while player stays at center.
            let ruin_turf = ensure_turf(vm, 10, 10, 2);
            let mut ruin_objs = Vec::with_capacity(200);
            for _ in 0..200 {
                let obj = vm.heap().alloc(obj_class, &[
                    (vm.type_field, Val { tag: 0x3f, data: obj_class }),
                    (loc_field, Val::object(ruin_turf)),
                ]);
                if eager {
                    server.place_movable_now(vm, obj);
                } else {
                    server.place_movable(vm, obj);
                }
                ruin_objs.push(obj);
            }
            server.flush_vm_object_deltas(vm);
            ruin_still_pending = ruin_objs.iter().filter(|&&id| server.pending_objects.contains(id)).count();

            // Move player to the ruin at wire (9, 9, 1): ruin objects must now materialize on wire.
            let visit_ruin = ViewTarget {
                mob, eye: mob, mob_mapped: true, eye_perspective: false,
                dir: 2, pos: Some((9, 9, 1)), view: (15, 15),
            };
            server.resync_view(vm, conn, visit_ruin);
            server.flush_vm_object_deltas(vm);
            if !eager {
                assert!(ruin_objs.iter().all(|&id| !server.pending_objects.contains(id)), "ruin resolved when viewed");
            }
            held_at_ruin = server.clients[0].held_by_object.keys().copied().collect();
            held_at_ruin.sort_unstable();
        });
        (held_at_center, held_at_ruin, landing_resolved, ruin_still_pending)
    }

    let (eager_center, eager_ruin, _, _) = run_510(true);
    let (chunk_center, chunk_ruin, landing_resolved, ruin_pending) = run_510(false);

    assert_eq!(chunk_center, eager_center, "chunked landing must hold the exact same visible objects as eager");
    assert_eq!(chunk_ruin, eager_ruin, "chunked visit to far ruin must hold the exact same visible objects as eager");
    assert!(
        landing_resolved <= 120,
        "landing on 510x510 must resolve only local chunks + wide objects (got {landing_resolved} of 3846)"
    );
    assert!(landing_resolved >= 6, "landing must resolve local center objects and wide objects");
    assert_eq!(ruin_pending, 200, "far-away deferred ruin spawned on viewed z must stay completely deferred");
}

/// Merge audit proof: a ruin installed via sliced handover must update viewport-filtered
/// wire tracking (`pending_objects`, `WorldObjects`, `held_by_object`, `dm_vis`) identically
/// to a normal load for BOTH a client standing adjacent while it installs AND a client who
/// walks into a far installed ruin afterwards, while clearing deleted/replaced objects and
/// stale turf `vis_contents`.
#[test]
fn handover_install_updates_adjacent_and_late_arriving_clients_and_replaces_old_vis() {
    use crate::engine::bridge::{self as api, BridgeCx, BridgeOut};
    use crate::engine::handover::{self, pool, transfer};
    use crate::engine::tiles::{Proto, TileMap, tile_id};
    use crate::runtime::set_loc;
    use std::rc::Rc;

    let _pool_guard = pool::test_lock();

    crate::runtime::with_test_vm(|vm| {
        let (w, h, d) = (128u16, 128u16, 2u16);
        let obj_class = vm.class_paths.iter().position(|p| p == "/obj").unwrap() as u32;
        let default_turf = vm.world.default_turf;
        let default_area = vm.world.default_area;
        let ground_area = vm.heap().alloc(default_area, &[]);
        let listen = vm.alloc_name("_listen_lookup");
        let sig_procs = vm.alloc_name("_signal_procs");
        {
            let world = Rc::get_mut(&mut vm.world).unwrap();
            let mut map = TileMap::new(
                vm.type_field,
                vm.density_id,
                vm.opacity_id,
                vec![],
                world.ref_counts.clone(),
                world.next_object_creation.clone(),
            );
            map.listener_fields.push(listen);
            let tiles = Rc::new(map);
            tiles.resize_xy(w, h);
            tiles.grow_z(d, Proto { class: default_turf, area: ground_area });
            world.bindings = tiles.bindings.clone();
            world.tiles = Some(tiles.clone());
            let grid = world.grid.get_mut();
            grid.dimensions = (w.into(), h.into(), d.into());
            grid.turfs.clear();
            grid.positions.tiles = Some(tiles.clone());
            world.contents.get_mut().tiles = Some(tiles);
            world.class_var_order[default_turf as usize].extend([vm.name_id, listen, sig_procs]);
        }

        let mut world = multi_client_world(d);
        world.resize_grid(w, h, d);
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        })
        .unwrap();
        server.capture_serial = true;
        server.set_world(world);
        let clients = setup_active_clients(&mut server, 2);
        let (conn_adj, mob_adj) = clients[0];
        let (conn_far, mob_far) = clients[1];

        // Position Client 0 adjacent to ruin site A (6,6,2 -> wire 5,5,1) and Client 1 far away at (111,111,2 -> wire 110,110,1).
        let view_adj = ViewTarget {
            mob: mob_adj, eye: mob_adj, mob_mapped: true, eye_perspective: false,
            dir: 2, pos: Some((4, 4, 1)), view: (15, 15),
        };
        let view_far = ViewTarget {
            mob: mob_far, eye: mob_far, mob_mapped: true, eye_perspective: false,
            dir: 2, pos: Some((110, 110, 1)), view: (15, 15),
        };
        server.resync_view(vm, conn_adj, view_adj);
        server.resync_view(vm, conn_far, view_far);
        server.flush_vm_object_deltas(vm);
        server.flush_vis_contents(vm);
        vm.world.enable_journal();

        // Place an old movable + stale vis_contents on site A (6,6,2) so Client 0 holds them before install.
        let f = vm.standalone_frame(Val::null(), 0);
        let site_a_t0 = tile_id(6, 6, 2);
        let old_obj = vm.heap().alloc(obj_class, &[(vm.type_field, Val { tag: 0x3f, data: obj_class })]);
        set_loc(&f, old_obj, Val::object(site_a_t0));
        let stale_vis_item = vm.heap().alloc(obj_class, &[(vm.type_field, Val { tag: 0x3f, data: obj_class })]);
        let vc_field = vm.special_list_ids()[4];
        let stale_vc = vm.lists().create(vec![Val::object(stale_vis_item)], false);
        let mut tf = vm.standalone_frame(Val::object(site_a_t0), 0);
        tf.set_cache(Val::object(site_a_t0));
        vm.assign(&mut tf, crate::runtime::Var::Field(vc_field), Val { tag: 0x28, data: stale_vc }, 0).unwrap();

        let drain_tick = |vm: &Vm<'_>, server: &mut Server| {
            let muts: Vec<_> = vm.world.mutations.borrow_mut().drain(..).collect();
            for m in muts {
                server.apply_map_mutation(vm, &[], m);
            }
            server.flush_vm_object_deltas(vm);
            server.flush_vis_contents(vm);
            server.resync_view(vm, conn_adj, view_adj);
            server.resync_view(vm, conn_far, view_far);
            server.flush_vm_object_deltas(vm);
        };
        drain_tick(vm, &mut server);
        assert!(server.clients[0].held_by_object.contains_key(&old_obj), "adjacent client sees pre-install object");
        assert!(server.dm_vis.contains_key(&site_a_t0), "adjacent site had pre-install turf vis_contents");

        // Capture a 2x1 ruin on z=1 at (2,2,1)..(3,2,1) with 2 movables and a vis_contents edge.
        let cx = BridgeCx { vm, frame: &f, depth: 0, func: "test" };
        let rules_spec = api::make_assoc(
            &cx,
            &[
                ("strict", api::make_num(1.0)),
                ("rules", api::make_list(&cx, &[])),
                ("allow_positional", api::make_list(&cx, &[])),
                ("time_fields", api::make_list(&cx, &[])),
            ],
        );
        handover::set_rules(&cx, &[rules_spec]).unwrap();
        let rect_b = api::make_list(
            &cx,
            &[api::make_list(&cx, &[api::make_num(2.0), api::make_num(2.0), api::make_num(1.0), api::make_num(2.0), api::make_num(1.0)])],
        );
        handover::mark(&cx, &[api::make_assoc(&cx, &[("rects", rect_b)])]).unwrap();
        let b_t0 = tile_id(2, 2, 1);
        let b_t1 = tile_id(3, 2, 1);
        let b_area = vm.heap().alloc(default_area, &[]);
        set_loc(&f, b_t0, Val::object(b_area));
        set_loc(&f, b_t1, Val::object(b_area));
        let b_obj = vm.heap().alloc(obj_class, &[(vm.type_field, Val { tag: 0x3f, data: obj_class })]);
        let b_vis = vm.heap().alloc(obj_class, &[(vm.type_field, Val { tag: 0x3f, data: obj_class })]);
        set_loc(&f, b_obj, Val::object(b_t0));
        set_loc(&f, b_vis, Val::object(b_t1));
        let b_vc = vm.lists().create(vec![Val::object(b_vis)], false);
        let mut bf = vm.standalone_frame(Val::object(b_obj), 0);
        bf.set_cache(Val::object(b_obj));
        vm.assign(&mut bf, crate::runtime::Var::Field(vc_field), Val { tag: 0x28, data: b_vc }, 0).unwrap();

        let cap_file = std::env::temp_dir().join(format!("wp269_wire_vis_{}.capture", std::process::id()));
        let cap_path = cap_file.to_string_lossy().to_string();
        let cap_spec = api::make_assoc(
            &cx,
            &[
                ("rects", rect_b),
                ("file", api::make_text(&cx, &cap_path)),
                ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
            ],
        );
        let _ = transfer::capture(&cx, &[cap_spec]).unwrap();
        // Clear builder mutations on z=1 before testing live install on z=2.
        drain_tick(vm, &mut server);

        // Delete old_obj on site A (as rd_ho_scrub_replaced_turf does), then sliced-install ruin at site A (6,6,2).
        vm.delete_object(&f, Val::object(old_obj), 0).unwrap();
        drain_tick(vm, &mut server);
        assert!(!server.clients[0].held_by_object.contains_key(&old_obj), "deleted old object removed from adjacent client");

        let install_at = |x: i32, y: i32, server: &mut Server| {
            let rect_i = api::make_list(
                &cx,
                &[api::make_list(&cx, &[api::make_num(x as f64), api::make_num(y as f64), api::make_num(2.0), api::make_num(2.0), api::make_num(1.0)])],
            );
            let bspec = api::make_assoc(
                &cx,
                &[
                    ("rects", rect_i),
                    ("file", api::make_text(&cx, &cap_path)),
                    ("anchors", api::make_assoc(&cx, &[("ground_area", Val::object(ground_area))])),
                ],
            );
            let bres = match transfer::session_begin(&cx, &[bspec]).unwrap() {
                BridgeOut::Value(v) => v,
                _ => panic!("unexpected wait"),
            };
            let h = vm.lists().get(bres.data, api::make_text(&cx, "handle")).unwrap();
            loop {
                let sr = match transfer::session_step(&cx, &[h, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                drain_tick(vm, server);
                if vm.lists().get(sr.data, api::make_text(&cx, "done")) == Some(Val::num(1.0)) {
                    break;
                }
            }
            loop {
                let cr = match transfer::session_commit_step(&cx, &[h, api::make_num(0.5)]).unwrap() {
                    BridgeOut::Value(v) => v,
                    _ => panic!("unexpected wait"),
                };
                drain_tick(vm, server);
                if vm.lists().get(cr.data, api::make_text(&cx, "done")) == Some(Val::num(1.0)) {
                    break;
                }
            }
        };

        // Install Site A right next to Client 0.
        install_at(6, 6, &mut server);
        let a_obj = vm.world.contents.borrow().get(tile_id(6, 6, 2))[0];
        let a_vis = vm.world.contents.borrow().get(tile_id(7, 6, 2))[0];
        assert!(server.clients[0].held_by_object.contains_key(&a_obj), "adjacent client immediately sees installed object");
        assert!(server.clients[0].held_by_object.contains_key(&a_vis), "adjacent client immediately sees installed vis child");
        assert!(!server.dm_vis.contains_key(&site_a_t0), "stale turf dm_vis cleared after replacement");
        assert!(server.dm_vis.contains_key(&a_obj), "new movable dm_vis published on commit");
        assert!(!server.clients[1].held_by_object.contains_key(&a_obj), "far client does not hold site A object");

        // Install Site B at (60,60,2), well outside both clients' padded viewports -> plain
        // objects stay deferred in pending_objects and neither client holds Site B yet.
        install_at(60, 60, &mut server);
        let b2_obj = vm.world.contents.borrow().get(tile_id(60, 60, 2))[0];
        let b2_vis = vm.world.contents.borrow().get(tile_id(61, 60, 2))[0];
        assert!(server.pending_objects.contains(b2_vis), "unviewed non-holder ruin object stays spatially deferred");
        assert!(!server.clients[0].held_by_object.contains_key(&b2_obj), "client 0 does not hold far site B");
        assert!(!server.clients[1].held_by_object.contains_key(&b2_obj), "client 1 does not hold far site B before arrival");

        // Walk Client 1 into Site B -> both objects materialize and appear in Client 1's held objects!
        let visit_b = ViewTarget {
            mob: mob_far, eye: mob_far, mob_mapped: true, eye_perspective: false,
            dir: 2, pos: Some((58, 58, 1)), view: (15, 15),
        };
        server.resync_view(vm, conn_far, visit_b);
        server.flush_vm_object_deltas(vm);
        server.flush_vis_contents(vm);
        assert!(!server.pending_objects.contains(b2_vis), "site B object resolved when client walks in");
        assert!(server.clients[1].held_by_object.contains_key(&b2_obj), "late-arriving client sees site B object");
        assert!(server.clients[1].held_by_object.contains_key(&b2_vis), "late-arriving client sees site B vis child");

        let _ = std::fs::remove_file(&cap_file);
        pool::reset_for_test();
    });
}
