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
    reader.feed(&link.out);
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
        frames.feed(&c.out);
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
            input.feed(&link.out);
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
