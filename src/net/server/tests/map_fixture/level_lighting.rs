use super::*;
use crate::engine::{
    level::{Cell, LookKey, Rect, stack::Plane},
    lighting::{test_light_call, with_lighting_fixture},
    tiles::{Proto, tile_id},
};
use crate::runtime::{Var, WORLD};

fn text(vm: &Vm, value: &str) -> Val {
    Val {
        tag: 6,
        data: vm.alloc_string(value.into()),
    }
}

fn list(vm: &Vm, values: Vec<Val>) -> Val {
    Val {
        tag: 0x28,
        data: vm.lists().create(values, false),
    }
}

// Start at the level publisher's boundary with a specialized v3 image, the
// compact cell/look palette, and the same rectangle notification as install.
fn replace_stack_cell(vm: &Vm, server: &mut Server, proto: Proto, offset: u16) {
    let tiles = vm.world.tiles.as_ref().unwrap();
    let state = vm.alloc_name("icon_state");
    let frame = vm.standalone_frame(WORLD, 0);
    let plane = Plane {
        offset,
        above: None,
        below: None,
    };
    let shifted = |base| plane.shifted(vm, Val::num(base)).unwrap();
    let overlay = |name, base| {
        let obj = vm.heap().alloc(3, &[(state, text(vm, name))]);
        let app = vm.read_appearance(&frame, Val::object(obj));
        vm.appearance_on_plane(&frame, app, shifted(base))
    };
    let base = tiles
        .register_image(
            proto.class,
            vec![(state, text(vm, "ore"))],
            HashMap::new(),
            3,
        )
        .unwrap();
    let image = tiles
        .specialize_image(
            base,
            &[
                (vm.alloc_name("plane"), shifted(-4.)),
                (
                    vm.special_list_ids()[0],
                    list(
                        vm,
                        vec![overlay("mineral-mask", -5.), overlay("area-light", 10.)],
                    ),
                ),
            ],
        )
        .unwrap();
    let rect = Rect {
        z: 1,
        x: 7,
        y: 3,
        w: 1,
        h: 1,
    };
    let cell = Cell {
        image,
        ..Default::default()
    };
    let look = LookKey {
        class: proto.class,
        image,
        junction: 0,
        variant: image,
    };
    tiles.replace_rect(
        rect,
        proto,
        Some((&[cell], &[proto.class], &[proto.area], &[look])),
    );
    let Rect { z, x, y, w, h } = rect;
    vm.world
        .note_mutation(MapMutation::TilesReplaced { z, x, y, w, h });
    crate::flush_map_mutations(server, vm, &[]);
}

fn decoded_appearances(link: &MapLink) -> Vec<AppearanceRecord> {
    let mut reader = FrameReader::new();
    reader.feed(&link.out.to_vec());
    let mut records = Vec::new();
    while let Some(frame) = reader.next().unwrap() {
        if frame.typ == S2C_APPEARANCE {
            let body = decrypt_body(&frame.payload, link.key.unwrap()).unwrap();
            records.push(AppearanceRecord::decode(&body, wide_verb_ids()).unwrap());
        }
    }
    records
}

fn level_stream(vm: &Vm, proto: Proto, serial: bool) -> Capture {
    let mut server = Server::bind(ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    })
    .unwrap();
    server.capture_serial = serial;
    let mut scene = crate::net::wire::capture_world_for_tests();
    let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
    scene.resize_grid(w, h, d);
    scene.appids.reserve_boot(0..16);
    for id in [51, 52] {
        let (mut c, _) = loopback_client();
        c.conn_id = id;
        c.key = Some(2121 + id as u32);
        c.phase = Phase::Active;
        c.sent_refresh = true;
        c.send_full_cache(&scene, 4, 4, 0, scene.viewport());
        c.out.clear();
        server.clients.push(c);
    }
    server.set_world(scene);
    vm.world.journal_enabled.set(true);
    let mut result = Capture(Vec::new());
    let n = Val::num;
    let light = |name, args: &[Val]| test_light_call(vm, name, args).unwrap();
    let receiver = Val::object(tile_id(3, 5, 1));
    vm.advance_clock();
    light(
        "rd_light_region",
        &[n(1.), n(3.), n(5.), n(1.), n(1.), n(1.)],
    );
    light("rd_light_set", &[receiver, n(5.), n(1.), Val::null()]);
    server.begin_map_tick(vm);
    // Two generations for the same cell are queued before either worker runs.
    replace_stack_cell(vm, &mut server, proto, 1);
    let other_area = vm.heap().alloc(vm.world.default_area, &[]);
    replace_stack_cell(
        vm,
        &mut server,
        Proto {
            area: other_area,
            ..proto
        },
        2,
    );
    if !serial {
        let busy = vm.world.globals.borrow();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| server.finish_map_tick(vm)))
                .is_err()
        );
        drop(busy);
        assert!(server.clients.iter().all(|c| c.plan.is_some()));
        assert_eq!(light("rd_light_pending", &[]), n(1.));
    }
    server.finish_map_tick(vm);
    for c in &server.clients {
        let mut frames = FrameReader::new();
        frames.feed(&c.out.to_vec());
        let mut cells = Vec::new();
        while let Some(frame) = frames.next().unwrap() {
            assert!(!matches!(frame.typ, S2C_MAPGRID | S2C_TURFGRID));
            if frame.typ == S2C_CELL_REFRESH {
                let body = decrypt_body(&frame.payload,c.key.unwrap()).unwrap();
                assert_eq!(u16::from_le_bytes(body[..2].try_into().unwrap()),1);
                cells.push(u32::from_le_bytes(body[2..6].try_into().unwrap()));
            }
        }
        assert_eq!(cells,[2*u32::from(w)+6;2]); // Same cell replaced twice on purpose.
        let records = decoded_appearances(c);
        let parents: Vec<_> = records
            .iter()
            .enumerate()
            .filter(|(_, r)| r.icon_state == "ore")
            .collect();
        assert_eq!(parents.len(), 2);
        for ((index, parent), offset) in parents.into_iter().zip([100, 200]) {
            assert_eq!(parent.vars.plane, -4 - offset);
            assert_eq!(parent.overlays.len(), 2);
            for (name, plane) in [("mineral-mask", -5), ("area-light", 10)] {
                let child = records[..index]
                    .iter()
                    .rev()
                    .find(|r| r.icon_state == name)
                    .unwrap();
                assert_eq!(child.vars.plane, plane - offset);
                assert!(parent.overlays.contains(&child.id));
            }
        }
    }
    result.checkpoint("two level replacements", &mut server);

    // Model the DM receiver drain on the following served tick. The copied
    // underlay is visible to the link, while the opacity copy re-dirties light.
    vm.advance_clock();
    let rows = vm.lists().items(light("rd_light_drain", &[n(1.)]).data);
    assert_eq!(rows.len(), 1);
    let row = vm.lists().items(rows[0].data);
    assert_eq!((&row[..2], row.len()), (&[receiver, n(1.)][..], 14));
    let alpha = (255. * row[2].as_f32()).round();
    assert!(alpha > 0.);
    let state = vm.alloc_name("icon_state");
    let under = vm.heap().alloc(
        3,
        &[
            (state, text(vm, "receiver-light")),
            (vm.alloc_name("alpha"), n(alpha)),
        ],
    );
    let mut frame = vm.standalone_frame(WORLD, 0);
    let app = vm.read_appearance(&frame, Val::object(under));
    let source = vm.heap().alloc(
        3,
        &[
            (state, text(vm, "lit-turf")),
            (vm.opacity_id, n(1.)),
            (vm.special_list_ids()[1], list(vm, vec![app])),
        ],
    );
    frame.set_cache(receiver);
    vm.assign_var(
        &mut frame,
        Var::Field(vm.appearance_id()),
        Val::object(source),
        0,
    )
    .unwrap();
    assert_eq!(light("rd_light_pending", &[]), n(1.));
    server.begin_map_tick(vm);
    crate::flush_map_mutations(&mut server, vm, &[]);
    server.finish_map_tick(vm);
    assert_eq!(light("rd_light_pending", &[]), n(0.));
    for c in &server.clients {
        let records = decoded_appearances(c);
        let i = records
            .iter()
            .position(|r| r.icon_state == "receiver-light")
            .unwrap();
        assert_eq!(records[i].vars.color[3], alpha as u8);
        let turf = records[i + 1..]
            .iter()
            .find(|r| r.icon_state == "lit-turf")
            .unwrap();
        assert_eq!(turf.underlays, [records[i].id]);
        assert_ne!(turf.word & 1, 0);
    }
    result.checkpoint("DM applied light", &mut server);
    result
}

#[test]
fn stacked_level_and_dm_lighting_streams_match_serial() {
    let mut reference: Option<Vec<Value>> = None;
    for workers in [None, Some(0), Some(1), Some(8)] {
        with_lighting_fixture(workers.unwrap_or(0), |vm, proto| {
            let capture = level_stream(vm, proto, workers.is_none());
            if let Some(prior) = &reference {
                verify(prior, &capture.0);
            } else {
                reference = Some(capture.0);
            }
        });
    }
}

#[test]
fn teleport_publishes_lazy_destination_on_the_first_grid() {
    for serial in [true, false] {
        with_lighting_fixture(1, |vm, proto| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            }).unwrap();
            server.capture_serial = serial;
            let mut scene = crate::net::wire::capture_world_for_tests();
            let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
            scene.resize_grid(w, h, d);
            scene.appids.reserve_boot(0..16);
            let view = scene.viewport();
            let (mut client, _peer) = loopback_client();
            let mob = vm.heap().alloc(3, &[]);
            client.self_mob = Some(mob);
            client.key = Some(8271);
            client.phase = Phase::Active;
            client.sent_refresh = true;
            client.send_full_cache(&scene, 6, 2, 1, view);
            client.out.clear();
            server.set_world(scene);
            server.clients.push(client);
            vm.world.journal_enabled.set(true);
            replace_stack_cell(vm, &mut server, proto, 1);
            crate::runtime::set_loc(&vm.standalone_frame(WORLD, 0), mob, Val::object(tile_id(7, 3, 1)));
            server.begin_map_tick(vm);
            server.apply_teleport_mutation(vm, mob);
            server.finish_map_tick(vm);
            let link = &server.clients[0];
            let appearances = decoded_appearances(link);
            let ore = appearances.iter().find(|record| record.icon_state == "ore")
                .expect("newly visible ore must be defined during the teleport");
            let world = server.world.as_ref().unwrap();
            assert_eq!(world.turf_appid(6, 2, 0), ore.id);
            let mut frames = FrameReader::new();
            frames.feed(&link.out.to_vec());
            let grids: Vec<_> = std::iter::from_fn(|| frames.next().unwrap())
                .filter(|frame| frame.typ == S2C_MAPGRID)
                .map(|frame| decrypt_body(&frame.payload, link.key.unwrap()).unwrap())
                .collect();
            assert_eq!(grids, [world.map_grid_body_with(6, 2, 0, view)]);
        });
    }
}

#[test]
fn returning_to_a_changed_floor_cannot_bind_a_recycled_object_look() {
    for serial in [true, false] {
        with_lighting_fixture(1, |vm, _| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            }).unwrap();
            server.capture_serial = serial;
            let mut scene = crate::net::wire::capture_world_for_tests();
            let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
            scene.resize_grid(w, h, d);
            scene.appids.reserve_boot(0..16);
            server.set_world(scene);
            let home = tile_id(1, 1, 1);
            let away = tile_id(1, 1, 2);
            let mob = vm.heap().alloc(3, &[]);
            let mut frame = vm.standalone_frame(WORLD, 0);
            crate::runtime::set_loc(&frame, mob, Val::object(home));
            frame.set_cache(Val::object(home));
            let state = vm.alloc_name("icon_state");
            vm.assign_var(&mut frame, Var::Field(state), text(vm, "darkfull"), 0).unwrap();
            server.apply_visual_mutation(vm, home);

            let (mut client, _peer) = loopback_client();
            client.conn_id = 51;
            client.key = Some(8271);
            client.phase = Phase::Active;
            client.sent_refresh = true;
            server.clients.push(client);
            let target = ViewTarget {
                mob, eye: mob, mob_mapped: crate::net::wire::mob_has_map_appearance(vm, mob),
                eye_perspective: false, pos: Some((0, 0, 0)), view: (3, 3), dir: 2,
            };
            assert!(server.resync_view(vm, 51, target));
            let original = decoded_appearances(&server.clients[0]).into_iter()
                .find(|record| record.icon_state == "darkfull").unwrap();
            crate::runtime::set_loc(&frame, mob, Val::object(away));
            server.apply_teleport_mutation(vm, mob);
            frame.set_cache(Val::object(home));
            vm.assign_var(&mut frame, Var::Field(vm.alloc_name("alpha")), Val::num(200.), 0).unwrap();
            server.apply_map_mutation(vm, &[], MapMutation::Visual(home));
            assert!(server.pending_tiles.any());
            server.clients[0].out.clear();

            crate::runtime::set_loc(&frame, mob, Val::object(home));
            server.begin_map_tick(vm);
            server.apply_teleport_mutation(vm, mob);
            assert!(server.resync_view(vm, 51, target));
            // A different visible atom can now receive the old floor's id.
            let object = vm.heap().alloc(3, &[(state, text(vm, "transparent"))]);
            crate::runtime::set_loc(&frame, object, Val::object(home));
            server.apply_map_mutation(vm, &[], MapMutation::Created(object));
            server.flush_object_deltas();
            server.finish_map_tick(vm);

            let link = &server.clients[0];
            let mut known = HashMap::from([(original.id, original.clone())]);
            let mut floor = None;
            let mut frames = FrameReader::new();
            frames.feed(&link.out.to_vec());
            while let Some(packet) = frames.next().unwrap() {
                let body = decrypt_body(&packet.payload, link.key.unwrap()).unwrap();
                match packet.typ {
                    S2C_APPEARANCE => {
                        let look = AppearanceRecord::decode(&body, wide_verb_ids()).unwrap();
                        known.insert(look.id, look);
                    }
                    S2C_MAPGRID => {
                        assert_eq!(&body[..6], &[0; 6]);
                        floor = Some(u32::from_le_bytes(body[6..10].try_into().unwrap()));
                    }
                    S2C_CELL_REFRESH if body[..6] == [1, 0, 0, 0, 0, 0] => {
                        floor = Some(u32::from_le_bytes(body[6..10].try_into().unwrap()));
                    }
                    _ => {}
                }
            }
            assert_eq!(known[&original.id].icon_state, "transparent", "old id must actually be reused");
            let held = &known[&floor.unwrap()];
            assert_eq!(held.icon_state, "darkfull", "returned cell retained a recycled appearance id");
            assert_eq!(held.vars.color[3], 200);
        });
    }
}

#[test]
fn shaft_publishes_the_remote_turf_before_the_holder_link() {
    use crate::net::vis::{self, VisItem, VIS_TURF};
    for serial in [true, false] {
        with_lighting_fixture(1, |vm, proto| {
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            }).unwrap();
            server.capture_serial = serial;
            let mut scene = crate::net::wire::capture_world_for_tests();
            let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
            scene.resize_grid(w, h, d);
            scene.appids.reserve_boot(0..16);
            let (mut client, _peer) = loopback_client();
            client.key = Some(8213);
            client.phase = Phase::Active;
            client.sent_refresh = true;
            client.send_full_cache(&scene, 6, 2, 1, scene.viewport());
            client.out.clear();
            server.set_world(scene);
            server.clients.push(client);
            vm.world.journal_enabled.set(true);
            replace_stack_cell(vm, &mut server, proto, 1);
            let lower_cell = 2 * u32::from(w) + 6;
            let upper = tile_id(7, 3, 2);
            server.vis.set(upper, Some(VisHolder {
                place: VisPlace::Turf(6, 2, 1),
                items: vec![VisEntry::Turf { cell: lower_cell, x: 6, y: 2, z: 0 }],
            }));
            server.begin_map_tick(vm);
            server.flush_vis_contents(vm);
            // Change the area's binding after the remote cell publishes it
            // for the first time. The preparing thread still has the old link.
            let world = server.world.as_ref().unwrap();
            let area = world.turf_area_index_at_cell(lower_cell as usize).unwrap();
            let area_appid = world.area_appids.get(area).unwrap();
            server.map_journal.area(&mut server.clients, &world.appearances, area, area_appid);
            server.finish_map_tick(vm);
            let link = &server.clients[0];
            let ore = decoded_appearances(link).into_iter().find(|r| r.icon_state == "ore")
                .expect("remote lower turf appearance");
            let mut frames = FrameReader::new();
            frames.feed(&link.out.to_vec());
            let mut lower_seen = false;
            let mut holder_seen = false;
            let mut area_seen = false;
            let remote_leaf = vis::VisRecord::Turf { x: 6, y: 2, z: 0, appid: ore.id, items: Vec::new() };
            let holder = vis::turf_record(6, 2, 1, server.world.as_ref().unwrap().turf_appid(6, 2, 1),
                vec![VisItem { kind: VIS_TURF, value: lower_cell }]);
            while let Some(frame) = frames.next().unwrap() {
                let body = decrypt_body(&frame.payload, link.key.unwrap()).unwrap();
                if frame.typ == S2C_CELL_REFRESH && body[..2] == 1u16.to_le_bytes() {
                    assert_eq!(&body[2..6], &lower_cell.to_le_bytes());
                    assert_eq!(&body[6..10], &ore.id.to_le_bytes());
                    lower_seen = true;
                } else if frame.typ == S2C_VIS_REFRESH {
                    assert!(lower_seen);
                    assert_eq!(body, vis::cell_refresh_bodies(&[remote_leaf.clone(), holder.clone()])[0]);
                    holder_seen = true;
                } else if frame.typ == S2C_CELL_REFRESH && body[..2] == 0u16.to_le_bytes() {
                    assert!(holder_seen);
                    assert_eq!(body, WireWorld::cell_refresh_bodies(&[], &[(area, area_appid)])[0]);
                    area_seen = true;
                }
            }
            assert!(holder_seen && area_seen);
            server.clients[0].out.clear();
            server.begin_map_tick(vm);
            server.flush_vis_contents(vm);
            server.finish_map_tick(vm);
            assert!(server.clients[0].out.is_empty(), "unchanged shaft resent records");
        });
    }
}

#[test]
fn anonymous_receiver_sends_dark_colored_and_transparent_underlays() {
    with_lighting_fixture(1, |vm, _| {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        }).unwrap();
        let mut scene = crate::net::wire::capture_world_for_tests();
        let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
        scene.resize_grid(w, h, d);
        scene.appids.reserve_boot(0..16);
        let (mut client, _peer) = loopback_client();
        client.key = Some(5271);
        client.phase = Phase::Active;
        client.sent_refresh = true;
        client.send_full_cache(&scene, 4, 4, 0, scene.viewport());
        client.out.clear();
        server.clients.push(client);
        server.set_world(scene);
        vm.world.journal_enabled.set(true);

        let turf = tile_id(3, 5, 1);
        let cell = 4 * u32::from(w) + 2;
        let mut known = HashMap::new();
        let mut states = Vec::new();
        crate::engine::lighting::test_receiver_looks(vm, turf, || {
            vm.advance_clock();
            server.begin_map_tick(vm);
            crate::flush_map_mutations(&mut server, vm, &[]);
            server.finish_map_tick(vm);
            let link = &mut server.clients[0];
            let mut input = FrameReader::new();
            input.feed(&link.out.to_vec());
            let mut target = None;
            while let Some(packet) = input.next().unwrap() {
                if !matches!(packet.typ, S2C_APPEARANCE | S2C_CELL_REFRESH) {
                    continue;
                }
                let body = decrypt_body(&packet.payload, link.key.unwrap()).unwrap();
                if packet.typ == S2C_APPEARANCE {
                    let look = AppearanceRecord::decode(&body, wide_verb_ids()).unwrap();
                    known.insert(look.id, look);
                } else if packet.typ == S2C_CELL_REFRESH && body[..2] == 1u16.to_le_bytes() {
                    assert_eq!(u32::from_le_bytes(body[2..6].try_into().unwrap()), cell);
                    target = Some(u32::from_le_bytes(body[6..10].try_into().unwrap()));
                }
            }
            link.out.clear();
            let parent = &known[&target.expect("targeted cell update")];
            assert_eq!(parent.underlays.len(), 1);
            let child = &known[&parent.underlays[0]];
            assert_eq!(child.vars.plane, -7);
            states.push((parent.vars.luminosity, child.icon_state.clone(), child.vars.color_matrix));
            assert!(vm.field_by_name(Val::object(turf), "lighting_object").is_none_or(|v| v.tag == 0));
        });
        let matrix = [
            0.25, 0.5, 0.75, 0.,
            0.25, 0.5, 0.75, 0.,
            0.25, 0.5, 0.75, 0.,
            0.25, 0.5, 0.75, 0.,
            0., 0., 0., 1.,
        ];
        assert_eq!(states, [
            (0, "lighting_dark".to_owned(), None),
            (1, String::new(), Some(matrix)),
            (1, "lighting_transparent".to_owned(), None),
            (0, "lighting_dark".to_owned(), None),
        ]);
    });
}

#[test]
fn headless_turf_edits_publish_latest_live_appearance_to_a_late_view() {
    with_lighting_fixture(0, |vm, _| {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
        }).unwrap();
        let mut scene = crate::net::wire::capture_world_for_tests();
        let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
        scene.resize_grid(w, h, d);
        scene.appids.reserve_boot(0..16);
        server.set_world(scene);
        vm.world.journal_enabled.set(true);
        let turf = tile_id(21, 8, 1);
        let other = tile_id(1, 1, 2);
        let mut f = vm.standalone_frame(WORLD, 0);
        let mut edit = |server: &mut Server, id, value| {
            f.set_cache(Val::object(id));
            vm.assign_var(&mut f, Var::Field(vm.alloc_name("icon_state")), text(vm, value), 0).unwrap();
            vm.world.note_mutation(MapMutation::Visual(id));
            crate::flush_map_mutations(server, vm, &[]);
        };
        edit(&mut server, turf, "first");
        edit(&mut server, other, "different-z");
        edit(&mut server, turf, "last");
        assert!(server.pending_tiles.any());
        let (mut client, _) = loopback_client();
        client.key = Some(2121);
        client.phase = Phase::Active;
        server.clients.push(client);
        let view = Viewport::from_view(3, 3);
        server.resolve_tiles(vm, (20, 7, 0), view, [0; 4]);
        assert!(server.pending_tiles.any());
        {
            let world = server.world.as_ref().unwrap();
            let client = &mut server.clients[0];
            client.send_full_cache(world, 20, 7, 0, view);
            let records = decoded_appearances(client);
            assert!(records.iter().any(|r| r.icon_state == "last"));
            assert!(records.iter().all(|r| r.icon_state != "first" && r.icon_state != "different-z"));
        }
        server.resolve_tiles(vm, (0, 0, 1), view, [0; 4]);
        assert!(!server.pending_tiles.any());
        let world = server.world.as_ref().unwrap();
        let app = world.turf_appid_at_cell(usize::from(w) * usize::from(h)).unwrap();
        let record = AppearanceRecord::decode(world.appearance_body(app).unwrap(), wide_verb_ids()).unwrap();
        assert_eq!(record.icon_state, "different-z");
    });
}

#[test]
fn late_clients_receive_current_anonymous_receiver_in_their_first_grid() {
    with_lighting_fixture(1, |vm, _| {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        }).unwrap();
        let mut scene = crate::net::wire::capture_world_for_tests();
        let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
        scene.resize_grid(w, h, d);
        scene.appids.reserve_boot(0..16);
        server.set_world(scene);
        vm.world.journal_enabled.set(true);

        let turf = Val::object(tile_id(1, 1, 1));
        let light = |name, args: &[Val]| test_light_call(vm, name, args).unwrap();
        let n = Val::num;
        for field in ["lighting_object", "affected_turf", "current_underlay", "underlays"] {
            text(vm, field);
        }
        let class = |path: &str| vm.class_paths.iter().position(|p| p == path).unwrap() as u32;
        let mask = vm.heap().alloc(class("/mutable_appearance"), &[(text(vm, "plane").data, n(-7.))]);
        let plan = light("rd_light_receiver_plan", &[
            n(1.), n(1.), n(1.), n(1.), n(1.),
            Val { tag: 0x20, data: class("/datum/lighting_object") }, Val::object(mask),
        ]);
        assert_eq!(vm.lists().index_get(plan.data, text(vm, "accepted")), n(1.));

        for colored in [false, true] {
            if colored {
                light("rd_light_set", &[turf, n(5.), n(4.), text(vm, "#ff0000")]);
                vm.advance_tick();
                let drained = light("rd_light_drain", &[n(16.), n(1.)]);
                let rows = vm.lists().items(drained.data);
                assert_eq!(rows.len(), 1);
                assert_eq!(vm.lists().items(rows[0].data), [turf, Val::null()]);
            }
            crate::flush_map_mutations(&mut server, vm, &[]);
            assert!(server.pending_tiles.any());
            let (mut client, _peer) = loopback_client();
            client.conn_id = 51;
            client.key = Some(5271);
            client.phase = Phase::Active;
            client.sent_refresh = true;
            server.clients.push(client);
            assert!(server.resync_view(vm, 51, ViewTarget {
                mob: 800, eye: 800, mob_mapped: true, eye_perspective: false,
                pos: Some((0, 0, 0)), view: (3, 3), dir: 2,
            }));

            // This brand-new link has no cached appearance IDs. Its first cell
            // is our receiver, so the first map-grid literal must name its turf.
            let client = server.clients.pop().unwrap();
            let mut frames = FrameReader::new();
            frames.feed(&client.out.to_vec());
            let mut known = HashMap::new();
            let mut saw_grid = false;
            while let Some(frame) = frames.next().unwrap() {
                let body = decrypt_body(&frame.payload, client.key.unwrap()).unwrap();
                match frame.typ {
                    S2C_APPEARANCE => {
                        let record = AppearanceRecord::decode(&body, wide_verb_ids()).unwrap();
                        known.insert(record.id, record);
                    }
                    S2C_MAPGRID => {
                        assert_eq!(&body[..6], &[0; 6]);
                        let id = u32::from_le_bytes(body[6..10].try_into().unwrap());
                        let parent = &known[&id];
                        assert_eq!(parent.vars.luminosity, i8::from(colored));
                        assert_eq!(parent.underlays.len(), 1);
                        let mask = &known[&parent.underlays[0]];
                        assert_eq!(mask.vars.plane, -7);
                        if colored {
                            assert!(mask.icon_state.is_empty());
                            let matrix = mask.vars.color_matrix.unwrap();
                            assert_eq!(matrix, [
                                1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0.,
                                1., 0., 0., 0., 0., 0., 0., 1.,
                            ]);
                        } else {
                            assert_eq!(mask.icon_state, "lighting_dark");
                            assert!(mask.vars.color_matrix.is_none());
                        }
                        saw_grid = true;
                    }
                    _ => {}
                }
            }
            assert!(saw_grid);
            assert_eq!(light("rd_light_dm_holder", &[turf]), Val::null());
        }
    });
}

#[test]
fn certified_plane_offset_class_matches_dm_twin_on_wire_at_all_three_depths() {
    use crate::engine::{
        bridge as api,
        level::{LevelData, bands},
        tiles::TileMap,
    };
    use crate::runtime::{
        TestClassDefault, byondapi::ApiCall, with_custom_classes_and_procs_vm,
    };

    let gas = "o2=21;n2=79;TEMP=293.15";
    with_custom_classes_and_procs_vm(
        &[
            ("/turf/open", "/turf"),
            ("/turf/open/sand", "/turf/open"),
            ("/datum/gas_mixture", "/datum"),
            ("/datum/gas_mixture/immutable", "/datum/gas_mixture"),
            (
                "/datum/gas_mixture/immutable/planetary",
                "/datum/gas_mixture/immutable",
            ),
            (
                "/datum/gas_mixture/immutable/planetary/shared_turf",
                "/datum/gas_mixture/immutable/planetary",
            ),
        ],
        &[
            ("/turf/open/sand", "name", TestClassDefault::Text("sand")),
            ("/turf/open/sand", "plane", TestClassDefault::Num(-6.0)),
            ("/turf/open/sand", "layer", TestClassDefault::Num(2.0)),
            ("/turf/open/sand", "icon_state", TestClassDefault::Text("sand")),
            ("/turf/open/sand", "initial_gas_mix", TestClassDefault::Text(gas)),
            ("/turf/open/sand", "planetary_atmos", TestClassDefault::Num(1.0)),
            ("/turf/open/sand", "can_atmos_pass", TestClassDefault::Num(1.0)),
            ("/turf/open/sand", "flags_1", TestClassDefault::Num(0.0)),
            ("/turf/open/sand", "luminosity", TestClassDefault::Num(1.0)),
            (
                "/turf/open/sand",
                "baseturfs",
                TestClassDefault::ClassPath(0x0a, "/turf/open/sand"),
            ),
        ],
        &[
            ("/turf", "Initialize"),
            ("/turf/open", "can_atmos_pass"),
        ],
        |vm| {
            let sand_path = vm.text_to_path("/turf/open/sand");
            let sand = sand_path.data;
            let base_area = vm.heap().alloc(vm.world.default_area, &[]);
            let ssmapping = vm.heap().alloc(0, &[]);
            let glob = vm.heap().alloc(0, &[]);
            let ssair = vm.heap().alloc(0, &[]);
            let shared_air = vm.heap().alloc(
                vm.text_to_path("/datum/gas_mixture/immutable/planetary/shared_turf").data,
                &[],
            );
            let planet_air = vm.heap().alloc(
                vm.text_to_path("/datum/gas_mixture/immutable/planetary").data,
                &[],
            );
            let gas_val = text(vm, gas);
            let shared_map = vm.lists().create(vec![], false);
            vm.lists().set(shared_map, gas_val, Val::object(shared_air));
            let planetary_map = vm.lists().create(vec![], false);
            vm.lists().set(planetary_map, gas_val, Val::object(planet_air));
            vm.heap().set(
                glob,
                vm.alloc_name("planetary_shared_turf_air"),
                Val { tag: 0x28, data: shared_map },
            );
            vm.heap().set(
                ssair,
                vm.alloc_name("planetary"),
                Val { tag: 0x28, data: planetary_map },
            );

            // Stack z=3 (offset 0), z=2 (offset 1), z=1 (offset 2); z=4 is a flat probe pad.
            let stack_list = list(vm, vec![Val::num(3.), Val::num(2.), Val::num(1.)]);
            let z_to_stack = list(vm, vec![stack_list, stack_list, stack_list, Val::null()]);
            let z_to_offset = list(vm, vec![Val::num(2.), Val::num(1.), Val::num(0.), Val::num(0.)]);
            let blacklist = Val { tag: 0x28, data: vm.lists().create(vec![], false) };
            vm.heap().set(ssmapping, vm.alloc_name("max_plane_offset"), Val::num(2.));
            vm.heap().set(ssmapping, vm.alloc_name("z_level_to_stack"), z_to_stack);
            vm.heap().set(ssmapping, vm.alloc_name("z_level_to_plane_offset"), z_to_offset);
            vm.heap().set(ssmapping, vm.alloc_name("plane_offset_blacklist"), blacklist);

            let (w, h, d) = (10u16, 10u16, 4u16);
            {
                let world = std::rc::Rc::get_mut(&mut vm.world).unwrap();
                let tiles = std::rc::Rc::new(TileMap::new(
                    vm.type_field,
                    vm.density_id,
                    vm.opacity_id,
                    vec![],
                    world.ref_counts.clone(),
                    world.next_object_creation.clone(),
                ));
                tiles.resize_xy(w, h);
                tiles.grow_z(
                    d,
                    Proto {
                        class: world.default_turf,
                        area: base_area,
                    },
                );
                world.tiles = Some(tiles.clone());
                world.bindings = tiles.bindings.clone();
                let grid = world.grid.get_mut();
                grid.dimensions = (i32::from(w), i32::from(h), i32::from(d));
                grid.positions.tiles = Some(tiles.clone());
                grid.turfs.clear();
                world.contents.get_mut().tiles = Some(tiles);
            }
            for (name, id) in [("SSmapping", ssmapping), ("GLOB", glob), ("SSair", ssair)] {
                let name_id = vm.alloc_name(name);
                let world = std::rc::Rc::get_mut(&mut vm.world).unwrap();
                let slot = {
                    let mut globals = world.globals.borrow_mut();
                    let slot = globals.len();
                    globals.push(Val::object(id));
                    slot
                };
                world.global_vars.entries.push((name_id, slot, 0));
                world.global_vars.entries.sort_by_key(|e| e.0);
            }

            let _binding = vm.exec.bind_world(&vm.world);
            let frame = vm.standalone_frame(WORLD, 0);
            let call = |name: &str, args: &[Val]| {
                match api::try_call(
                    vm,
                    &frame,
                    0,
                    text(vm, "rustdream"),
                    text(vm, &format!("byond:{name}")),
                    args,
                )
                .unwrap()
                {
                    Ok(ApiCall::Value(v)) => Ok(v),
                    Ok(_) => panic!("unexpected parked call {name}"),
                    Err(e) => Err(e),
                }
            };
            let assoc = |pairs: &[(&str, Val)]| {
                let id = vm.lists().create(vec![], false);
                for &(k, v) in pairs {
                    vm.lists().set(id, text(vm, k), v);
                }
                Val { tag: 0x28, data: id }
            };

            // 1. Run genuine rd_probe_begin / rd_probe_end with max_plane_offset == 2 on flat z=4.
            let turf_init = vm.proc_paths.iter().position(|p| p == "/turf/Initialize").unwrap();
            let tiles = vm.world.tiles.as_ref().unwrap();
            let plane_field = vm.alloc_name("plane");
            let flags_field = vm.alloc_name("flags_1");
            let base_field = vm.alloc_name("baseturfs");
            let air_field = vm.alloc_name("air");
            let patmos_field = vm.alloc_name("planetary_atmos");
            let lum_field = vm.alloc_name("luminosity");
            let mut plane_samples = Vec::new();
            let mut last_self = Val::null();
            for x in [2u16, 3u16] {
                let probe_tile = tile_id(x, 2, 4);
                tiles.replace_rect(
                    Rect { z: 4, x, y: 2, w: 1, h: 1 },
                    Proto { class: sand, area: base_area },
                    None,
                );
                let tok = call("rd_probe_begin", &[Val::object(probe_tile)]).unwrap();
                vm.exec.set_test_proc(turf_init);
                vm.heap().set(probe_tile, flags_field, Val::num(32.));
                vm.heap().set(probe_tile, base_field, sand_path);
                vm.heap().set(probe_tile, air_field, Val::object(shared_air));
                vm.heap().set(probe_tile, patmos_field, Val::num(1.));
                vm.heap().set(probe_tile, plane_field, Val::num(-6.));
                let rep = call("rd_probe_end", &[tok]).unwrap();
                last_self = vm.lists().get(rep.data, text(vm, "self")).unwrap();
                let pw = vm.lists().get(rep.data, text(vm, "plane_write")).unwrap();
                plane_samples.push(pw);
            }

            // 2. Certify using that real probe report, then define the v3 base image.
            let probe = assoc(&[
                ("type", text(vm, "/turf/open/sand")),
                ("requested", Val::num(2.)),
                ("completed", Val::num(2.)),
                ("row", last_self),
                ("observed", list(vm, vec![])),
                ("reasons", list(vm, vec![])),
                ("other", list(vm, vec![])),
                ("verdict", text(vm, "image")),
                ("plane_samples", list(vm, plane_samples)),
            ]);
            let claim = assoc(&[("evidence", text(vm, "probe")), ("probe", probe)]);
            assert_eq!(call("rd_class_certify", &[sand_path, claim]).unwrap(), Val::num(1.));

            let image_row = assoc(&[
                ("flags_1", Val::num(32.)),
                ("baseturfs", sand_path),
                ("name", text(vm, "sand")),
                ("initial_gas_mix", gas_val),
                ("air", Val::object(shared_air)),
                ("icon_state", text(vm, "sand")),
                ("version", Val::num(3.)),
            ]);
            let base_image = call("rd_image_define", &[sand_path, image_row]).unwrap().as_f32() as u16;
            assert!(base_image >= 1);

            // 3. Build three depth areas:
            //    z=3 (offset 0): surface with area-carried lighting
            //    z=2 (offset 1): multi-offset base-lit area (turf receives lighting_effects[2] at plane -90)
            //    z=1 (offset 2): single-depth area-owned wash at plane -190 (no turf overlay, luminosity = 1)
            let state_field = vm.alloc_name("icon_state");
            let make_wash = |plane: f32| {
                let obj = vm.heap().alloc(
                    vm.text_to_path("/mutable_appearance").data,
                    &[(state_field, text(vm, "white")), (plane_field, Val::num(plane))],
                );
                vm.read_appearance(&frame, Val::object(obj))
            };
            let wash0 = make_wash(10.);
            let wash1 = make_wash(-90.);
            let wash2 = make_wash(-190.);

            let area_d1 = vm.heap().alloc(vm.world.default_area, &[]);
            vm.heap().set(area_d1, vm.alloc_name("area_has_base_lighting"), Val::num(1.));
            vm.heap().set(area_d1, vm.alloc_name("base_lighting_plane_offset"), Val::num(0.));
            vm.heap().set(area_d1, vm.alloc_name("lighting_effects"), list(vm, vec![wash0]));

            let area_d2 = vm.heap().alloc(vm.world.default_area, &[]);
            vm.heap().set(area_d2, vm.alloc_name("area_has_base_lighting"), Val::num(1.));
            vm.heap().set(area_d2, vm.alloc_name("base_lighting_plane_offset"), Val::num(0.));
            vm.heap().set(area_d2, vm.alloc_name("lighting_effects"), list(vm, vec![wash0, wash1, wash2]));

            let area_d3 = vm.heap().alloc(vm.world.default_area, &[]);
            vm.heap().set(area_d3, vm.alloc_name("area_has_base_lighting"), Val::num(1.));
            vm.heap().set(area_d3, vm.alloc_name("base_lighting_plane_offset"), Val::num(2.));
            vm.heap().set(area_d3, vm.alloc_name("lighting_effects"), list(vm, vec![wash2]));

            // 4. Commit native certified image at (2, 2, z) and place DM twin at (6, 2, z) on all 3 depths.
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            })
            .unwrap();
            let mut scene = crate::net::wire::capture_world_for_tests();
            scene.resize_grid(w, h, d);
            scene.appids.reserve_boot(0..16);
            server.set_world(scene);
            vm.world.journal_enabled.set(true);

            let overlays_field = vm.special_list_ids()[0];
            let depths = [
                (3u16, 0u16, area_d1, None),
                (2u16, 1u16, area_d2, Some(wash1)),
                (1u16, 2u16, area_d3, None),
            ];
            for (z, offset, area_id, expected_overlay) in depths {
                let rect = Rect { z, x: 2, y: 2, w: 1, h: 1 };
                let look = LookKey {
                    class: sand,
                    image: base_image,
                    junction: 0,
                    variant: 0,
                };
                let data = LevelData {
                    width: 1,
                    height: 1,
                    classes: vec![sand],
                    area_keys: vec![0],
                    looks: vec![look],
                    cells: vec![Cell {
                        class: 0,
                        area: 0,
                        look: 0,
                        image: base_image,
                        flags: 0,
                    }],
                    columns: vec![],
                };
                let fixture = bands::Fixture::prepare(data).unwrap();
                let install = fixture.resolve(vm, rect, &[(0, area_id)]).unwrap();
                let mut op = bands::Operation::commit(vm, rect, install, None).unwrap();
                op.advance(vm, 1).unwrap();
                assert!(
                    op.install.as_ref().unwrap().stats.eager.is_empty(),
                    "depth z={z} offset={offset} fell back to eager init"
                );

                // Place DM-initialized twin at (6, 2, z) in the same area.
                let twin = tile_id(6, 2, z);
                tiles.replace_rect(
                    Rect { z, x: 6, y: 2, w: 1, h: 1 },
                    Proto { class: sand, area: area_id },
                    None,
                );
                let expected_plane = -6. - 100. * f32::from(offset);
                vm.heap().set(twin, flags_field, Val::num(32.));
                vm.heap().set(twin, base_field, sand_path);
                vm.heap().set(twin, air_field, Val::object(shared_air));
                vm.heap().set(twin, patmos_field, Val::num(1.));
                vm.heap().set(twin, plane_field, Val::num(expected_plane));
                vm.heap().set(twin, lum_field, Val::num(1.));
                if let Some(overlay) = expected_overlay {
                    vm.heap().set(twin, overlays_field, list(vm, vec![overlay]));
                }
                vm.world.note_mutation(MapMutation::Visual(twin));
            }

            server.begin_map_tick(vm);
            crate::flush_map_mutations(&mut server, vm, &[]);
            server.finish_map_tick(vm);

            // 5. Verify VM vars and decoded S2C_APPEARANCE wire records match on all 3 depths.
            let view = Viewport::from_view(7, 7);
            for (z, offset, _, expected_overlay) in depths {
                let expected_plane = -6 - 100 * (offset as i16);
                let native_id = tile_id(2, 2, z);
                let twin_id = tile_id(6, 2, z);
                assert_eq!(
                    vm.field_by_name(Val::object(native_id), "plane"),
                    Some(Val::num(f32::from(expected_plane)))
                );
                assert_eq!(
                    vm.field_by_name(Val::object(twin_id), "plane"),
                    Some(Val::num(f32::from(expected_plane)))
                );
                assert_eq!(vm.field_by_name(Val::object(native_id), "layer"), Some(Val::num(2.0)));
                assert_eq!(vm.field_by_name(Val::object(twin_id), "layer"), Some(Val::num(2.0)));

                let z0 = z - 1;
                server.resolve_tiles(vm, (3, 1, z0), view, [0; 4]);
                let (mut client, _peer) = loopback_client();
                client.key = Some(6100 + u32::from(z));
                client.phase = Phase::Active;
                client.sent_refresh = true;
                let world = server.world.as_ref().unwrap();
                client.send_full_cache(world, 3, 1, z0, view);
                let known: HashMap<u32, AppearanceRecord> = decoded_appearances(&client)
                    .into_iter()
                    .map(|r| (r.id, r))
                    .collect();
                let native_appid = world.turf_appid(1, 1, z0);
                let twin_appid = world.turf_appid(5, 1, z0);
                let native_rec = &known[&native_appid];
                let twin_rec = &known[&twin_appid];
                assert_eq!(native_rec.vars.plane, expected_plane);
                assert_eq!(twin_rec.vars.plane, expected_plane);
                assert_eq!(native_rec.layer, 2.0);
                assert_eq!(twin_rec.layer, 2.0);
                assert_eq!(native_rec.icon_state, "sand");
                assert_eq!(twin_rec.icon_state, "sand");
                assert_eq!(native_rec.vars.luminosity, 1);
                assert_eq!(twin_rec.vars.luminosity, 1);
                assert_eq!(native_rec.name, twin_rec.name);
                assert_eq!(native_rec.vars, twin_rec.vars);
                assert_eq!(native_rec.word, twin_rec.word);
                assert_eq!(native_rec.overlays.len(), twin_rec.overlays.len());
                if expected_overlay.is_some() {
                    assert_eq!(native_rec.overlays.len(), 1);
                    let native_ov = &known[&native_rec.overlays[0]];
                    let twin_ov = &known[&twin_rec.overlays[0]];
                    assert_eq!(native_ov.vars.plane, -90);
                    assert_eq!(twin_ov.vars.plane, -90);
                    assert_eq!(native_ov.icon_state, "white");
                    assert_eq!(twin_ov.icon_state, "white");
                } else {
                    assert!(native_rec.overlays.is_empty());
                }
            }
        },
    );
}

#[test]
fn unviewed_z_movables_defer_until_viewed_or_shaft_visible() {
    with_lighting_fixture(1, |vm, _| {
        let mut server = Server::bind(ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        }).unwrap();
        let (w, h, d) = vm.world.tiles.as_ref().unwrap().dims();
        let mut scene = crate::net::wire::capture_world_for_tests();
        scene.resize_grid(w, h, d);
        scene.objects = Default::default();
        scene.player.object_id = u32::MAX;
        scene.appids.reserve_boot(0..16);
        server.set_world(scene);

        let state = vm.alloc_name("icon_state");
        let mut frame = vm.standalone_frame(WORLD, 0);
        let t0 = tile_id(3, 3, 1);
        let t1 = tile_id(4, 3, 1);
        let keep = vm.heap().alloc(3, &[(state, text(vm, "before"))]);
        let gone = vm.heap().alloc(3, &[(state, text(vm, "gone"))]);
        crate::runtime::set_loc(&frame, keep, Val::object(t0));
        crate::runtime::set_loc(&frame, gone, Val::object(t0));
        server.apply_map_mutation(vm, &[], MapMutation::Created(keep));
        server.apply_map_mutation(vm, &[], MapMutation::Created(gone));
        assert!(server.world.as_ref().unwrap().objects.get(keep).is_none());
        assert!(server.world.as_ref().unwrap().objects.get(gone).is_none());
        assert!(server.pending_objects.contains(keep));
        assert!(server.pending_objects.contains(gone));

        // Mutate look and move while unviewed; delete the other before any client connects.
        frame.set_cache(Val::object(keep));
        vm.assign_var(&mut frame, Var::Field(state), text(vm, "after"), 0).unwrap();
        server.apply_map_mutation(vm, &[], MapMutation::Visual(keep));
        crate::runtime::set_loc(&frame, keep, Val::object(t1));
        server.apply_map_mutation(vm, &[], MapMutation::Moved { id: keep, from: Some(t0), to: Some(t1) });
        server.apply_map_mutation(vm, &[], MapMutation::Deleted(gone));
        assert!(server.world.as_ref().unwrap().objects.get(keep).is_none());
        assert!(!server.pending_objects.contains(gone));

        // A client on z=1 looking down a shaft onto z=0 resolves z=0 movables.
        let lower_cell = 2 * u32::from(w) + 3;
        let upper = tile_id(4, 3, 2);
        let (mut client, _peer) = loopback_client();
        client.conn_id = 77;
        client.key = Some(9111);
        client.phase = Phase::Active;
        client.sent_refresh = true;
        client.player_z = 1;
        client.send_full_cache(server.world.as_ref().unwrap(), 3, 2, 1, Viewport::from_view(5, 5));
        client.out.clear();
        server.clients.push(client);
        server.vis_scanned = true;
        server.vis.set(upper, Some(VisHolder {
            place: VisPlace::Turf(3, 2, 1),
            items: vec![VisEntry::Turf { cell: lower_cell, x: 3, y: 2, z: 0 }],
        }));
        server.flush_vis_contents(vm);
        let world = server.world.as_ref().unwrap();
        let placed = world.objects.get(keep).expect("deferred movable resolved via shaft");
        assert_eq!((placed.x, placed.y, placed.z), (3, 2, 0));
        assert!(world.objects.get(gone).is_none());
        assert!(!server.pending_objects.contains(keep));
    });
}

#[test]
fn bulk_declared_openings_send_identical_client_appearances_to_batched_path() {
    use crate::engine::{
        bridge as api,
        jobs::JobSystem,
        level::vertical::Vertical,
        tiles::TileMap,
    };
    use crate::runtime::{
        TestClassDefault, byondapi::ApiCall, with_custom_classes_and_procs_vm,
    };
    use std::rc::Rc;

    #[derive(Debug, PartialEq)]
    struct WireSummary {
        dark_turf_icon_state: String,
        dark_overlays: Vec<String>,
        dark_underlays: Vec<(String, [u8; 4], Option<[f32; 20]>)>,
        dark_lum: i8,
        lit_turf_icon_state: String,
        lit_overlays: Vec<String>,
        lit_underlays: Vec<(String, [u8; 4], Option<[f32; 20]>)>,
        lit_lum: i8,
    }

    let run_wire = |use_bulk: bool| -> WireSummary {
        let mut out = None;
        with_custom_classes_and_procs_vm(
            &[
                ("/turf/open", "/turf"),
                ("/turf/open/reef_floor", "/turf/open"),
                ("/turf/open/openspace", "/turf/open"),
                ("/turf/open/openspace/tidal_water", "/turf/open/openspace"),
                ("/area/test_lit", "/area"),
                ("/datum/gas_mixture", "/datum"),
                ("/datum/gas_mixture/immutable", "/datum/gas_mixture"),
                ("/datum/gas_mixture/immutable/planetary", "/datum/gas_mixture/immutable"),
                ("/datum/gas_mixture/immutable/planetary/shared_turf", "/datum/gas_mixture/immutable/planetary"),
                ("/datum/controller", "/datum"),
            ],
            &[
                ("/turf/open/reef_floor", "flags_1", TestClassDefault::Num(32.)),
                ("/turf/open/reef_floor", "luminosity", TestClassDefault::Num(1.)),
                ("/turf/open/openspace/tidal_water", "flags_1", TestClassDefault::Num(32.)),
                ("/turf/open/openspace/tidal_water", "luminosity", TestClassDefault::Num(1.)),
                ("/area/test_lit", "static_lighting", TestClassDefault::Num(1.)),
                ("/area/test_lit", "area_has_base_lighting", TestClassDefault::Num(1.)),
            ],
            &[
                ("/turf", "proc/rd_wants_light_receiver"),
                ("/turf", "proc/skips_lighting_object"),
                ("/turf", "proc/rd_dirty_overlay_cell"),
            ],
            |vm| {
                vm.engine.jobs = JobSystem::new(0);
                for name in [
                    "lighting_object",
                    "affected_turf",
                    "current_underlay",
                    "underlays",
                    "overlays",
                    "luminosity",
                    "dynamic_lumcount",
                    "flags_1",
                    "invisibility",
                    "space_lit",
                    "rd_explicit_light_links",
                    "turf_flags",
                    "_status_traits",
                    "light_range",
                    "static_lighting",
                    "ambient_lighting",
                    "base_lighting_alpha",
                    "area_has_base_lighting",
                    "icon_state",
                    "plane",
                    "color",
                ] {
                    vm.alloc_name(name);
                }
                let class_id = |vm: &Vm, path: &str| {
                    vm.class_paths.iter().position(|p| p == path).unwrap() as u32
                };
                let reef = class_id(vm, "/turf/open/reef_floor");
                let water = class_id(vm, "/turf/open/openspace/tidal_water");
                let area_cls = class_id(vm, "/area/test_lit");
                let area = vm.heap().alloc(area_cls, &[]);
                let gas_val = text(vm, "o2=21;n2=79;TEMP=293.15");
                let shared_air = vm.heap().alloc(class_id(vm, "/datum/gas_mixture/immutable/planetary/shared_turf"), &[]);
                let planet_air = vm.heap().alloc(class_id(vm, "/datum/gas_mixture/immutable/planetary"), &[]);
                let ctrl_cls = class_id(vm, "/datum/controller");
                let glob = vm.heap().alloc(ctrl_cls, &[]);
                let ssair = vm.heap().alloc(ctrl_cls, &[]);
                let shared_map = vm.lists().create(vec![], false);
                vm.lists().set(shared_map, gas_val, Val::object(shared_air));
                let planetary_map = vm.lists().create(vec![], false);
                vm.lists().set(planetary_map, gas_val, Val::object(planet_air));
                vm.heap().set(glob, vm.alloc_name("planetary_shared_turf_air"), Val { tag: 0x28, data: shared_map });
                vm.heap().set(ssair, vm.alloc_name("planetary"), Val { tag: 0x28, data: planetary_map });
                let proto = Proto {
                    class: vm.world.default_turf,
                    area,
                };
                {
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let tiles = Rc::new(TileMap::new(
                        vm.type_field,
                        vm.density_id,
                        vm.opacity_id,
                        vec![],
                        world.ref_counts.clone(),
                        world.next_object_creation.clone(),
                    ));
                    tiles.resize_xy(5, 5);
                    tiles.grow_z(2, proto);
                    world.tiles = Some(tiles.clone());
                    world.bindings = tiles.bindings.clone();
                    let grid = world.grid.get_mut();
                    grid.dimensions = (5, 5, 2);
                    grid.positions.tiles = Some(tiles.clone());
                    grid.turfs.clear();
                    world.contents.get_mut().tiles = Some(tiles);
                }
                for (name, id) in [("GLOB", glob), ("SSair", ssair)] {
                    let name_id = vm.alloc_name(name);
                    let world = Rc::get_mut(&mut vm.world).unwrap();
                    let slot = {
                        let mut globals = world.globals.borrow_mut();
                        let slot = globals.len();
                        globals.push(Val::object(id));
                        slot
                    };
                    world.global_vars.entries.push((name_id, slot, 0));
                    world.global_vars.entries.sort_by_key(|e| e.0);
                }
                let _binding = vm.exec.bind_world(&vm.world);
                let frame = vm.standalone_frame(WORLD, 0);
                let tiles = vm.world.tiles.as_ref().unwrap();
                tiles.vertical.register(reef, Vertical::Solid).unwrap();
                tiles.vertical.register(water, Vertical::Open).unwrap();
                tiles.see_through.register(water, true);

                let call = |name: &str, args: &[Val]| {
                    match api::try_call(vm, &frame, 0, text(vm, "rustdream"), text(vm, &format!("byond:{name}")), args)
                        .unwrap()
                        .unwrap()
                    {
                        ApiCall::Value(v) => v,
                        _ => panic!("parked {name}"),
                    }
                };
                let make_assoc = |pairs: &[(&str, Val)]| -> Val {
                    let id = vm.lists().create(vec![], false);
                    for &(k, v) in pairs {
                        vm.lists().set(id, text(vm, k), v);
                    }
                    Val { tag: 0x28, data: id }
                };
                for (cid, state) in [(reef, "reef"), (water, "water_base")] {
                    let claim = make_assoc(&[
                        ("evidence", text(vm, "reviewed")),
                        ("icon_states", list(vm, vec![text(vm, state)])),
                    ]);
                    assert_eq!(call("rd_class_certify", &[Val { tag: 0x0a, data: cid }, claim]), Val::num(1.));
                }

                let flags_1 = vm.alloc_name("flags_1");
                let lum_f = vm.alloc_name("luminosity");
                let state_f = vm.alloc_name("icon_state");
                let gas_f = vm.alloc_name("initial_gas_mix");
                let air_f = vm.alloc_name("air");
                let reg_img = |cid: u32, mut vals: Vec<(u32, Val)>| -> u16 {
                    vals.push((gas_f, gas_val));
                    vals.push((air_f, Val::object(shared_air)));
                    vals.sort_by_key(|p| p.0);
                    tiles.register_image(cid, vals, HashMap::new(), 3).unwrap()
                };
                let img_reef = reg_img(
                    reef,
                    vec![(flags_1, Val::num(32.)), (lum_f, Val::num(1.)), (state_f, text(vm, "reef"))],
                );
                let ov_cls = class_id(vm, "/mutable_appearance");
                let ov = vm.heap().alloc(ov_cls, &[(state_f, text(vm, "water_tint"))]);
                let ov_app = vm.read_appearance(&frame, Val::object(ov));
                let img_water = reg_img(
                    water,
                    vec![
                        (flags_1, Val::num(32.)),
                        (lum_f, Val::num(1.)),
                        (state_f, text(vm, "water_base")),
                        (vm.special_list_ids()[0], list(vm, vec![ov_app])),
                    ],
                );

                let make_level = |cid: u32, img: u16, base: &str| -> Val {
                    let turfs = list(vm, vec![Val { tag: 0x0a, data: cid }; 25]);
                    let spec = make_assoc(&[
                        ("dense", Val::num(0.)),
                        ("opaque", Val::num(0.)),
                        ("gas", gas_val),
                        ("image", Val::num(f32::from(img))),
                        ("base_icon_state", text(vm, base)),
                    ]);
                    let classes = vm.lists().create(vec![], false);
                    vm.lists().set(classes, Val { tag: 0x0a, data: cid }, spec);
                    make_assoc(&[
                        ("turfs", turfs),
                        ("classes", Val { tag: 0x28, data: classes }),
                        ("default_area", Val { tag: 0x0b, data: area_cls }),
                    ])
                };
                let req = make_assoc(&[
                    ("width", Val::num(5.)),
                    ("height", Val::num(5.)),
                    ("band", Val::num(0.)),
                    ("seed", Val::num(7.)),
                    ("deadline", Val::null()),
                    ("levels", list(vm, vec![make_level(water, img_water, "water_base"), make_level(reef, img_reef, "reef")])),
                ]);
                let job = call("rd_planet_table_submit", &[req]);
                assert!(
                    job.tag == 0x2a && job.as_f32() > 0.,
                    "table submit failed: {:?} ({})",
                    job,
                    if job.tag == 6 { vm.string_of(job.data) } else { String::new() }
                );
                vm.engine.jobs.pump(vm);
                assert_eq!(call("rd_job_wait", &[job]), Val::num(2.));

                let mut server = Server::bind(ServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    ..Default::default()
                })
                .unwrap();
                let mut scene = crate::net::wire::capture_world_for_tests();
                scene.resize_grid(5, 5, 2);
                scene.appids.reserve_boot(0..16);
                server.set_world(scene);
                vm.world.journal_enabled.set(true);

                let areas_list = list(vm, vec![Val::object(area)]);
                for (depth, z) in [(2., 1.), (1., 2.)] {
                    let h = call("rd_level_commit_begin", &[job, Val::num(depth), Val::num(z), Val::num(1.), Val::num(1.), areas_list]);
                    loop {
                        let s = call("rd_level_band", &[h, Val::num(5.), Val::num(2000.), Val::num(1.)]);
                        if vm.lists().get(s.data, text(vm, "done")).is_some_and(|v| v.truthy()) {
                            break;
                        }
                    }
                    let _ = call("rd_level_finish", &[h]);
                }
                call("rd_light_stack", &[1., 1., 0., 2.].map(Val::num));
                call("rd_light_stack", &[2., 1., 1., 0.].map(Val::num));

                let holder_cls = class_id(vm, "/datum/lighting_object");
                let holder = Val { tag: 0x20, data: holder_cls };
                let mask = Val::object(vm.heap().alloc(ov_cls, &[(vm.alloc_name("plane"), Val::num(-102.))]));
                let areas_map_id = vm.lists().create(vec![], false);
                vm.lists().set(areas_map_id, Val::object(area), Val::num(1.));
                let areas_map = Val { tag: 0x28, data: areas_map_id };

                for (depth, z) in [(2., 1i32), (1., 2)] {
                    if use_bulk {
                        let step = call(
                            "rd_light_install_level",
                            &[
                                job,
                                Val::num(depth),
                                Val::num(z as f32),
                                Val::num(1.),
                                Val::num(1.),
                                Val::num(5.),
                                Val::num(5.),
                                holder,
                                mask,
                                areas_map,
                                Val::num(3.),
                                Val::num(0.),
                                Val::num(1.),
                            ],
                        );
                        assert_eq!(vm.lists().get(step.data, text(vm, "done")), Some(Val::num(1.)));
                    } else {
                        let mut batch = Vec::with_capacity(25);
                        for y in 1..=5 {
                            for x in 1..=5 {
                                batch.push(Val::object(vm.turf_at(x, y, z).unwrap()));
                            }
                        }
                        let res = call(
                            "rd_light_terrain_batch",
                            &[
                                Val::num(z as f32),
                                Val::num(1.),
                                Val::num(1.),
                                Val::num(5.),
                                Val::num(5.),
                                holder,
                                mask,
                                list(vm, batch),
                                areas_map,
                                Val::num(3.),
                                Val::num(1.),
                            ],
                        );
                        assert!(res.tag == 0x28);
                    }
                }
                crate::flush_map_mutations(&mut server, vm, &[]);

                // Connect a client viewing z=2 (0-based cz=1), centered at (2, 2) => 1-based (3, 3, 2).
                let (mut c, _) = loopback_client();
                c.conn_id = 88;
                c.key = Some(4242);
                c.phase = Phase::Active;
                c.sent_refresh = true;
                c.player_z = 1;
                server.clients.push(c);
                let vp = Viewport::from_view(5, 5);
                server.resolve_tiles(vm, (2, 2, 1), vp, [0; 4]);
                {
                    let world = server.world.as_ref().unwrap();
                    server.clients[0].send_full_cache(world, 2, 2, 1, vp);
                }

                let inspect_cell = |server: &Server| -> (String, Vec<String>, Vec<(String, [u8; 4], Option<[f32; 20]>)>, i8) {
                    let world = server.world.as_ref().unwrap();
                    let appid = world.turf_appid(2, 2, 1);
                    let body = world.appearances.get(&appid).unwrap();
                    let rec = AppearanceRecord::decode(body, wide_verb_ids()).unwrap();
                    let ovs: Vec<String> = rec
                        .overlays
                        .iter()
                        .map(|&id| AppearanceRecord::decode(world.appearances.get(&id).unwrap(), wide_verb_ids()).unwrap().icon_state)
                        .collect();
                    let uns: Vec<(String, [u8; 4], Option<[f32; 20]>)> = rec
                        .underlays
                        .iter()
                        .map(|&id| {
                            let u = AppearanceRecord::decode(world.appearances.get(&id).unwrap(), wide_verb_ids()).unwrap();
                            (u.icon_state, u.vars.color, u.vars.color_matrix)
                        })
                        .collect();
                    (rec.icon_state, ovs, uns, rec.vars.luminosity)
                };

                let (dark_st, dark_ov, dark_un, dark_lum) = inspect_cell(&server);
                assert_eq!(dark_st, "water_base");
                assert_eq!(dark_ov, vec!["water_tint"]);
                assert_eq!(dark_un.len(), 1);
                assert_eq!(dark_un[0].0, "lighting_dark");

                // Add a light emitter directly below on z=1, advance tick, drain lighting, flush mutations.
                let below_lamp = Val::object(vm.turf_at(3, 3, 1).unwrap());
                call("rd_light_set", &[below_lamp, Val::num(4.), Val::num(1.5), text(vm, "#44ccff")]);
                vm.advance_tick();
                loop {
                    let rows = call("rd_light_drain", &[Val::num(256.), Val::num(1.)]);
                    if vm.lists().len(rows.data) == 0 {
                        break;
                    }
                }
                crate::flush_map_mutations(&mut server, vm, &[]);
                let (lit_st, lit_ov, lit_un, lit_lum) = inspect_cell(&server);
                assert_eq!(lit_st, "water_base");
                assert_eq!(lit_ov, vec!["water_tint"]);
                assert_eq!(lit_un.len(), 1);
                assert_ne!(lit_un[0].0, "lighting_dark", "vertical light from z=1 must light declared opening on z=2");

                out = Some(WireSummary {
                    dark_turf_icon_state: dark_st,
                    dark_overlays: dark_ov,
                    dark_underlays: dark_un,
                    dark_lum,
                    lit_turf_icon_state: lit_st,
                    lit_overlays: lit_ov,
                    lit_underlays: lit_un,
                    lit_lum,
                });
            },
        );
        out.unwrap()
    };

    assert_eq!(run_wire(false), run_wire(true));
}
