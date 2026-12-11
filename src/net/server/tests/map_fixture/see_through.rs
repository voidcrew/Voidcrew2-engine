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

struct StackedSeaFixture {
    sea: u32,
    water: u32,
    beacon_class: u32,
}

fn with_stacked_sea_vm<R>(
    width: u16,
    height: u16,
    depth: u16,
    stack_links: &[(u16, u16)],
    f: impl FnOnce(&mut Vm<'_>, &StackedSeaFixture, &mut Server) -> R,
) -> R {
    let mut out = None;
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
            vm.engine.jobs = crate::engine::jobs::JobSystem::new(4);
            let reef_path = vm.text_to_path("/turf/open/reef");
            let sea_path = vm.text_to_path("/turf/open/sea");
            let water_path = vm.text_to_path("/turf/open/openspace/water");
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
                tiles.resize_xy(width, height);
                tiles.grow_z(depth, proto);
                world.tiles = Some(tiles.clone());
                world.bindings = tiles.bindings.clone();
                let grid = world.grid.get_mut();
                grid.dimensions = (i32::from(width), i32::from(height), i32::from(depth));
                grid.positions.tiles = Some(tiles.clone());
                grid.turfs.clear();
                world.contents.get_mut().tiles = Some(tiles);
            }
            let _binding = vm.exec.bind_world(&vm.world);

            // Configure level stack links (1-based `(z, below_z)` pairs).
            for z1 in 1..=depth {
                let below1 = stack_links
                    .iter()
                    .find_map(|&(z, b)| (z == z1).then_some(b))
                    .unwrap_or(0);
                let above1 = stack_links
                    .iter()
                    .find_map(|&(z, b)| (b == z1).then_some(z))
                    .unwrap_or(0);
                test_light_call(
                    vm,
                    "rd_light_stack",
                    &[f32::from(z1), 1., f32::from(below1), f32::from(above1)].map(Val::num),
                )
                .unwrap();
            }
            assert_eq!(
                call_bridge(vm, "rd_class_see_through", &[sea_path, Val::num(1.)]),
                Val::num(1.)
            );
            assert_eq!(
                call_bridge(vm, "rd_class_see_through", &[water_path, Val::num(1.)]),
                Val::num(1.)
            );

            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            })
            .unwrap();
            let mut scene = crate::net::wire::capture_world_for_tests();
            scene.player.object_id = u32::MAX;
            scene.objects = crate::net::ids::ObjectIndex::default();
            scene.resize_grid(width, height, depth);
            scene.appids.reserve_boot(0..32);
            for id in 0u32..32 {
                scene.set_appearance_body(id, [id.to_le_bytes().as_slice(), &[id as u8]].concat());
            }
            server.set_world(scene);
            let fixture = StackedSeaFixture {
                sea,
                water,
                beacon_class,
            };
            out = Some(f(vm, &fixture, &mut server));
        },
    );
    out.unwrap()
}

fn spawn_beacon_at(vm: &Vm<'_>, class: u32, x0: u16, y0: u16, z0: u16) -> u32 {
    let obj = vm.heap().alloc(
        class,
        &[(vm.type_field, Val { tag: 0x3f, data: class })],
    );
    set_loc(
        &vm.standalone_frame(WORLD, 0),
        obj,
        Val::object(tile_id(x0 + 1, y0 + 1, z0 + 1)),
    );
    obj
}

fn place_beacon(server: &mut Server, vm: &Vm<'_>, obj: u32, eager: bool) {
    if eager {
        server.place_movable_now(vm, obj);
    } else {
        server.place_movable(vm, obj);
    }
}

fn add_active_viewer(
    server: &mut Server,
    conn_id: u64,
    mob_id: u32,
    pos: (u16, u16, u16),
    view_xy: (u16, u16),
) {
    let (mut c, _peer) = loopback_client();
    c.conn_id = conn_id;
    c.key = Some(0x3050_0000 + conn_id as u32);
    c.phase = Phase::Active;
    c.sent_refresh = true;
    c.skin_sent = true;
    c.res_listed = true;
    c.self_mob = Some(mob_id);
    c.player_x = pos.0;
    c.player_y = pos.1;
    c.player_z = pos.2;
    let view = Viewport::from_view(view_xy.0, view_xy.1);
    c.assume_bounds(server.world.as_ref().unwrap(), view);
    let (ox, oy, w, h) = server.world.as_ref().unwrap().cache_rect(pos.0, pos.1, view);
    c.cache = Some((ox, oy, pos.2, w, h));
    c.cache_centre = Some(pos);
    c.set_hud(Arc::new(WireHud::default()));
    server.push_client(c);
}

fn tick_vis(server: &mut Server, vm: &Vm<'_>, serial: bool) {
    if !serial {
        server.begin_map_tick(vm);
    }
    server.flush_vis_contents(vm);
    if !serial {
        server.finish_map_tick(vm);
    }
}

/// Move a viewer via `resync_view` in the real server tick order
/// (`flush_vis_contents` -> `resync_view` on tick N, where `resolve_tiles`
/// materializes deferred objects below, then `flush_vis_contents` on tick N+1
/// to publish `0x00d8` for the newly installed cache).
fn resync_viewers_real_ticks(
    server: &mut Server,
    vm: &Vm<'_>,
    moves: &[(u64, u32, (u16, u16, u16), (u16, u16))],
    serial: bool,
) {
    if !serial {
        server.begin_map_tick(vm);
    }
    server.flush_vm_object_deltas(vm);
    server.flush_vis_contents(vm);
    for &(conn_id, mob_id, pos, view_xy) in moves {
        server.resync_view(
            vm,
            conn_id,
            ViewTarget {
                mob: mob_id,
                eye: mob_id,
                mob_mapped: true,
                eye_perspective: false,
                dir: 2,
                pos: Some(pos),
                view: view_xy,
            },
        );
    }
    if !serial {
        server.finish_map_tick(vm);
    }
    tick_vis(server, vm, serial);
}

fn move_viewer_and_tick(
    server: &mut Server,
    vm: &Vm<'_>,
    conn_id: u64,
    mob_id: u32,
    pos: (u16, u16, u16),
    view_xy: (u16, u16),
    serial: bool,
) {
    resync_viewers_real_ticks(server, vm, &[(conn_id, mob_id, pos, view_xy)], serial);
}

/// Walk a viewer in a single tick via `apply_moved_mob` -> `flush_vis_contents`
/// (`resolve_tiles` + `project_follow` + same-tick vis publish).
fn walk_viewer_same_tick(
    server: &mut Server,
    vm: &Vm<'_>,
    conn_id: u64,
    mob_id: u32,
    pos: (u16, u16, u16),
    serial: bool,
) {
    if !serial {
        server.begin_map_tick(vm);
    }
    server.apply_moved_mob(vm, conn_id, mob_id, tile_id(pos.0 + 1, pos.1 + 1, pos.2 + 1), 2);
    server.flush_vm_object_deltas(vm);
    server.flush_vis_contents(vm);
    if !serial {
        server.finish_map_tick(vm);
    }
}

/// Part 1: deferred objects below see-through tiles are sent on the exact same
/// step a see-through tile enters view (`resolve_tiles` path) and on the tick
/// path (`flush_vis_contents`), matching eager placement byte-for-byte in both
/// serial and parallel runs.
#[test]
fn deferred_below_see_through_matches_eager_on_resolve_tiles_and_tick() {
    fn run_case(eager: bool, serial: bool) -> Vec<Vec<u8>> {
        with_stacked_sea_vm(64, 64, 2, &[(2, 1)], |vm, fx, server| {
            server.capture_serial = serial;
            let tiles = vm.world.tiles.as_deref().unwrap();
            // Sea patch on top level z0=1 (1-based z=2) around (30..34, 30..34).
            for y0 in 30..34 {
                for x0 in 30..34 {
                    tiles.reset_class(tile_id(x0 + 1, y0 + 1, 2), fx.sea);
                }
            }

            // Deferred objects below sea and below an opaque 8-neighbor border tile.
            let under_sea = spawn_beacon_at(vm, fx.beacon_class, 31, 31, 0);
            let under_border = spawn_beacon_at(vm, fx.beacon_class, 29, 31, 0);
            place_beacon(server, vm, under_sea, eager);
            place_beacon(server, vm, under_border, eager);
            if !eager {
                assert!(server.pending_objects.contains(under_sea));
                assert!(server.pending_objects.contains(under_border));
            }

            // Client 1 starts inland at (8, 8, 1), far from sea.
            add_active_viewer(server, 1, 5001, (8, 8, 1), (11, 11));
            // Client 2 starts inland at (8, 20, 1) and will arrive after Client 1.
            add_active_viewer(server, 2, 5002, (8, 20, 1), (11, 11));
            tick_vis(server, vm, serial);
            for c in &mut server.clients {
                c.out.clear();
            }
            if !eager {
                assert!(server.pending_objects.contains(under_sea));
                assert!(server.pending_objects.contains(under_border));
            }

            // Step A (`resolve_tiles` same-tick walking path via `apply_moved_mob`):
            // Client 1 steps from inland into view of the sea and receives deferred objects
            // below both sea and border on the exact same tick.
            walk_viewer_same_tick(server, vm, 1, 5001, (28, 31, 1), serial);
            assert!(server.clients[0].known_vis_ref(under_sea).is_some(), "under_sea visible on walk");
            assert!(server.clients[0].known_vis_ref(under_border).is_some(), "under_border visible on walk");
            assert!(!server.pending_objects.contains(under_sea));
            assert!(!server.pending_objects.contains(under_border));

            // Step B (`flush_vis_contents` tick path): spawn a new deferred object under
            // already-viewed sea without moving the client.
            let spawned_live = spawn_beacon_at(vm, fx.beacon_class, 32, 32, 0);
            place_beacon(server, vm, spawned_live, eager);
            if !eager {
                assert!(server.pending_objects.contains(spawned_live));
            }
            tick_vis(server, vm, serial);
            assert!(
                server.clients[0].known_vis_ref(spawned_live).is_some(),
                "newly deferred object below sea must appear on the tick path"
            );
            assert!(!server.pending_objects.contains(spawned_live));

            // Step C (`flush_vis_contents` tick path): tile flips opaque -> sea while
            // a deferred object already sits below it.
            let flip_obj = spawn_beacon_at(vm, fx.beacon_class, 25, 31, 0);
            place_beacon(server, vm, flip_obj, eager);
            if !eager {
                assert!(server.pending_objects.contains(flip_obj));
            }
            tiles.reset_class(tile_id(26, 32, 2), fx.sea);
            tick_vis(server, vm, serial);
            assert!(
                server.clients[0].known_vis_ref(flip_obj).is_some(),
                "deferred object under newly see-through tile must appear on tick path"
            );

            // Step D: second client arrives at the same shore after Client 1.
            move_viewer_and_tick(server, vm, 2, 5002, (28, 31, 1), (11, 11), serial);
            assert!(server.clients[1].known_vis_ref(under_sea).is_some());
            assert!(server.clients[1].known_vis_ref(under_border).is_some());
            assert!(server.clients[1].known_vis_ref(spawned_live).is_some());
            assert!(server.clients[1].known_vis_ref(flip_obj).is_some());

            server.clients.iter().map(|c| c.out.to_vec()).collect()
        })
    }

    let eager_serial = run_case(true, true);
    let deferred_serial = run_case(false, true);
    let eager_parallel = run_case(true, false);
    let deferred_parallel = run_case(false, false);

    assert_eq!(deferred_serial, eager_serial, "deferred serial must match eager serial byte-for-byte");
    assert_eq!(deferred_parallel, eager_parallel, "deferred parallel must match eager parallel byte-for-byte");
    assert_eq!(deferred_serial, deferred_parallel, "serial and parallel wire streams must match byte-for-byte");
}

/// Part 1 + Part 2: three stacked levels (`z=3 -> z=2 -> z=1`), level-2 native
/// borders, multi-client recursion where Client A sees opaque `z=2` and Client B
/// sees see-through `z=2`, and right/top `+1` border edges outside `cache_rect`.
#[test]
fn deferred_three_stacked_levels_multi_client_and_top_right_borders_match_eager() {
    fn run_case(eager: bool, serial: bool) -> Vec<Vec<u8>> {
        with_stacked_sea_vm(96, 96, 3, &[(3, 2), (2, 1)], |vm, fx, server| {
            server.capture_serial = serial;
            let tiles = vm.world.tiles.as_deref().unwrap();

            // Region A (around 16, 16): sea on z=3, OPAQUE reef on z=2.
            tiles.reset_class(tile_id(17, 17, 3), fx.sea);

            // Region B (around 48, 48): sea on z=3, water on z=2 at (48, 48),
            // opaque reef on z=2 at (47, 48) (a level-2 native border!).
            tiles.reset_class(tile_id(49, 49, 3), fx.sea);
            tiles.reset_class(tile_id(48, 49, 3), fx.sea);
            tiles.reset_class(tile_id(49, 49, 2), fx.water);

            // Region C (around 48, 16) for right/top `+1` border edge test:
            // Place sea tiles at x=ox+rw (right edge + 1) and y=oy+rh (top edge + 1)
            // so opaque cells inside cache_rect get native borders!
            let (ox_c, oy_c, rw_c, rh_c) = server
                .world
                .as_ref()
                .unwrap()
                .cache_rect(48, 16, Viewport::from_view(11, 11));
            let right_outside_x = ox_c + rw_c;
            let top_outside_y = oy_c + rh_c;
            tiles.reset_class(tile_id(right_outside_x + 1, 17, 3), fx.sea);
            tiles.reset_class(tile_id(49, top_outside_y + 1, 3), fx.sea);

            // Place objects on z0=1 (1-based z=2) and z0=0 (1-based z=1).
            let obj_a_l2 = spawn_beacon_at(vm, fx.beacon_class, 16, 16, 1);
            let obj_b_l2 = spawn_beacon_at(vm, fx.beacon_class, 48, 48, 1);
            let obj_b_l3_direct = spawn_beacon_at(vm, fx.beacon_class, 48, 48, 0);
            let obj_b_l3_border = spawn_beacon_at(vm, fx.beacon_class, 47, 48, 0);
            let obj_c_right = spawn_beacon_at(vm, fx.beacon_class, right_outside_x - 1, 16, 1);
            let obj_c_top = spawn_beacon_at(vm, fx.beacon_class, 48, top_outside_y - 1, 1);
            for obj in [
                obj_a_l2,
                obj_b_l2,
                obj_b_l3_direct,
                obj_b_l3_border,
                obj_c_right,
                obj_c_top,
            ] {
                place_beacon(server, vm, obj, eager);
            }

            // Start all 3 clients far (>35 tiles) from Regions A, B, C.
            add_active_viewer(server, 1, 5001, (4, 88, 2), (11, 11));
            add_active_viewer(server, 2, 5002, (88, 88, 2), (11, 11));
            add_active_viewer(server, 3, 5003, (88, 4, 2), (11, 11));
            tick_vis(server, vm, serial);
            for c in &mut server.clients {
                c.out.clear();
            }

            // Move A, B, C via `resync_view` in real tick order so all three caches are active together.
            resync_viewers_real_ticks(
                server,
                vm,
                &[
                    (1u64, 5001u32, (16u16, 16u16, 2u16), (11, 11)),
                    (2u64, 5002u32, (48u16, 48u16, 2u16), (11, 11)),
                    (3u64, 5003u32, (48u16, 16u16, 2u16), (11, 11)),
                ],
                serial,
            );

            assert!(server.clients[0].known_vis_ref(obj_a_l2).is_some(), "Client A sees L2 under sea");
            assert!(server.clients[1].known_vis_ref(obj_b_l2).is_some(), "Client B sees L2 under sea");
            assert!(
                server.clients[1].known_vis_ref(obj_b_l3_direct).is_some(),
                "Client B sees L3 through 2 layers of see-through"
            );
            assert!(
                server.clients[1].known_vis_ref(obj_b_l3_border).is_some(),
                "Client B sees L3 through level-2 native border"
            );
            assert!(
                server.clients[2].known_vis_ref(obj_c_right).is_some(),
                "Client C sees L2 under right +1 border edge"
            );
            assert!(
                server.clients[2].known_vis_ref(obj_c_top).is_some(),
                "Client C sees L2 under top +1 border edge"
            );

            // Also verify the tick path when a new L3 deferred object spawns under Client B
            // while Client A is also present on z=2 (guards against broken visited_z).
            let live_l3 = spawn_beacon_at(vm, fx.beacon_class, 48, 48, 0);
            place_beacon(server, vm, live_l3, eager);
            if !eager {
                assert!(server.pending_objects.contains(live_l3));
            }
            tick_vis(server, vm, serial);
            assert!(
                server.clients[1].known_vis_ref(live_l3).is_some(),
                "Client B must receive newly deferred L3 object on tick path even with Client A on z=2"
            );

            server.clients.iter().map(|c| c.out.to_vec()).collect()
        })
    }

    let eager_serial = run_case(true, true);
    let deferred_serial = run_case(false, true);
    let eager_parallel = run_case(true, false);
    let deferred_parallel = run_case(false, false);

    assert_eq!(deferred_serial, eager_serial, "3-level deferred serial must match eager serial");
    assert_eq!(deferred_parallel, eager_parallel, "3-level deferred parallel must match eager parallel");
    assert_eq!(deferred_serial, deferred_parallel, "3-level serial must match parallel");
}

/// Part 2 audit: DM `vis_contents` stacked both above and below native
/// see-through materializes deferred objects on both `resolve_tiles` and tick paths.
#[test]
fn deferred_dm_vis_and_native_see_through_stack_both_ways() {
    fn run_case(eager: bool) -> Vec<u8> {
        with_stacked_sea_vm(64, 64, 3, &[(3, 2), (2, 1)], |vm, fx, server| {
            let tiles = vm.world.tiles.as_deref().unwrap();
            let vis_field = vm.special_list_ids()[4];
            let set_vis = |owner: u32, items: Vec<Val>| {
                let frame = vm.standalone_frame(WORLD, 0);
                frame.set_cache(Val::object(owner));
                let list_id = vm.lists().create(items, false);
                vm.vis_assign(&frame, &Var::Field(vis_field), Val { tag: 0x28, data: list_id })
                    .unwrap();
            };

            // Path 1: DM vis_contents on opaque turf (20, 20, z0=2) -> native sea at (20, 20, z0=1) -> obj on z0=0.
            tiles.reset_class(tile_id(21, 21, 2), fx.water);
            set_vis(tile_id(21, 21, 3), vec![Val::object(tile_id(21, 21, 2))]);
            let obj_dm_over_st = spawn_beacon_at(vm, fx.beacon_class, 20, 20, 0);

            // Path 2: native sea at (42, 42, z0=2) -> opaque turf (42, 42, z0=1) with DM vis -> (42, 42, z0=0).
            tiles.reset_class(tile_id(43, 43, 3), fx.sea);
            set_vis(tile_id(43, 43, 2), vec![Val::object(tile_id(43, 43, 1))]);
            let obj_st_over_dm = spawn_beacon_at(vm, fx.beacon_class, 42, 42, 0);

            place_beacon(server, vm, obj_dm_over_st, eager);
            place_beacon(server, vm, obj_st_over_dm, eager);

            add_active_viewer(server, 1, 5001, (5, 5, 2), (11, 11));
            tick_vis(server, vm, true);
            server.clients[0].out.clear();

            move_viewer_and_tick(server, vm, 1, 5001, (20, 20, 2), (11, 11), true);
            assert!(
                server.clients[0].known_vis_ref(obj_dm_over_st).is_some(),
                "DM vis -> native see-through must materialize L3 object"
            );
            assert!(!server.pending_objects.contains(obj_dm_over_st));
            if !eager {
                assert!(server.pending_objects.contains(obj_st_over_dm));
            }

            move_viewer_and_tick(server, vm, 1, 5001, (42, 42, 2), (11, 11), true);
            assert!(
                server.clients[0].known_vis_ref(obj_st_over_dm).is_some(),
                "native see-through -> DM vis must materialize L3 object"
            );
            assert!(!server.pending_objects.contains(obj_st_over_dm));

            server.clients[0].out.to_vec()
        })
    }

    assert_eq!(run_case(false), run_case(true), "mixed DM vis + native see-through must match eager");
}

/// Part 2: view-scoped chunk materialization keeps far objects deferred,
/// matches eager wire output for everything visible, and enforces the exact
/// per-level `native_border_zs` gate without polluting `by_movable`.
#[test]
fn view_scoped_see_through_materializes_only_local_chunks_and_gates_borders() {
    #[derive(Debug, PartialEq, Eq)]
    struct ViewSnapshot {
        wire_bytes: Vec<u8>,
        frame_types: Vec<u16>,
        vis_remote_cells: Vec<(u16, u16, u16)>,
        held_coords_at_shore1: Vec<(u16, u16, u16, u8)>,
        held_coords_at_shore2: Vec<(u16, u16, u16, u8)>,
        shore1_materialized: usize,
        remaining_after_shore1: usize,
    }

    fn run_case(eager: bool, include_far: bool, serial: bool) -> ViewSnapshot {
        with_stacked_sea_vm(128, 128, 3, &[(3, 2), (2, 1)], |vm, fx, server| {
            server.capture_serial = serial;
            let tiles = vm.world.tiles.as_deref().unwrap();

            // Two distant sea pockets on z=3 and z=2:
            // Shore 1 around (20..26, 20..26); Shore 2 around (100..106, 100..106).
            // Inland rock around (64, 64) has NO see-through tiles.
            for &(bx, by) in &[(20u16, 20u16), (100u16, 100u16)] {
                for dy in 0..6 {
                    for dx in 0..6 {
                        tiles.reset_class(tile_id(bx + dx + 1, by + dy + 1, 3), fx.sea);
                        tiles.reset_class(tile_id(bx + dx + 1, by + dy + 1, 2), fx.water);
                    }
                }
            }

            let near_l2 = spawn_beacon_at(vm, fx.beacon_class, 22, 22, 1);
            let near_l3 = spawn_beacon_at(vm, fx.beacon_class, 22, 22, 0);
            let far_l2 = spawn_beacon_at(vm, fx.beacon_class, 102, 102, 1);
            let far_l3 = spawn_beacon_at(vm, fx.beacon_class, 102, 102, 0);
            let inland_l2 = spawn_beacon_at(vm, fx.beacon_class, 64, 64, 1);
            let inland_l3 = spawn_beacon_at(vm, fx.beacon_class, 64, 64, 0);
            let mut extra_far = Vec::new();
            for cy in 0..8u16 {
                for cx in 0..8u16 {
                    let x0 = cx * 16 + 8;
                    let y0 = cy * 16 + 8;
                    if (x0 < 40 && y0 < 40) || (x0 >= 88 && y0 >= 88) {
                        continue;
                    }
                    extra_far.push(spawn_beacon_at(vm, fx.beacon_class, x0, y0, 1));
                    extra_far.push(spawn_beacon_at(vm, fx.beacon_class, x0, y0, 0));
                }
            }
            place_beacon(server, vm, near_l2, eager);
            place_beacon(server, vm, near_l3, eager);
            if include_far {
                for &obj in &[far_l2, far_l3, inland_l2, inland_l3] {
                    place_beacon(server, vm, obj, eager);
                }
                for &obj in &extra_far {
                    place_beacon(server, vm, obj, eager);
                }
            }

            // Land inland at (64, 64, z0=2): uniform non-sea chunks -> 0 materializations.
            add_active_viewer(server, 1, 5001, (64, 64, 2), (11, 11));
            // Also keep an idle viewer on z0=0 at (5, 5, 0) to verify per-level border gating.
            add_active_viewer(server, 2, 5002, (5, 5, 0), (11, 11));
            server.test_native_st_materialized = 0;
            tick_vis(server, vm, serial);
            if !eager && include_far {
                assert_eq!(server.test_native_st_materialized, 0, "inland rock must materialize nothing");
                assert!(server.pending_objects.contains(inland_l2));
                assert!(server.pending_objects.contains(inland_l3));
            }
            server.clients[0].out.clear();

            // Move Client 1 to Shore 1 (22, 22, z0=2).
            server.test_native_st_materialized = 0;
            move_viewer_and_tick(server, vm, 1, 5001, (22, 22, 2), (11, 11), serial);
            let shore1_materialized = server.test_native_st_materialized;
            assert!(server.clients[0].known_vis_ref(near_l2).is_some());
            assert!(server.clients[0].known_vis_ref(near_l3).is_some());
            if !eager && include_far {
                assert!(server.pending_objects.contains(far_l2), "far Shore 2 L2 stays deferred");
                assert!(server.pending_objects.contains(far_l3), "far Shore 2 L3 stays deferred");
                assert!(server.pending_objects.contains(inland_l2), "inland L2 stays deferred");
                assert!(server.pending_objects.contains(inland_l3), "inland L3 stays deferred");
            }
            // Verify exact per-level border gate & zero by_movable pollution.
            assert!(server.vis.native_border_zs.contains_key(&2), "z=2 has active native borders");
            assert!(!server.vis.native_border_zs.contains_key(&0), "z=0 has no native borders");
            assert!(server.vis.by_movable.is_empty(), "synthetic borders must not populate by_movable");
            assert!(
                server.clients[1]
                    .visible_holders(&server.vis, server.world.as_ref())
                    .is_empty(),
                "viewer on z=0 must skip borders on z=2"
            );
            let snapshot_held = |server: &Server| -> Vec<(u16, u16, u16, u8)> {
                let w = server.world.as_ref().unwrap();
                let mut v: Vec<_> = server.clients[0]
                    .held_by_object
                    .keys()
                    .filter(|&&id| id < NATIVE_BORDER_BASE)
                    .filter_map(|&id| w.objects.get(id).map(|o| (o.x, o.y, o.z, o.kind)))
                    .collect();
                v.sort_unstable();
                v
            };
            let wire_bytes = server.clients[0].out.to_vec();
            let frame_types = sent_frames(&server.clients[0]).into_iter().map(|(t, _)| t).collect();
            let vis_remote_cells: Vec<_> = server.clients[0].vis_remote.keys().copied().collect();
            let held_coords_at_shore1 = snapshot_held(server);
            let remaining_after_shore1 = server.pending_objects.len();

            // Move Client 1 to Shore 2 (102, 102, z0=2): far objects materialize on the same step.
            move_viewer_and_tick(server, vm, 1, 5001, (102, 102, 2), (11, 11), serial);
            if include_far {
                assert!(server.clients[0].known_vis_ref(far_l2).is_some());
                assert!(server.clients[0].known_vis_ref(far_l3).is_some());
                if !eager {
                    assert!(!server.pending_objects.contains(far_l2));
                    assert!(!server.pending_objects.contains(far_l3));
                    assert!(server.pending_objects.contains(inland_l2), "inland L2 still stays deferred");
                }
            }
            let held_coords_at_shore2 = snapshot_held(server);

            ViewSnapshot {
                wire_bytes,
                frame_types,
                vis_remote_cells,
                held_coords_at_shore1,
                held_coords_at_shore2,
                shore1_materialized,
                remaining_after_shore1,
            }
        })
    }

    // Eager with all far objects placed (tests visible equivalence across both shores),
    // and eager with only Shore 1 objects placed (tests exact byte-for-byte equality on Shore 1).
    let eager_all_s = run_case(true, true, true);
    let eager_shore1_s = run_case(true, false, true);
    let def_s = run_case(false, true, true);
    let def_p = run_case(false, true, false);

    assert_eq!(def_s.wire_bytes, eager_shore1_s.wire_bytes, "Shore 1 deferred wire must match eager byte-for-byte");
    assert_eq!(def_s.wire_bytes, def_p.wire_bytes, "serial and parallel Shore 1 wire must match byte-for-byte");
    assert_eq!(def_s.frame_types, eager_all_s.frame_types, "frame sequence must match full-eager");
    assert_eq!(def_s.vis_remote_cells, eager_all_s.vis_remote_cells, "projected remote cells must match full-eager");
    assert_eq!(def_s.held_coords_at_shore1, eager_all_s.held_coords_at_shore1, "visible objects at Shore 1 must match full-eager");
    assert_eq!(def_s.held_coords_at_shore2, eager_all_s.held_coords_at_shore2, "visible objects at Shore 2 must match full-eager");
    assert_eq!(def_s.shore1_materialized, 2, "only the 2 local Shore 1 objects should materialize");
    assert_eq!(def_p.shore1_materialized, 2, "parallel run should materialize only the 2 local objects");
    assert!(def_s.remaining_after_shore1 >= 100 && def_p.remaining_after_shore1 >= 100, "far objects must stay deferred");
}

/// Part 1 + Part 2 work-counting test:
/// 1) 60 clients, none near a see-through tile, pending objects present ->
///    zero tile scans and zero materializations from `resolve_pending_native_see_through`.
/// 2) 60 walking clients on a sea level with far pending objects below ->
///    zero tile scans, zero materializations, and zero spurious DM vis client scans.
#[test]
fn sixty_clients_work_counting_off_sea_and_walking_on_sea() {
    with_stacked_sea_vm(128, 128, 4, &[(3, 2), (2, 1)], |vm, fx, server| {
        let tiles = vm.world.tiles.as_deref().unwrap();
        // Level z1=4 (z0=3) is an unrelated non-sea level (e.g., ship/ice planet).
        // Levels z1=3 -> z1=2 -> z1=1 (z0=2 -> z0=1 -> z0=0) form a tidal sea planet.
        // Put sea on z0=2 and water on z0=1 in two pockets: near (20..44, 20..44) and far (100..112, 100..112).
        for y0 in 20..44 {
            for x0 in 20..44 {
                tiles.reset_class(tile_id(x0 + 1, y0 + 1, 3), fx.sea);
                tiles.reset_class(tile_id(x0 + 1, y0 + 1, 2), fx.water);
            }
        }
        for y0 in 100..112 {
            for x0 in 100..112 {
                tiles.reset_class(tile_id(x0 + 1, y0 + 1, 3), fx.sea);
                tiles.reset_class(tile_id(x0 + 1, y0 + 1, 2), fx.water);
            }
        }

        // Seed pending objects on z0=1 and z0=0: some near the shore, many far away.
        let mut far_objs = Vec::new();
        for i in 0..40u16 {
            let x0 = 96 + (i % 10) * 2;
            let y0 = 96 + (i / 10) * 2;
            let o1 = spawn_beacon_at(vm, fx.beacon_class, x0, y0, 1);
            let o0 = spawn_beacon_at(vm, fx.beacon_class, x0, y0, 0);
            server.place_movable(vm, o1);
            server.place_movable(vm, o0);
            far_objs.push(o1);
            far_objs.push(o0);
        }
        let near_o1 = spawn_beacon_at(vm, fx.beacon_class, 28, 28, 1);
        let near_o0 = spawn_beacon_at(vm, fx.beacon_class, 28, 28, 0);
        server.place_movable(vm, near_o1);
        server.place_movable(vm, near_o0);

        // Phase 1: 60 clients — 30 on non-sea z0=3, 30 on inland uniform rock on z0=2
        // far from any sea tile (around x=64..84, y=64..84).
        let mut clients = Vec::with_capacity(60);
        for i in 0..60u16 {
            let conn = 100 + u64::from(i);
            let mob = 6000 + u32::from(i);
            let pos = if i < 30 {
                (16 + (i % 6) * 4, 16 + (i / 6) * 4, 3)
            } else {
                let k = i - 30;
                (64 + (k % 6) * 3, 64 + (k / 6) * 3, 2)
            };
            add_active_viewer(server, conn, mob, pos, (15, 15));
            clients.push((conn, mob, pos));
        }

        // Reset counters and run 4 ticks with resync_view + flush_vis_contents.
        server.test_native_st_tile_scans = 0;
        server.test_native_st_materialized = 0;
        server.test_vis_pending_client_scans = 0;
        server.test_vis_pending_view_scans = 0;
        for _ in 0..4 {
            server.begin_map_tick(vm);
            server.flush_vis_contents(vm);
            for &(conn, mob, pos) in &clients {
                server.resync_view(
                    vm,
                    conn,
                    ViewTarget {
                        mob,
                        eye: mob,
                        mob_mapped: true,
                        eye_perspective: false,
                        dir: 2,
                        pos: Some(pos),
                        view: (15, 15),
                    },
                );
            }
            server.finish_map_tick(vm);
        }
        assert_eq!(
            server.test_native_st_tile_scans, 0,
            "60 off-sea clients must perform zero see-through tile scans"
        );
        assert_eq!(
            server.test_native_st_materialized, 0,
            "60 off-sea clients must materialize zero objects via see-through"
        );
        assert!(server.pending_objects.contains(near_o1));
        assert!(server.pending_objects.contains(near_o0));
        assert!(far_objs.iter().all(|&id| server.pending_objects.contains(id)));

        // Phase 2: move all 60 clients onto the sea shore (24..38, 24..38, z0=2).
        // Tick 0 materializes the local shore objects while far objects stay pending.
        server.begin_map_tick(vm);
        for (i, &(conn, mob, _)) in clients.iter().enumerate() {
            let pos = (24 + (i as u16 % 10), 24 + (i as u16 / 10) * 2, 2);
            server.resync_view(
                vm,
                conn,
                ViewTarget {
                    mob,
                    eye: mob,
                    mob_mapped: true,
                    eye_perspective: false,
                    dir: 2,
                    pos: Some(pos),
                    view: (15, 15),
                },
            );
        }
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(!server.pending_objects.contains(near_o1));
        assert!(!server.pending_objects.contains(near_o0));
        assert!(
            far_objs.iter().all(|&id| server.pending_objects.contains(id)),
            "far objects must stay deferred while 60 clients are on the near shore"
        );

        // Now walk all 60 clients back and forth inside the already-materialized shore area
        // for 5 ticks while far objects remain pending below.
        server.test_native_st_tile_scans = 0;
        server.test_native_st_materialized = 0;
        server.test_vis_pending_client_scans = 0;
        server.test_vis_pending_view_scans = 0;
        for step in 0..5u16 {
            server.begin_map_tick(vm);
            for (i, &(conn, mob, _)) in clients.iter().enumerate() {
                let dx = step % 2;
                let dy = (step / 2) % 2;
                let pos = (24 + (i as u16 % 10) + dx, 24 + (i as u16 / 10) * 2 + dy, 2);
                server.resync_view(
                    vm,
                    conn,
                    ViewTarget {
                        mob,
                        eye: mob,
                        mob_mapped: true,
                        eye_perspective: false,
                        dir: 2,
                        pos: Some(pos),
                        view: (15, 15),
                    },
                );
            }
            server.flush_vis_contents(vm);
            server.finish_map_tick(vm);
        }
        assert_eq!(
            server.test_native_st_tile_scans, 0,
            "60 walking clients over materialized sea chunks must do zero tile scans"
        );
        assert_eq!(
            server.test_native_st_materialized, 0,
            "60 walking clients over materialized sea chunks must materialize zero objects"
        );
        assert_eq!(
            server.test_vis_pending_client_scans, 0,
            "pure native see-through updates must not trigger DM vis client scans"
        );
        assert_eq!(
            server.test_vis_pending_view_scans, 0,
            "pure native see-through updates must not trigger DM vis view scans"
        );
        assert!(far_objs.iter().all(|&id| server.pending_objects.contains(id)));

        // Phase 3: opaque-covered pending object inside the walking shore clients' cache_rect
        // (chunk cx=0, cy=1 at (15, 25, z0=1), underneath opaque rock at (15, 25, z0=2)), plus
        // an active DM movable vis_contents holder on z0=3 so `by_movable` is non-empty and
        // `has_pending_vis_edge` is true — matching the 60-client tidal shore walk.
        let opaque_under_shore = spawn_beacon_at(vm, fx.beacon_class, 15, 25, 1);
        server.place_movable(vm, opaque_under_shore);
        assert!(server.pending_objects.contains(opaque_under_shore));

        let dm_holder = spawn_beacon_at(vm, fx.beacon_class, 10, 10, 3);
        let dm_target = spawn_beacon_at(vm, fx.beacon_class, 118, 118, 0);
        server.place_movable(vm, dm_holder);
        server.place_movable(vm, dm_target);
        assert!(server.pending_objects.contains(dm_target));
        let vis_field = vm.special_list_ids()[4];
        {
            let frame = vm.standalone_frame(WORLD, 0);
            frame.set_cache(Val::object(dm_holder));
            let list_id = vm.lists().create(vec![Val::object(dm_target)], false);
            vm.vis_assign(&frame, &Var::Field(vis_field), Val { tag: 0x28, data: list_id })
                .unwrap();
        }

        // Warm the 4 shore pad positions once so dense_chunk_masks and resolved_views populate.
        for step in 0..4u16 {
            server.begin_map_tick(vm);
            for (i, &(conn, mob, _)) in clients.iter().enumerate() {
                let dx = step % 2;
                let dy = (step / 2) % 2;
                let pos = (24 + (i as u16 % 10) + dx, 24 + (i as u16 / 10) * 2 + dy, 2);
                server.resync_view(
                    vm,
                    conn,
                    ViewTarget {
                        mob,
                        eye: mob,
                        mob_mapped: true,
                        eye_perspective: false,
                        dir: 2,
                        pos: Some(pos),
                        view: (15, 15),
                    },
                );
            }
            server.flush_vis_contents(vm);
            server.finish_map_tick(vm);
        }
        assert!(
            server.pending_objects.contains(opaque_under_shore),
            "pending object under opaque sand inside shore cache_rect must stay deferred"
        );
        assert!(
            server.pending_objects.contains(dm_target),
            "unviewed DM movable holder on z0=3 must not materialize its target"
        );

        // Steady-state 60-client walk with opaque-covered pending chunks + active DM vis:
        // zero tile scans and zero materializations across 6 ticks.
        server.test_native_st_tile_scans = 0;
        server.test_native_st_materialized = 0;
        for step in 0..6u16 {
            server.begin_map_tick(vm);
            for (i, &(conn, mob, _)) in clients.iter().enumerate() {
                let dx = step % 2;
                let dy = (step / 2) % 2;
                let pos = (24 + (i as u16 % 10) + dx, 24 + (i as u16 / 10) * 2 + dy, 2);
                server.resync_view(
                    vm,
                    conn,
                    ViewTarget {
                        mob,
                        eye: mob,
                        mob_mapped: true,
                        eye_perspective: false,
                        dir: 2,
                        pos: Some(pos),
                        view: (15, 15),
                    },
                );
            }
            server.flush_vis_contents(vm);
            server.finish_map_tick(vm);
        }
        assert_eq!(
            server.test_native_st_tile_scans, 0,
            "60 walking shore clients with opaque-covered pending chunks must do zero tile scans in steady state"
        );
        assert_eq!(
            server.test_native_st_materialized, 0,
            "60 walking shore clients must materialize zero objects in steady state"
        );
        assert!(server.pending_objects.contains(opaque_under_shore));

        // Non-see-through turf edits (e.g. resident planet / ship ChangeTurf) must not bump
        // `see_through.generation()` or invalidate chunk/view caches.
        let gen_before_non_st = tiles.see_through.generation();
        let reef = vm.text_to_path("/turf/open/reef").data;
        tiles.set_class(tile_id(10, 10, 4), vm.world.default_turf);
        tiles.set_class(tile_id(10, 10, 4), reef);
        assert_eq!(
            tiles.see_through.generation(),
            gen_before_non_st,
            "non-see-through turf class changes must not bump see_through generation"
        );

        // Shallow-water L1 over opaque-seafloor L2 with pending L3 object beneath (chunk cx=3, cy=1):
        // after chunk ring caches warm, stepping onto unseen view rects over shallow water does
        // zero tile scans and keeps L3 deferred until L2 becomes see-through.
        for y0 in 20..32u16 {
            for x0 in 48..60u16 {
                tiles.reset_class(tile_id(x0 + 1, y0 + 1, 3), fx.sea);
            }
        }
        let l3_under_opaque_l2 = spawn_beacon_at(vm, fx.beacon_class, 52, 24, 0);
        server.place_movable(vm, l3_under_opaque_l2);
        assert!(server.pending_objects.contains(l3_under_opaque_l2));
        // Warm chunk_has_st_ring on L1 and L2 for chunk (3, 1) with one client at (52, 24, 2).
        server.begin_map_tick(vm);
        server.resync_view(
            vm,
            clients[0].0,
            ViewTarget {
                mob: clients[0].1,
                eye: clients[0].1,
                mob_mapped: true,
                eye_perspective: false,
                dir: 2,
                pos: Some((52, 24, 2)),
                view: (15, 15),
            },
        );
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(
            server.pending_objects.contains(l3_under_opaque_l2),
            "L3 object beneath opaque L2 seafloor must stay deferred"
        );
        // Step onto fresh, never-cached view rects over the same shallow-water / opaque-L2 chunk:
        // chunk_has_st_ring(L2, 3, 1) == false must short-circuit with zero tile scans.
        server.test_native_st_tile_scans = 0;
        server.test_native_st_materialized = 0;
        for step in 1..=4u16 {
            server.begin_map_tick(vm);
            server.resync_view(
                vm,
                clients[0].0,
                ViewTarget {
                    mob: clients[0].1,
                    eye: clients[0].1,
                    mob_mapped: true,
                    eye_perspective: false,
                    dir: 2,
                    pos: Some((52 + step, 24, 2)),
                    view: (15, 15),
                },
            );
            server.flush_vis_contents(vm);
            server.finish_map_tick(vm);
        }
        assert_eq!(
            server.test_native_st_tile_scans, 0,
            "unseen steps over shallow L1 / opaque L2 seafloor must do zero tile scans"
        );
        assert_eq!(server.test_native_st_materialized, 0);
        assert!(server.pending_objects.contains(l3_under_opaque_l2));
        // Opening a deep-water tile on L2 at (52, 24) bumps st_gen and materializes L3.
        tiles.set_class(tile_id(52 + 1, 24 + 1, 2), fx.water);
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(
            !server.pending_objects.contains(l3_under_opaque_l2),
            "flipping L2 seafloor to deep water must invalidate chunk_has_st_ring and materialize L3"
        );
        // Return client 0 to (24, 24, 2) so its cache_rect covers (16, 26) for invalidation 2.
        server.begin_map_tick(vm);
        server.resync_view(
            vm,
            clients[0].0,
            ViewTarget {
                mob: clients[0].1,
                eye: clients[0].1,
                mob_mapped: true,
                eye_perspective: false,
                dir: 2,
                pos: Some((24, 24, 2)),
                view: (15, 15),
            },
        );
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);

        // A movable on L2 beneath sea with a non-pending leaf vis_contents overlay
        // (e.g. a fish/prop glow) must not force check_dm_vis or cause tile scans;
        // once a pending target is added to its vis_contents, it must materialize.
        let fish_on_l2 = spawn_beacon_at(vm, fx.beacon_class, 28, 28, 1);
        let fish_glow = spawn_beacon_at(vm, fx.beacon_class, 28, 28, 1);
        let pending_via_fish = spawn_beacon_at(vm, fx.beacon_class, 114, 114, 0);
        server.place_movable(vm, fish_on_l2);
        server.place_movable(vm, fish_glow);
        server.place_movable(vm, pending_via_fish);
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(!server.pending_objects.contains(fish_on_l2));
        assert!(!server.pending_objects.contains(fish_glow));
        assert!(server.pending_objects.contains(pending_via_fish));
        {
            let frame = vm.standalone_frame(WORLD, 0);
            frame.set_cache(Val::object(fish_on_l2));
            let list_id = vm.lists().create(vec![Val::object(fish_glow)], false);
            vm.vis_assign(&frame, &Var::Field(vis_field), Val { tag: 0x28, data: list_id })
                .unwrap();
        }
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(server.pending_objects.contains(pending_via_fish));
        server.test_native_st_tile_scans = 0;
        server.test_native_st_materialized = 0;
        for step in 0..3u16 {
            server.begin_map_tick(vm);
            for (i, &(conn, mob, _)) in clients.iter().enumerate() {
                let dx = step % 2;
                let pos = (24 + (i as u16 % 10) + dx, 24 + (i as u16 / 10) * 2, 2);
                server.resync_view(
                    vm,
                    conn,
                    ViewTarget {
                        mob,
                        eye: mob,
                        mob_mapped: true,
                        eye_perspective: false,
                        dir: 2,
                        pos: Some(pos),
                        view: (15, 15),
                    },
                );
            }
            server.flush_vis_contents(vm);
            server.finish_map_tick(vm);
        }
        assert_eq!(
            server.test_native_st_tile_scans, 0,
            "non-pending leaf vis_contents overlay under sea must not force tile scans"
        );
        assert_eq!(server.test_native_st_materialized, 0);
        {
            let frame = vm.standalone_frame(WORLD, 0);
            frame.set_cache(Val::object(fish_on_l2));
            let list_id = vm
                .lists()
                .create(vec![Val::object(fish_glow), Val::object(pending_via_fish)], false);
            vm.vis_assign(&frame, &Var::Field(vis_field), Val { tag: 0x28, data: list_id })
                .unwrap();
        }
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(
            !server.pending_objects.contains(pending_via_fish),
            "adding a pending target to an L2 movable's vis_contents must materialize it"
        );

        // Cache invalidation 1: newly deferred pending object under an already-resolved sea tile.
        let fresh_under_sea = spawn_beacon_at(vm, fx.beacon_class, 30, 30, 1);
        server.place_movable(vm, fresh_under_sea);
        assert!(server.pending_objects.contains(fresh_under_sea));
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(
            !server.pending_objects.contains(fresh_under_sea),
            "newly deferred object under sea must invalidate resolved_views and materialize"
        );

        // Cache invalidation 2: flipping an opaque L1 tile to see-through materializes the
        // opaque-covered L2 object beneath it on the next tick.
        tiles.set_class(tile_id(16, 26, 3), fx.sea);
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(
            !server.pending_objects.contains(opaque_under_shore),
            "flipping opaque tile to see-through must invalidate chunk/view caches and materialize object below"
        );

        // Cache invalidation 3: moving the DM movable vis_contents holder onto z0=1 beneath sea
        // must invalidate dm_vis_movable_epoch_by_z[1] and materialize its pending target.
        set_loc(
            &vm.standalone_frame(WORLD, 0),
            dm_holder,
            Val::object(tile_id(31, 31, 2)),
        );
        server.place_movable(vm, dm_holder);
        server.begin_map_tick(vm);
        server.flush_vis_contents(vm);
        server.finish_map_tick(vm);
        assert!(
            !server.pending_objects.contains(dm_target),
            "moving DM vis_contents movable holder under sea must materialize its pending target"
        );
    });
}
