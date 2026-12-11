use super::*;
use crate::engine::{
    bridge as api,
    level::Rect,
    lighting::test_light_call,
    tiles::{Proto, TileMap, tile_id},
};
use crate::runtime::{
    TestClassDefault, Var, WORLD, set_loc, with_custom_classes_and_procs_vm,
};
use std::rc::Rc;

fn decoded_appearances(link: &MapLink) -> Vec<AppearanceRecord> {
    let mut reader = FrameReader::new();
    reader.feed(&link.out.to_vec());
    let mut records = Vec::new();
    while let Some(frame) = reader.next().unwrap() {
        if frame.typ == S2C_APPEARANCE {
            let body = decrypt_body(&frame.payload, link.key.unwrap()).unwrap();
            if let Some(record) = AppearanceRecord::decode(&body, wide_verb_ids()) {
                records.push(record);
            }
        }
    }
    records
}

fn sent_frames(link: &MapLink) -> Vec<(u16, Vec<u8>)> {
    let mut reader = FrameReader::new();
    reader.feed(&link.out.to_vec());
    let mut out = Vec::new();
    while let Some(frame) = reader.next().unwrap() {
        let body = decrypt_body(&frame.payload, link.key.unwrap()).unwrap();
        out.push((frame.typ, body));
    }
    out
}

fn call_bridge(vm: &Vm<'_>, name: &str, args: &[Val]) -> Val {
    let frame = vm.standalone_frame(WORLD, 0);
    let lib = Val {
        tag: 6,
        data: vm.alloc_string("rustdream".into()),
    };
    let fn_name = Val {
        tag: 6,
        data: vm.alloc_string(format!("byond:{name}")),
    };
    match api::try_call(vm, &frame, 0, lib, fn_name, args)
        .unwrap()
        .unwrap()
    {
        crate::runtime::byondapi::ApiCall::Value(v) => v,
        _ => panic!("unexpected parked call for {name}"),
    }
}

#[test]
fn native_see_through_projects_borders_stacks_tracks_edits_and_coexists() {
    const W: u16 = 12;
    const H: u16 = 12;
    const D: u16 = 3;
    with_custom_classes_and_procs_vm(
        &[
            ("/turf/open", "/turf"),
            ("/turf/open/reef", "/turf/open"),
            ("/turf/open/sea", "/turf/open"),
            ("/turf/open/openspace", "/turf/open"),
            ("/turf/open/openspace/water", "/turf/open/openspace"),
            ("/obj/effect", "/obj"),
            ("/obj/effect/abstract", "/obj/effect"),
            ("/obj/effect/abstract/z_holder", "/obj/effect/abstract"),
            ("/obj/item", "/obj"),
            ("/obj/item/beacon", "/obj/item"),
        ],
        &[
            ("/obj/effect/abstract/z_holder", "plane", TestClassDefault::Num(35.0)),
            (
                "/obj/effect/abstract/z_holder",
                "appearance_flags",
                TestClassDefault::Num(32.0),
            ),
        ],
        &[],
        |vm| {
            let reef_path = vm.text_to_path("/turf/open/reef");
            let sea_path = vm.text_to_path("/turf/open/sea");
            let water_path = vm.text_to_path("/turf/open/openspace/water");
            let z_holder_class = vm.text_to_path("/obj/effect/abstract/z_holder").data;
            let beacon_class = vm.text_to_path("/obj/item/beacon").data;
            let reef = reef_path.data;
            let sea = sea_path.data;
            let water = water_path.data;
            let area = vm.heap().alloc(vm.world.default_area, &[]);
            let proto = Proto { class: reef, area };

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
                tiles.resize_xy(W, H);
                tiles.grow_z(D, proto);
                world.tiles = Some(tiles.clone());
                world.bindings = tiles.bindings.clone();
                let grid = world.grid.get_mut();
                grid.dimensions = (i32::from(W), i32::from(H), i32::from(D));
                grid.positions.tiles = Some(tiles.clone());
                grid.turfs.clear();
                world.contents.get_mut().tiles = Some(tiles);
            }
            let _binding = vm.exec.bind_world(&vm.world);

            // Stack z=3 -> z=2 -> z=1 and declare sea + water as native see-through.
            test_light_call(vm, "rd_light_stack", &[3., 1., 2., 0.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 3.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_stack", &[1., 1., 0., 2.].map(Val::num)).unwrap();
            assert_eq!(
                call_bridge(vm, "rd_class_see_through", &[sea_path, Val::num(1.)]),
                Val::num(1.)
            );
            assert_eq!(
                call_bridge(vm, "rd_class_see_through", &[water_path, Val::num(1.)]),
                Val::num(1.)
            );

            let tiles = vm.world.tiles.as_deref().unwrap();
            // Place one sea tile on top level z=3 at (6,6) [0-based (5,5,2)].
            tiles.reset_class(tile_id(6, 6, 3), sea);

            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            })
            .unwrap();
            let mut scene = crate::net::wire::capture_world_for_tests();
            scene.resize_grid(W, H, D);
            scene.appids.reserve_boot(0..32);
            for id in 0u32..32 {
                scene.set_appearance_body(id, [id.to_le_bytes().as_slice(), &[id as u8]].concat());
            }
            // Give lower cells distinct appids so edits are observable on the wire.
            let cell = |x: u16, y: u16, z: u16| -> usize {
                ((usize::from(z) * usize::from(H) + usize::from(y)) * usize::from(W)) + usize::from(x)
            };
            scene.set_turf_appid(cell(5, 5, 1), 7);
            scene.set_turf_appid(cell(5, 5, 0), 8);
            server.set_world(scene);

            // 1. With zero connected clients, native see-through allocates nothing.
            server.flush_vis_contents(vm);
            assert!(server.native_see_through.active_turfs.is_empty());
            assert!(server.native_see_through.active_borders.is_empty());
            assert!(server.native_see_through.border_appid.is_none());

            // 2. Connect a client viewing z=2 (0-based, i.e. 1-based z=3).
            let (mut client, _peer) = loopback_client();
            client.key = Some(4242);
            client.phase = Phase::Active;
            client.sent_refresh = true;
            client.send_full_cache(
                server.world.as_ref().unwrap(),
                5,
                5,
                2,
                Viewport::from_view(11, 11),
            );
            client.out.clear();
            server.clients.push(client);

            server.flush_vis_contents(vm);
            assert_eq!(server.native_see_through.active_turfs.len(), 1);
            assert!(server.native_see_through.active_turfs.contains_key(&(5, 5, 2)));
            assert_eq!(server.native_see_through.active_borders.len(), 8);
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let p = ((5 + dx) as u16, (5 + dy) as u16, 2);
                    if dx == 0 && dy == 0 {
                        assert!(!server.native_see_through.active_borders.contains_key(&p));
                    } else {
                        assert!(
                            server.native_see_through.active_borders.contains_key(&p),
                            "missing 3x3 border holder at {p:?}"
                        );
                    }
                }
            }
            // Opaque tiles outside the 3x3 ring get no border holder.
            assert!(!server.native_see_through.active_borders.contains_key(&(2, 2, 2)));

            // Verify synthetic border holder appearance matches /obj/effect/abstract/z_holder.
            let border_app = decoded_appearances(&server.clients[0])
                .into_iter()
                .find(|a| a.name == b"z holder")
                .expect("border holder appearance sent");
            assert_eq!(border_app.icon, 0xffff);
            assert_eq!(border_app.layer, 3.0);
            assert_eq!(border_app.vars.plane, 35);
            assert_eq!((border_app.word >> 12) & 3, 3, "mouse_opacity must be 0");
            assert_eq!((border_app.word >> 21) & 32, 32, "PIXEL_SCALE flag");

            let frames = sent_frames(&server.clients[0]);
            assert!(frames.iter().any(|(t, _)| *t == S2C_CELL_REFRESH));
            assert!(frames.iter().any(|(t, _)| *t == S2C_INVIEW));
            assert!(frames.iter().any(|(t, _)| *t == S2C_VIS_REFRESH));

            // Unchanged tick resends nothing.
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            assert!(server.clients[0].out.is_empty());

            // 3. 3-level stack: make (6,6,2) [0-based (5,5,1)] see-through too.
            tiles.reset_class(tile_id(6, 6, 2), water);
            server.flush_vis_contents(vm);
            assert!(server.native_see_through.active_turfs.contains_key(&(5, 5, 1)));
            assert!(server.clients[0].vis_remote.contains_key(&(5, 5, 0)));

            // Movable arrives on z=0 (1-based z=1) at (5,5,0), then moves out of view.
            let beacon = vm.heap().alloc(beacon_class, &[]);
            set_loc(&vm.standalone_frame(WORLD, 0), beacon, Val::object(tile_id(6, 6, 1)));
            {
                let w = server.world.as_mut().unwrap();
                let (reference, key) = w.refs.ensure(Table::Obj, beacon);
                let mut rec = vis_obj(beacon, reference, key);
                rec.appid = 9;
                rec.x = 5;
                rec.y = 5;
                rec.z = 0;
                w.objects.insert(rec);
            }
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            assert!(server.clients[0].known_vis_ref(beacon).is_some());

            // Move beacon outside any projected column: client unholds it.
            set_loc(&vm.standalone_frame(WORLD, 0), beacon, Val::object(tile_id(1, 1, 1)));
            server.world.as_mut().unwrap().objects.update(beacon, |o| {
                o.x = 0;
                o.y = 0;
            });
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            assert!(server.clients[0].known_vis_ref(beacon).is_none());

            // Lower turf edit on z=0 sends S2C_CELL_REFRESH to the viewer on z=2.
            server.world.as_mut().unwrap().set_turf_appid(cell(5, 5, 0), 12);
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            let edit_frames = sent_frames(&server.clients[0]);
            assert!(
                edit_frames.iter().any(|(t, _)| *t == S2C_CELL_REFRESH),
                "lower turf edit must refresh remote cell"
            );

            // 4. Coexistence with DM vis_contents on the same see-through turf.
            let dm_item = vm.heap().alloc(beacon_class, &[]);
            {
                let w = server.world.as_mut().unwrap();
                let (reference, key) = w.refs.ensure(Table::Obj, dm_item);
                let mut rec = vis_obj(dm_item, reference, key);
                rec.appid = 10;
                rec.x = 5;
                rec.y = 5;
                rec.z = 2;
                w.objects.insert(rec);
            }
            let top_tid = tile_id(6, 6, 3);
            let vis_field = vm.special_list_ids()[4];
            let set_vis = |owner: u32, items: Vec<Val>| {
                let frame = vm.standalone_frame(WORLD, 0);
                frame.set_cache(Val::object(owner));
                let list_id = vm.lists().create(items, false);
                vm.vis_assign(&frame, &Var::Field(vis_field), Val { tag: 0x28, data: list_id })
                    .unwrap();
            };
            set_vis(top_tid, vec![Val::object(dm_item)]);
            server.flush_vis_contents(vm);
            let holder = server.vis.holders.get(&top_tid).expect("merged turf holder");
            assert!(holder.items.contains(&VisEntry::Movable(dm_item)));
            assert!(holder.items.iter().any(|e| matches!(e, VisEntry::Turf { x: 5, y: 5, z: 1, .. })));

            // 5. Runtime ChangeTurf: see-through -> opaque removes native projection and
            // border holders while preserving DM vis_contents on the turf.
            tiles.reset_class(top_tid, reef);
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            assert!(server.native_see_through.active_turfs.is_empty());
            assert!(server.native_see_through.active_borders.is_empty());
            let holder = server.vis.holders.get(&top_tid).expect("dm vis_contents kept");
            assert_eq!(holder.items, vec![VisEntry::Movable(dm_item)]);
            assert!(
                sent_frames(&server.clients[0])
                    .iter()
                    .any(|(t, b)| *t == S2C_INVIEW && b.len() >= 3 && b[1] == 0 && b[2] > 0),
                "retracted border holders must be sent offview"
            );
            assert!(
                server
                    .clients[0]
                    .vis_required
                    .iter()
                    .all(|&id| id < NATIVE_BORDER_BASE)
            );

            // Runtime ChangeTurf: opaque -> see-through restores direct projection & 8 borders.
            tiles.reset_class(top_tid, sea);
            server.flush_vis_contents(vm);
            assert!(server.native_see_through.active_turfs.contains_key(&(5, 5, 2)));
            assert!(server.native_see_through.active_turfs.contains_key(&(5, 5, 1)));
            assert_eq!(
                server
                    .native_see_through
                    .active_borders
                    .keys()
                    .filter(|p| p.2 == 2)
                    .count(),
                8
            );

            // 6. Legacy DM z_holder on opaque border (5,6,3) [0-based (4,5,2)] suppresses
            // the duplicate synthetic border; removing it lets native border take over.
            let legacy = vm.heap().alloc(z_holder_class, &[]);
            set_loc(&vm.standalone_frame(WORLD, 0), legacy, Val::object(tile_id(5, 6, 3)));
            set_vis(legacy, vec![Val::object(tile_id(5, 6, 2))]);
            server.flush_vis_contents(vm);
            assert!(!server.native_see_through.active_borders.contains_key(&(4, 5, 2)));
            assert_eq!(
                server
                    .native_see_through
                    .active_borders
                    .keys()
                    .filter(|p| p.2 == 2)
                    .count(),
                7
            );

            set_vis(legacy, Vec::new());
            server.flush_vis_contents(vm);
            assert!(server.native_see_through.active_borders.contains_key(&(4, 5, 2)));
            assert_eq!(
                server
                    .native_see_through
                    .active_borders
                    .keys()
                    .filter(|p| p.2 == 2)
                    .count(),
                8
            );

            // 7. Band release / replace_rect clears native see-through projections.
            tiles.replace_rect(
                Rect {
                    z: 3,
                    x: 1,
                    y: 1,
                    w: W,
                    h: H,
                },
                proto,
                None,
            );
            server.flush_vis_contents(vm);
            assert!(server.native_see_through.active_turfs.is_empty());
            assert!(server.native_see_through.active_borders.is_empty());
        },
    );
}

fn decoded_vis_records(link: &MapLink) -> Vec<crate::net::vis::VisRecord> {
    use crate::net::vis::{VisItem, VisRecord, VIS_TURF};
    let mut out = Vec::new();
    for (typ, body) in sent_frames(link) {
        if typ != S2C_VIS_REFRESH {
            continue;
        }
        let mut r = crate::net::bytes::Reader::new(&body);
        let count = r.u16le().unwrap();
        for _ in 0..count {
            let tag = r.u8().unwrap();
            match tag {
                VIS_TURF => {
                    let x = r.u16le().unwrap();
                    let y = r.u16le().unwrap();
                    let z = r.u16le().unwrap();
                    let appid = r.u32le().unwrap();
                    let n = r.u16le().unwrap();
                    let mut items = Vec::with_capacity(usize::from(n));
                    for _ in 0..n {
                        let kind = r.u8().unwrap();
                        let value = r.u32le().unwrap();
                        items.push(VisItem { kind, value });
                    }
                    out.push(VisRecord::Turf { x, y, z, appid, items });
                }
                kind => {
                    let reference = r.u32le().unwrap();
                    let n = r.u16le().unwrap();
                    let mut items = Vec::with_capacity(usize::from(n));
                    for _ in 0..n {
                        let item_kind = r.u8().unwrap();
                        let value = r.u32le().unwrap();
                        items.push(VisItem { kind: item_kind, value });
                    }
                    out.push(VisRecord::Atom { kind, reference, items });
                }
            }
        }
        assert!(r.is_empty());
    }
    out
}

#[test]
fn remote_projected_turf_publishes_updates_and_clears_via_vis_refresh() {
    use crate::net::vis::{VisItem, VisRecord, VIS_TURF};
    const W: u16 = 12;
    const H: u16 = 12;
    const D: u16 = 3;
    let cell = |x: u16, y: u16, z: u16| -> usize {
        ((usize::from(z) * usize::from(H) + usize::from(y)) * usize::from(W)) + usize::from(x)
    };
    with_custom_classes_and_procs_vm(
        &[
            ("/turf/open", "/turf"),
            ("/turf/open/reef", "/turf/open"),
            ("/turf/open/water", "/turf/open"),
            ("/obj/effect", "/obj"),
            ("/obj/effect/abstract", "/obj/effect"),
            ("/obj/effect/abstract/z_holder", "/obj/effect/abstract"),
        ],
        &[],
        &[],
        |vm| {
            let reef_path = vm.text_to_path("/turf/open/reef");
            let water_path = vm.text_to_path("/turf/open/water");
            let reef = reef_path.data;
            let water = water_path.data;
            let area = vm.heap().alloc(vm.world.default_area, &[]);
            let proto = Proto { class: reef, area };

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
                tiles.resize_xy(W, H);
                tiles.grow_z(D, proto);
                world.tiles = Some(tiles.clone());
                world.bindings = tiles.bindings.clone();
                let grid = world.grid.get_mut();
                grid.dimensions = (i32::from(W), i32::from(H), i32::from(D));
                grid.positions.tiles = Some(tiles.clone());
                grid.turfs.clear();
                world.contents.get_mut().tiles = Some(tiles);
            }
            let _binding = vm.exec.bind_world(&vm.world);

            test_light_call(vm, "rd_light_stack", &[3., 1., 2., 0.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 3.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_stack", &[1., 1., 0., 2.].map(Val::num)).unwrap();
            assert_eq!(
                call_bridge(vm, "rd_class_see_through", &[water_path, Val::num(1.)]),
                Val::num(1.)
            );

            let tiles = vm.world.tiles.as_deref().unwrap();
            // 3-level stack at (6,6): z=3 water -> z=2 water -> z=1 reef.
            tiles.reset_class(tile_id(6, 6, 3), water);
            tiles.reset_class(tile_id(6, 6, 2), water);

            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            })
            .unwrap();
            server.capture_serial = true;
            let mut scene = crate::net::wire::capture_world_for_tests();
            scene.resize_grid(W, H, D);
            scene.appids.reserve_boot(0..32);
            for id in 0u32..32 {
                scene.set_appearance_body(id, [id.to_le_bytes().as_slice(), &[id as u8]].concat());
            }
            scene.set_turf_appid(cell(5, 5, 0), 5);
            scene.set_turf_appid(cell(5, 5, 1), 3);
            scene.set_turf_appid(cell(5, 5, 2), 4);
            let (mut client, _peer) = loopback_client();
            client.key = Some(4321);
            client.phase = Phase::Active;
            client.sent_refresh = true;
            client.send_full_cache(&scene, 5, 5, 2, scene.viewport());
            client.out.clear();
            server.set_world(scene);
            server.clients.push(client);

            // 1. Initial visit: remote leaf (5,5,0) precedes mid holder (5,5,1) and top holder (5,5,2).
            server.flush_vis_contents(vm);
            let recs = decoded_vis_records(&server.clients[0]);
            let pos_leaf = recs.iter().position(|r| {
                *r == VisRecord::Turf { x: 5, y: 5, z: 0, appid: 5, items: Vec::new() }
            }).expect("remote leaf turf must be published in 0x00d8 with real appid");
            let pos_mid = recs.iter().position(|r| {
                *r == VisRecord::Turf {
                    x: 5,
                    y: 5,
                    z: 1,
                    appid: 3,
                    items: vec![VisItem { kind: VIS_TURF, value: cell(5, 5, 0) as u32 }],
                }
            }).expect("remote mid holder in 0x00d8");
            let pos_top = recs.iter().position(|r| {
                *r == VisRecord::Turf {
                    x: 5,
                    y: 5,
                    z: 2,
                    appid: 4,
                    items: vec![VisItem { kind: VIS_TURF, value: cell(5, 5, 1) as u32 }],
                }
            }).expect("cached top holder in 0x00d8");
            assert!(pos_leaf < pos_mid && pos_mid < pos_top, "expected leaf < mid < top, got {recs:?}");

            // 2. Unchanged tick resends nothing.
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            assert!(server.clients[0].out.is_empty(), "unchanged stack resent frames");

            // 3. Live remote leaf appearance edit emits both 0x00f1 and 0x00d8 with new appid.
            server.world.as_mut().unwrap().set_turf_appid(cell(5, 5, 0), 10);
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            let frames = sent_frames(&server.clients[0]);
            assert!(frames.iter().any(|(t, _)| *t == S2C_CELL_REFRESH));
            assert_eq!(
                decoded_vis_records(&server.clients[0]),
                vec![VisRecord::Turf { x: 5, y: 5, z: 0, appid: 10, items: Vec::new() }]
            );

            // 4. Live remote mid-holder appearance edit refreshes its 0x00d8 record too.
            server.world.as_mut().unwrap().set_turf_appid(cell(5, 5, 1), 11);
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            assert_eq!(
                decoded_vis_records(&server.clients[0]),
                vec![VisRecord::Turf {
                    x: 5,
                    y: 5,
                    z: 1,
                    appid: 11,
                    items: vec![VisItem { kind: VIS_TURF, value: cell(5, 5, 0) as u32 }],
                }]
            );

            // 5. Middle turf becomes opaque: leaf (5,5,0) clears with appid=0xffff, and
            // (5,5,1) transitions cleanly from remote holder to remote leaf with its real appid.
            tiles.reset_class(tile_id(6, 6, 2), reef);
            server.world.as_mut().unwrap().set_turf_appid(cell(5, 5, 1), 12);
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            let recs = decoded_vis_records(&server.clients[0]);
            assert!(recs.contains(&VisRecord::Turf { x: 5, y: 5, z: 0, appid: 0xffff, items: Vec::new() }));
            assert!(recs.contains(&VisRecord::Turf { x: 5, y: 5, z: 1, appid: 12, items: Vec::new() }));
            assert!(!recs.contains(&VisRecord::Turf { x: 5, y: 5, z: 1, appid: 0xffff, items: Vec::new() }));

            // 6. Top turf becomes opaque: (5,5,1) clears with appid=0xffff.
            tiles.reset_class(tile_id(6, 6, 3), reef);
            server.clients[0].out.clear();
            server.flush_vis_contents(vm);
            let recs = decoded_vis_records(&server.clients[0]);
            assert!(recs.contains(&VisRecord::Turf { x: 5, y: 5, z: 1, appid: 0xffff, items: Vec::new() }));
            assert!(server.clients[0].vis_remote_sent.is_empty());
        },
    );
}
