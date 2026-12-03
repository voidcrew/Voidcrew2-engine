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
    let state = vm.alloc_string("icon_state".into());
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
                (vm.alloc_string("plane".into()), shifted(-4.)),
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
    let state = vm.alloc_string("icon_state".into());
    let under = vm.heap().alloc(
        3,
        &[
            (state, text(vm, "receiver-light")),
            (vm.alloc_string("alpha".into()), n(alpha)),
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
            let state = vm.alloc_string("icon_state".into());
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
            vm.assign_var(&mut frame, Var::Field(vm.alloc_string("alpha".into())), Val::num(200.), 0).unwrap();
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
                    assert_eq!(body, vis::cell_refresh_bodies(std::slice::from_ref(&holder))[0]);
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
            vm.assign_var(&mut f, Var::Field(vm.alloc_string("icon_state".into())), text(vm, value), 0).unwrap();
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
        server.resolve_tiles(vm, (20, 7, 0), view);
        assert!(server.pending_tiles.any());
        {
            let world = server.world.as_ref().unwrap();
            let client = &mut server.clients[0];
            client.send_full_cache(world, 20, 7, 0, view);
            let records = decoded_appearances(client);
            assert!(records.iter().any(|r| r.icon_state == "last"));
            assert!(records.iter().all(|r| r.icon_state != "first" && r.icon_state != "different-z"));
        }
        server.resolve_tiles(vm, (0, 0, 1), view);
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
