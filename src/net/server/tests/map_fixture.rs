//! Replay at the send queue. Each checkpoint is before any socket write.
use super::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

mod level_lighting;
mod see_through;

struct Capture(Vec<Value>);
impl Capture {
    fn checkpoint(&mut self, label: &str, server: &mut Server) {
        for c in &mut server.clients {
            self.0.push(json!({"pass":label, "connection":c.conn_id,
                "bytes":hex_dump(&c.out.to_vec()), "cache":c.cache_state()}));
            c.out.clear();
        }
    }
}

type Checkpoints = Arc<std::sync::Mutex<BTreeMap<u64, Value>>>;

fn mark(server: &mut Server, pass: usize) -> Checkpoints {
    let result = Checkpoints::default();
    for c in &mut server.clients {
        let result = result.clone();
        c.publish(move |link| {
            let row = json!({"pass":format!("map-{pass}"),"connection":link.conn_id,
                "bytes":hex_dump(&link.out.to_vec()),"cache":link.cache_state()});
            result.lock().unwrap().insert(link.conn_id, row);
            link.out.clear();
        });
    }
    result
}

fn fixture(
    vm: &mut Vm<'_>,
    clients: usize,
    workers: Option<usize>,
    checkpoints: bool,
) -> (Capture, [Duration; 4]) {
    let config = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    };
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
    if checkpoints
        && clients == 3
        && matches!(workers, None | Some(8))
        && let Some(root) = std::env::var_os("RD_MAP_FIXTURE_CAPTURE_ROOT")
    {
        let dir =
            std::path::PathBuf::from(root).join(if workers.is_some() { "split" } else { "serial" });
        std::fs::create_dir_all(&dir).unwrap();
        server.capture_dir = Some(dir);
    }
    for i in 0..clients {
        let (mut c, _peer) = loopback_client();
        c.conn_id = 20 + i as u64;
        if let Some(dir) = &server.capture_dir {
            c.capture = Some(super::super::capture::Capture::open(dir, c.conn_id).unwrap());
        }
        c.key = Some(0x10203040 + i as u32);
        c.phase = Phase::Active;
        c.sent_refresh = clients < 3 || i != 2;
        if c.sent_refresh {
            // No world burst here; it would have announced the view every pass asks for.
            c.assume_bounds(server.world.as_ref().unwrap(), Viewport::from_view(15, 15));
        }
        c.skin_sent = i != 2;
        c.res_listed = true;
        c.self_mob = Some(800 + i as u32);
        c.player_x = 21 + (i % 3) as u16;
        c.player_y = 17;
        c.set_hud(Arc::new(WireHud::default()));
        c.send(S2C_OUTPUT, b"preceding UI");
        server.clients.push(c);
    }
    if let Some(n) = workers {
        vm.engine.jobs = crate::engine::jobs::JobSystem::new(n);
    }
    let mut capture = Capture(Vec::new());
    let mut elapsed = [Duration::ZERO; 4];
    for (pass, duration) in elapsed.iter_mut().enumerate() {
        let started = Instant::now();
        if workers.is_some() {
            server.begin_map_tick(vm);
        } else {
            server.map_checkpoint("tick-start", vm);
        }
        if pass == 0 {
            let id = vm
                .icon_store
                .cache_resource(String::new(), vec![7, 0, 9])
                .data;
            assert_eq!(vm.icon_store.client_ordinal(id), None);
            server.declare_vm_resources(vm);
            assert!(vm.icon_store.client_ordinal(id).is_some());
            let hud = WireHud {
                placements: vec![super::super::super::wire::WireHudPlacement {
                    object_id: 777,
                    ref_id: 888,
                    key: 1,
                    ver: 1,
                    appid: 11,
                    kind: 2,
                    icon: 0,
                }],
                appearances: vec![(11, vec![11, 0, 0, 0, 99])],
            };
            server.update_client_hud(20, hud);
            server
                .vis
                .set(777, Some(vis_movable_holder(777, &[102, 103])));
            server.vis_scanned = true;
        } else if pass == 1 {
            let prior = server
                .world
                .as_ref()
                .unwrap()
                .refs
                .get(Table::Obj, 100)
                .unwrap();
            server.apply_deleted_mutation(100);
            let w = server.world.as_mut().unwrap();
            let (r, k) = w.refs.ensure(Table::Obj, 450);
            assert_eq!(prior.0, r);
            assert_ne!(prior.1, k);
            let mut o = vis_obj(450, r, k);
            o.x = 21;
            o.y = 17;
            o.appid = 3;
            w.objects.insert(o);
            w.objects.update(101, |o| o.x = 65);
            server.changed_objects.extend([450, 101]);
            server.teleport_own_mob(800, (35, 17, 0), true);
            for tag in [41, 42, 43] {
                let w = server.world.as_mut().unwrap();
                let (id, body, reused) = w.intern_appearance(vec![0, 0, 0, 0, tag]);
                if tag > 41 {
                    assert!(reused);
                }
                if reused {
                    server.invalidate_appid(id);
                }
                server.set_player_identity(20, 800, id, &body);
                server.world.as_mut().unwrap().release_appearance(id);
            }
        } else if pass == 2 {
            server.teleport_own_mob(800, (25, 15, 1), true);
            server.vis.set(777, None);
        }
        server.changed_objects.extend_from_slice(&ids);
        server.flush_object_deltas();
        server.flush_vis_contents(vm);
        for i in 0..clients {
            let c = &server.clients[i];
            let target = ViewTarget {
                mob: 800 + i as u32,
                eye: 800 + i as u32,
                mob_mapped: true,
                eye_perspective: pass == 2,
                dir: 2,
                pos: Some((
                    if pass == 3 { 22 } else { c.player_x },
                    c.player_y,
                    c.player_z,
                )),
                view: (15, 15),
            };
            server.resync_view(vm, 20 + i as u64, target);
        }
        server.map_checkpoint("map", vm);
        let middle = checkpoints.then(|| mark(&mut server, pass));
        if pass == 0 {
            use crate::net::images::{Out, WireImage};
            let child = server
                .world
                .as_ref()
                .unwrap()
                .objects
                .get(104)
                .unwrap()
                .clone();
            server.pending_image_frames.push(PendingImageFrame {
                added_at: None,
                order: 20,
                conn: 20,
                frame: Out::Create {
                    image: WireImage {
                        object: 900,
                        image_id: 13,
                        appid: 5,
                        loc_kind: 7,
                        loc_id: 0,
                        vis: vec![(2, child.reference)],
                    },
                    flush: vec![],
                },
                children: vec![child],
                retracted: None,
            });
            server.send_animation_frames_with(
                vec![anim_input(104, &[(1, b"F", b"G")])],
                9.5,
                10.0,
                &HashMap::new(),
            );
            server.flush_image_frames(9.5);
        }
        if pass == 2 && clients >= 3 {
            server.clients[2].publish(|link| {
                link.mark_skin_installed();
                let mut pending = std::mem::take(&mut link.pending_ui).into_iter();
                assert!(link.release_frames_until_file(&mut pending).is_none());
            });
        }
        for c in &mut server.clients {
            c.send(S2C_OUTPUT, &[pass as u8]);
        }
        server.map_checkpoint("outbound", vm);
        if workers.is_some() {
            server.finish_map_tick(vm);
        }
        *duration = started.elapsed();
        if let Some(middle) = middle {
            capture
                .0
                .extend(std::mem::take(&mut *middle.lock().unwrap()).into_values());
        }
        capture.checkpoint(&format!("outbound-{pass}"), &mut server);
    }
    (capture, elapsed)
}

fn verify(expected: &[Value], actual: &[Value]) {
    assert_eq!(expected.len(), actual.len(), "publication count");
    let mut offsets = BTreeMap::new();
    for (e, a) in expected.iter().zip(actual) {
        let (conn, pass) = (
            e["connection"].as_u64().unwrap(),
            e["pass"].as_str().unwrap(),
        );
        let offset = offsets.entry(conn).or_insert(0);
        assert_eq!(
            (&e["connection"], &e["pass"]),
            (&a["connection"], &a["pass"])
        );
        let parse = |row: &Value| {
            row["bytes"]
                .as_str()
                .unwrap()
                .split_ascii_whitespace()
                .map(|s| u8::from_str_radix(s, 16).unwrap())
                .collect::<Vec<_>>()
        };
        let (left, right) = (parse(e), parse(a));
        if left != right {
            let diff = left
                .iter()
                .zip(&right)
                .position(|(a, b)| a != b)
                .unwrap_or(left.len().min(right.len()));
            let typ = |bytes: &[u8]| {
                let mut pos = 0;
                while let Some((frame, n)) = crate::net::frame::parse_frame(&bytes[pos..]).unwrap()
                {
                    if pos + n > diff {
                        return format!("{:#06x}", frame.typ);
                    }
                    pos += n;
                }
                "end of pass".into()
            };
            panic!(
                "connection {conn} pass {pass} stream byte {} (pass byte {diff}) expected {} got {}",
                *offset + diff,
                typ(&left),
                typ(&right)
            );
        }
        *offset += left.len();
        assert_eq!(
            e["cache"], a["cache"],
            "connection {conn} pass {pass} cache at byte {offset}"
        );
    }
}

fn run(clients: usize, workers: Option<usize>, checkpoints: bool) -> (Capture, [Duration; 4]) {
    let mut result = None;
    crate::runtime::with_test_vm(|vm| result = Some(fixture(vm, clients, workers, checkpoints)));
    result.unwrap()
}

#[test]
fn recorded_map_streams() {
    let (serial, _) = run(3, None, true);
    // Digest of each complete queue stream captured before splitting the sender.
    // The two teleports of mob 800 retain their eye word (zero), and 0x003b
    // client_config reports local=0/0 for guest loopback links as stock DD does.
    // Checkpoint digests include `ClientView`'s Debug representation, which now
    // records per-side overscan `margin: [u16; 4]`, and the link state's record of the
    // view its last `0x003e` announced (`bounds_sent`); the stream digests did not change
    // when that record was added.
    use sha1::{Digest, Sha1};
    let expected = [
        (
            20,
            "0b119afc52b6d49da68503da3d483fee8ea56afa",
            "c22364a76dbeaeba65c1cfe026708cb1a6538954",
        ),
        (
            21,
            "f06f10622dab7bd9811310fcb5e271eb0feab6fc",
            "8cfe9629cb2271224c281a341e41df52ca1051db",
        ),
        (
            22,
            "09ae67b4e6acacf2714c3b88b87c5fe34aa3227f",
            "32dd39821407e69f14de644255b0edb3eda8d725",
        ),
    ];
    let mut recorded = Vec::new();
    for (id, _, _) in expected {
        let mut stream = Sha1::new();
        let mut checkpoints = Sha1::new();
        for row in serial.0.iter().filter(|row| row["connection"] == id) {
            let bytes: Vec<_> = row["bytes"]
                .as_str()
                .unwrap()
                .split_whitespace()
                .map(|s| u8::from_str_radix(s, 16).unwrap())
                .collect();
            checkpoints.update(row["pass"].as_str().unwrap().as_bytes());
            checkpoints.update([0]);
            checkpoints.update((bytes.len() as u64).to_le_bytes());
            checkpoints.update(row["cache"].as_str().unwrap().as_bytes());
            checkpoints.update([0]);
            stream.update(bytes);
        }
        recorded.push((id, format!("{:x}", stream.finalize()), format!("{:x}", checkpoints.finalize())));
    }
    // One comparison, so a deliberate change shows every new digest in a single run.
    let expected: Vec<_> = expected.iter().map(|&(id, stream, checkpoints)| (id, stream.to_owned(), checkpoints.to_owned())).collect();
    assert_eq!(recorded, expected, "legacy serial (connection, stream digest, checkpoints digest)");
    if let Ok(path) = std::env::var("RD_MAP_ORACLE") {
        let prior: Vec<Value> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        verify(&prior, &serial.0);
    }
    for n in [0, 1, 8] {
        let (recording, _) = run(3, Some(n), true);
        verify(&serial.0, &recording.0);
        if n == 8
            && let Ok(path) = std::env::var("RD_MAP_FIXTURE_OUT")
        {
            std::fs::write(path, serde_json::to_vec(&recording.0).unwrap()).unwrap();
        }
    }
    // Verify the serial map regression fixture stays below the per-link queue cap.
    let mut max_pass_bytes = 0usize;
    let mut totals: BTreeMap<u64, usize> = BTreeMap::new();
    for row in &serial.0 {
        let conn = row["connection"].as_u64().unwrap();
        let len = row["bytes"].as_str().unwrap().split_ascii_whitespace().count();
        max_pass_bytes = max_pass_bytes.max(len);
        *totals.entry(conn).or_default() += len;
    }
    let max_total_bytes = totals.values().copied().max().unwrap_or(0);
    assert!(
        max_pass_bytes < 64 * 1024,
        "peak single-pass map fixture bytes {max_pass_bytes} should stay far below 8 MiB cap"
    );
    assert!(
        max_total_bytes < 128 * 1024,
        "cumulative 4-pass map fixture bytes {max_total_bytes} should stay far below 8 MiB cap"
    );
}

#[test]
fn map_pass_single_observations() {
    if std::env::var_os("RD_MAP_TIMINGS").is_none() {
        return;
    }
    for clients in [1, 8, 32] {
        let (reference, serial) = run(clients, None, false);
        let (split, parallel) = run(clients, Some(8), false);
        verify(&reference.0, &split.0);
        println!(
            "map fixture {clients} clients serial_us={:?} split_8_us={:?}",
            serial.map(|d| d.as_micros()),
            parallel.map(|d| d.as_micros())
        );
    }
}

/// Exercise the normal VM journal, including the build that discovers an
/// undeclared icon, the second declaration/drain, and an observer at a reply.
#[test]
fn tick_journal_rebuilds_a_missed_icon_before_the_prompt_barrier() {
    let mut reference: Option<Vec<Value>> = None;
    for workers in [None, Some(0), Some(1), Some(8)] {
        crate::runtime::with_test_vm(|vm| {
            if let Some(n) = workers {
                vm.engine.jobs = crate::engine::jobs::JobSystem::new(n);
            }
            let mut server = Server::bind(ServerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                ..Default::default()
            })
            .unwrap();
            let mut scene = crate::net::wire::capture_world_for_tests();
            let icon = vm
                .icon_store
                .cache_resource(String::new(), vec![1, 3, 1, 2]);
            let field = vm.strings.iter().position(|s| s == "icon").unwrap() as u32;
            let obj = vm.heap().alloc(4, &[(field, icon)]);
            scene.objects.insert(vis_obj(obj, 44, 5));
            server.set_world(scene);
            for id in [31, 32] {
                let (mut c, _) = loopback_client();
                c.conn_id = id;
                c.key = Some(12345);
                c.phase = Phase::Active;
                c.sent_refresh = true;
                c.res_listed = true;
                c.player_x = 1;
                c.player_y = 1;
                server.clients.push(c);
            }
            vm.world.journal_enabled.set(true);
            vm.world.note_mutation(MapMutation::Visual(obj));
            if workers.is_some() {
                server.begin_map_tick(vm);
            }
            crate::refresh_client_huds(vm, &mut server, &[]);
            crate::flush_map_mutations(&mut server, vm, &[]);
            crate::sync_client_views(vm, &mut server, &[]);
            server.prompt_replies.push(PromptReply {
                id: 971,
                answer: PromptAnswer::Null,
            });
            crate::publish_outbound(&mut server, vm, workers.is_some());
            assert_eq!(vm.icon_store.missed_ordinals(), 1);
            assert!(vm.take_map_mutations().is_empty());
            let ordinal = vm.icon_store.client_ordinal(icon.data).unwrap();
            for c in &server.clients {
                assert!(c.plan.is_none());
                let appid = c.held[&(Table::Obj, 44)].appid;
                let body = server
                    .world
                    .as_ref()
                    .unwrap()
                    .appearance_body(appid)
                    .unwrap();
                assert_eq!(appearance_icon(body), ordinal);
                let mut reader = FrameReader::new();
                reader.feed(&c.out.to_vec());
                assert_eq!(reader.next().unwrap().unwrap().typ, S2C_RESLIST);
                assert_eq!(reader.next().unwrap().unwrap().typ, S2C_APPEARANCE);
            }
            let mut recording = Capture(Vec::new());
            recording.checkpoint("after-prompt", &mut server);
            if let Some(prior) = &reference {
                verify(prior, &recording.0);
            } else {
                reference = Some(recording.0);
            }
        });
    }
}
