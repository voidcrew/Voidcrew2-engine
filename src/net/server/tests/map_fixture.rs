//! Replay at the send queue. Each checkpoint is before any socket write.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use serde_json::{json, Value};

fn cache(c: &MapLink) -> String {
    format!("{:?}", (
        (&c.view, &c.view_sent, c.cache, c.cache_centre, c.vision_sent, c.view_origin_sent),
        (c.player_x, c.player_y, c.player_z, c.player_dir, c.self_mob, c.self_rec,
         c.self_record_sent, c.self_bare_pending, c.perspective_sent, c.vm_bound),
        (c.held.iter().collect::<BTreeMap<_,_>>(), c.held_by_object.iter().collect::<BTreeMap<_,_>>(),
         c.image_children.iter().collect::<BTreeMap<_,_>>(), c.vis_sent.iter().collect::<BTreeMap<_,_>>()),
        (c.vis_required.iter().collect::<BTreeSet<_>>(), c.vis_touched.iter().collect::<BTreeSet<_>>(),
         c.areas_bound.iter().collect::<BTreeSet<_>>(), c.sent_appids.iter().collect::<BTreeSet<_>>()),
        (&c.anim_pending, c.vis_full, c.vis_cache_seen, &c.hud, c.hud_sent, c.hud_fingerprint),
        (c.identity_mob, c.identity_appid, &c.identity_body, c.sent_refresh, c.res_sent, c.res_listed),
        (c.skin_sent, &c.pending_ui, c.pending_ui_bytes, c.pending_ui_dropped),
    ))
}

struct Capture(Vec<Value>);
impl Capture {
    fn checkpoint(&mut self, label: &str, server: &mut Server) {
        for c in &mut server.clients {
            self.0.push(json!({"pass":label, "connection":c.conn_id,
                "bytes":hex_dump(&c.out), "cache":cache(c)}));
            c.out.clear();
        }
    }
}

fn fixture(vm: &mut Vm<'_>, clients: usize, workers: Option<usize>) -> (Capture, Duration) {
    let config = ServerConfig { listen:"127.0.0.1:0".parse().unwrap(), ..Default::default() };
    let mut server = Server::bind(config).unwrap();
    let mut world = crate::net::wire::capture_world_for_tests();
    world.resize_grid(80, 48, 2);
    world.appids.reserve_boot(0..16);
    for id in 0u32..16 {
        world.set_appearance_body(id, [id.to_le_bytes().as_slice(), &[id as u8]].concat());
    }
    world.refs.assign(Table::Obj, 1, 0, 1);
    let mut ids = vec![];
    for id in 100..356 {
        let (reference, key) = world.refs.ensure(Table::Obj, id);
        let mut o = vis_obj(id, reference, key);
        o.appid = 3;
        o.x = 12 + (id % 23) as u16;
        o.y = 9 + (id % 15) as u16;
        world.objects.insert(o);
        ids.push(id);
    }
    server.set_world(world);
    for i in 0..clients {
        let (mut c, _peer) = loopback_client();
        c.conn_id = 20 + i as u64;
        c.key = Some(0x10203040 + i as u32);
        c.phase = Phase::Active;
        c.sent_refresh = clients < 3 || i != 2;
        c.skin_sent = i != 2;
        c.res_listed = true;
        c.self_mob = Some(800 + i as u32);
        c.player_x = 21 + (i % 3) as u16;
        c.player_y = 17;
        c.hud = Some(WireHud::default());
        c.send(S2C_OUTPUT, b"preceding UI");
        server.clients.push(c);
    }
    if let Some(n) = workers { vm.engine.jobs = crate::engine::jobs::JobSystem::new(n); }
    let mut capture = Capture(Vec::new());
    let mut total = Duration::ZERO;
    for pass in 0..4 {
        let started = Instant::now();
        // BEGIN PREPARED MAP PASS
        if pass == 0 {
            let id = vm.icon_store.cache_resource(String::new(), vec![7, 0, 9]).data;
            assert_eq!(vm.icon_store.client_ordinal(id), None);
            server.declare_vm_resources(vm);
            assert!(vm.icon_store.client_ordinal(id).is_some());
            let hud = WireHud { placements: vec![super::super::super::wire::WireHudPlacement {
                object_id:777, ref_id:888, key:1, ver:1, appid:11, kind:2, icon:0,
            }], appearances:vec![(11, vec![11,0,0,0,99])] };
            server.update_client_hud(20, hud);
            server.vis.set(777, Some(vis_movable_holder(777, &[102, 103])));
            server.vis_scanned = true;
        } else if pass == 1 {
            server.apply_deleted_mutation(100);
            let w = server.world.as_mut().unwrap();
            let (r,k) = w.refs.ensure(Table::Obj, 450);
            let mut o = vis_obj(450,r,k);
            o.x = 21; o.y = 17; o.appid = 3;
            w.objects.insert(o);
            w.objects.update(101, |o| o.x = 65);
            server.changed_objects.extend([450,101]);
            server.teleport_own_mob(800, (35,17,0), true);
            for tag in [41, 42, 43] {
                let w = server.world.as_mut().unwrap();
                let (id, body, reused) = w.intern_appearance(vec![0,0,0,0,tag]);
                if tag > 41 { assert!(reused); }
                if reused { server.invalidate_appid(id); }
                server.set_player_identity(20,800,id,&body);
                server.world.as_mut().unwrap().release_appearance(id);
            }
        } else if pass == 2 {
            server.teleport_own_mob(800,(25,15,1),true);
            server.vis.set(777, None);
        }
        server.changed_objects.extend_from_slice(&ids);
        server.flush_object_deltas();
        server.flush_vis_contents(vm);
        for i in 0..clients {
            let c = &server.clients[i];
            let target = ViewTarget { mob:800+i as u32, eye:800+i as u32,
                mob_mapped:true, eye_perspective:pass == 2, dir:2,
                pos:Some((if pass == 3 {22} else {c.player_x}, c.player_y, c.player_z)), view:(15,15) };
            server.resync_view(vm,20+i as u64,target);
        }
        // END PREPARED MAP PASS
        total += started.elapsed();
        capture.checkpoint(&format!("map-{pass}"), &mut server);
        if pass == 0 {
            use crate::net::images::{Out, WireImage};
            let child = server.world.as_ref().unwrap().objects.get(104).unwrap().clone();
            server.pending_image_frames.push(PendingImageFrame {order:20,conn:20,
                frame:Out::Create { image:WireImage {object:900,image_id:13,appid:5,loc_kind:7,
                    loc_id:0, vis:vec![(2,child.reference)]},flush:vec![]},
                children:vec![child],retracted:vec![] });
            server.send_animation_frames_with(vec![anim_input(104,&[(1,b"F",b"G")])],
                9.5,10.0,&HashMap::new());
            server.flush_image_frames();
        }
        if pass == 2 && clients >= 3 { server.clients[2].skin_installed(); }
        for c in &mut server.clients { c.send(S2C_OUTPUT, &[pass]); }
        capture.checkpoint(&format!("outbound-{pass}"), &mut server);
    }
    (capture,total)
}

#[test]
fn recorded_map_streams() {
    crate::runtime::with_test_vm(|vm| {
        let (serial, _) = fixture(vm,3,None);
        if let Ok(path) = std::env::var("RD_MAP_ORACLE_OUT") {
            std::fs::write(path, serde_json::to_vec(&serial.0).unwrap()).unwrap();
        }
    });
}
