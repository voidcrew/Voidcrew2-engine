//! A view size is announced before the first grid built for it.
//!
//! `0x003e` tells the client the size of its map window and view; the `0x0061` and
//! `0x0020` that follow are grids of exactly that footprint, and a client sent a grid of
//! another size cannot read it. A mob bind, a self reference change and a replacement
//! snapshot all forget the last sent view to force a refresh. None of them may lose the
//! announcement when `client.view` changes in the same view sync.
use super::*;

const OLD_VIEW: (u16, u16) = (15, 15);
const NEW_VIEW: (u16, u16) = (19, 15);
const HERE: (u16, u16, u16) = (80, 60, 0);
const THERE: (u16, u16, u16) = (40, 30, 0);
const UPSTAIRS: (u16, u16, u16) = (80, 60, 1);

/// Where a view sync runs. A sync after a client's reply or command has no map tick open
/// and encodes at once. A tick's sync publishes to the link's plan and the workers encode
/// on the real link, so the record of what was announced has to be right there too.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pass {
    BetweenTicks,
    SerialMapTick,
    MapTick,
}

fn world() -> WireWorld {
    let mut world = crate::net::wire::capture_world_for_tests();
    world.width = 160;
    world.height = 120;
    world.depth = 2;
    let cells = usize::from(world.width) * usize::from(world.height);
    world.turf_ids = vec![vec![1; cells]; 2].into();
    world.turf_appids = vec![vec![2; cells]; 2].into();
    world.turf_area_index = vec![vec![0; cells]; 2].into();
    world
}

fn target(mob: u32, pos: (u16, u16, u16), view: (u16, u16)) -> ViewTarget {
    ViewTarget { mob, eye: mob, pos: Some(pos), dir: 2, view, eye_perspective: false, mob_mapped: true }
}

fn words(body: &[u8]) -> Vec<u16> {
    body.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect()
}

/// The second-form `0x003e` words for a view diameter, in the test world.
fn bounds(view: (u16, u16)) -> Vec<u16> {
    words(&world().bounds_body_with(true, Viewport::from_view(view.0, view.1)))
}

/// Cells announced by a `0x003e`: the window or cache, clipped to the world.
fn footprint(told: &[u16]) -> usize {
    usize::from(told[2].min(told[0])) * usize::from(told[3].min(told[1]))
}

/// Count the cells of a run-length grid: an id is one cell, and a repeat marker
/// (`0xffffffff`, n) is n + 1 more of it. Stops after `limit` cells; returns the cells
/// and the bytes they took.
fn grid_cells(body: &[u8], limit: usize) -> (usize, usize) {
    let (mut cells, mut at) = (0, 0);
    while cells < limit && at + 4 <= body.len() {
        if body[at..at + 4] == [0xff; 4] {
            cells += usize::from(body[at + 4]) + 1;
            at += 5;
        } else {
            cells += 1;
            at += 4;
        }
    }
    (cells, at)
}

/// Walk a link's frames in order: every map grid and turf grid must have the footprint
/// of the `0x003e` before it. `told` is the announcement in force at the first frame;
/// the one in force after the last is returned.
fn assert_grids_announced(frames: &[(u16, Vec<u8>)], mut told: Vec<u16>, pass: Pass) -> Vec<u16> {
    for (n, (typ, body)) in frames.iter().enumerate() {
        match *typ {
            S2C_BOUNDS => told = words(body),
            S2C_MAPGRID => {
                let (cells, used) = grid_cells(&body[6..], usize::MAX);
                assert_eq!(used, body.len() - 6, "{pass:?}: frame {n}: map grid has a partial run");
                assert_eq!(cells, footprint(&told),
                    "{pass:?}: frame {n}: map grid of {cells} cells after bounds {told:?}");
            }
            S2C_TURFGRID => {
                let want = footprint(&told);
                let (cells, used) = grid_cells(body, want);
                let binds = body.get(used..used + 2).map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])));
                assert_eq!((cells, binds.map(|n| used + 2 + n * 8)), (want, Some(body.len())),
                    "{pass:?}: frame {n}: turf grid does not fit bounds {told:?}");
            }
            _ => {}
        }
    }
    told
}

/// A server and one client that has had its world burst at `OLD_VIEW`, with nothing
/// queued. Returns the server, the connection and the client's mob.
fn connected(vm: &mut Vm<'_>, pass: Pass) -> (Server, u64, u32) {
    vm.engine.jobs = crate::engine::jobs::JobSystem::new(2);
    let mut server = Server::bind(ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
    }).unwrap();
    server.capture_serial = pass == Pass::SerialMapTick;
    server.set_world(world());
    let mob = new_mob(vm);
    let conn = server.test_add_active_link(None);
    // The login path: the world burst waits for the mob bind.
    server.clients[0].pending_world = true;
    assert!(server.bind_target(conn, target(mob, HERE, OLD_VIEW), None));
    assert!(server.clients[0].sent_refresh, "the mob bind releases the world burst");
    let burst = plain_frames(&server.clients[0]);
    assert!(burst.iter().any(|(typ, _)| *typ == S2C_MAPGRID));
    let told = assert_grids_announced(&burst, Vec::new(), pass);
    assert_eq!(told, bounds(OLD_VIEW));
    server.clients[0].out.clear();
    // A sync that changes nothing announces nothing.
    sync(&mut server, vm, pass, |server, vm| {
        assert!(server.resync_view(vm, conn, target(mob, HERE, OLD_VIEW)));
    });
    let idle = plain_frames(&server.clients[0]);
    assert!(!idle.iter().any(|(typ, _)| matches!(*typ, S2C_BOUNDS | S2C_MAPGRID)), "{pass:?}: {idle:04x?}");
    server.clients[0].out.clear();
    (server, conn, mob)
}

fn new_mob(vm: &mut Vm<'_>) -> u32 {
    let class = vm.class_paths.iter().position(|p| p == "/mob").unwrap() as u32;
    vm.heap().alloc(class, &[(vm.type_field, Val { tag: 0x3f, data: class })])
}

fn sync(server: &mut Server, vm: &mut Vm<'_>, pass: Pass, work: impl FnOnce(&mut Server, &Vm<'_>)) {
    if pass == Pass::BetweenTicks {
        return work(server, vm);
    }
    server.begin_map_tick(vm);
    work(server, vm);
    server.finish_map_tick(vm);
}

/// After a sync that changed the view size together with something that forgets the sent
/// view: exactly one `0x003e`, it names the new size, and it comes before the first map
/// grid of that size. Then the link is settled: the same view again announces nothing.
fn assert_new_view_announced(
    server: &mut Server,
    vm: &mut Vm<'_>,
    pass: Pass,
    conn: u64,
    settled: ViewTarget,
) {
    let frames = plain_frames(&server.clients[0]);
    let types: Vec<u16> = frames.iter().map(|(typ, _)| *typ).collect();
    let told = assert_grids_announced(&frames, bounds(OLD_VIEW), pass);
    assert_eq!(told, bounds(NEW_VIEW), "{pass:?}: {types:04x?}");
    let announced: Vec<usize> = frames.iter().enumerate()
        .filter(|(_, (typ, _))| *typ == S2C_BOUNDS)
        .map(|(n, _)| n)
        .collect();
    assert_eq!(announced.len(), 1, "{pass:?}: one 0x003e for one change: {types:04x?}");
    assert_eq!(words(&frames[announced[0]].1), bounds(NEW_VIEW), "{pass:?}");
    let first_new_grid = frames.iter().position(|(typ, body)| {
        *typ == S2C_MAPGRID && grid_cells(&body[6..], usize::MAX).0 == footprint(&bounds(NEW_VIEW))
    });
    assert!(first_new_grid.is_some_and(|grid| announced[0] < grid),
        "{pass:?}: 0x003e precedes the first grid of the new size: {types:04x?}");
    // The worker's copy of the link holds what was announced.
    assert_eq!(server.clients[0].bounds_sent.map(|told| words(&told)), Some(bounds(NEW_VIEW)[2..].to_vec()),
        "{pass:?}");
    server.clients[0].out.clear();
    sync(server, vm, pass, |server, vm| {
        assert!(server.resync_view(vm, conn, settled));
    });
    let idle = plain_frames(&server.clients[0]);
    assert!(!idle.iter().any(|(typ, _)| matches!(*typ, S2C_BOUNDS | S2C_MAPGRID)), "{pass:?}: {idle:04x?}");
}

fn each_pass(test: impl Fn(&mut Vm<'_>, Pass)) {
    for pass in [Pass::BetweenTicks, Pass::SerialMapTick, Pass::MapTick] {
        crate::runtime::with_test_vm(|vm| test(vm, pass));
    }
}

#[test]
fn view_change_with_a_mob_rebind_is_announced_before_its_grid() {
    each_pass(|vm, pass| {
        let (mut server, conn, mob) = connected(vm, pass);
        sync(&mut server, vm, pass, |server, vm| {
            assert!(server.bind_target(conn, target(mob, THERE, NEW_VIEW), None));
            assert!(server.resync_view(vm, conn, target(mob, THERE, NEW_VIEW)));
        });
        assert_new_view_announced(&mut server, vm, pass, conn, target(mob, THERE, NEW_VIEW));
    });
}

#[test]
fn a_move_between_a_mob_rebind_and_its_view_sync_keeps_the_announced_size() {
    each_pass(|vm, pass| {
        let (mut server, conn, mob) = connected(vm, pass);
        sync(&mut server, vm, pass, |server, vm| {
            assert!(server.bind_target(conn, target(mob, HERE, NEW_VIEW), None));
            // A change of level resends the whole map cache from the link's view.
            assert!(server.apply_moved_to(conn, mob, UPSTAIRS, 2));
            assert!(server.resync_view(vm, conn, target(mob, UPSTAIRS, NEW_VIEW)));
        });
        let frames = plain_frames(&server.clients[0]);
        let old_grid = frames.iter().position(|(typ, body)| {
            *typ == S2C_MAPGRID && grid_cells(&body[6..], usize::MAX).0 == footprint(&bounds(OLD_VIEW))
        });
        let announced = frames.iter().position(|(typ, _)| *typ == S2C_BOUNDS);
        assert!(old_grid.zip(announced).is_some_and(|(grid, bounds)| grid < bounds),
            "{pass:?}: the move's grid is the size the client still has");
        assert_new_view_announced(&mut server, vm, pass, conn, target(mob, UPSTAIRS, NEW_VIEW));
    });
}

#[test]
fn view_change_with_a_self_reference_change_is_announced_before_its_grid() {
    each_pass(|vm, pass| {
        let (mut server, conn, _lobby) = connected(vm, pass);
        let observer = new_mob(vm);
        sync(&mut server, vm, pass, |server, vm| {
            assert!(server.resync_view(vm, conn, target(observer, THERE, NEW_VIEW)));
        });
        let frames = plain_frames(&server.clients[0]);
        let types: Vec<u16> = frames.iter().map(|(typ, _)| *typ).collect();
        let self_ref = frames.iter().position(|(typ, _)| *typ == S2C_SELFREF);
        assert!(self_ref.is_some(), "{pass:?}: the sync changed the self reference: {types:04x?}");
        // A missing `0x003e` is reported below, as the grid nobody announced.
        let announced = frames.iter().position(|(typ, _)| *typ == S2C_BOUNDS);
        assert!(announced.is_none_or(|bounds| self_ref.unwrap() < bounds),
            "{pass:?}: 0x0071 precedes the 0x003e: {types:04x?}");
        assert_new_view_announced(&mut server, vm, pass, conn, target(observer, THERE, NEW_VIEW));
    });
}

#[test]
fn view_change_with_a_replacement_snapshot_is_announced_before_its_grid() {
    each_pass(|vm, pass| {
        let (mut server, conn, mob) = connected(vm, pass);
        server.set_world(world());
        assert!(server.clients[0].view_sent.is_none(), "a replacement snapshot forgets the sent view");
        sync(&mut server, vm, pass, |server, vm| {
            assert!(server.resync_view(vm, conn, target(mob, HERE, NEW_VIEW)));
        });
        assert_new_view_announced(&mut server, vm, pass, conn, target(mob, HERE, NEW_VIEW));
    });
}

#[test]
fn forgetting_the_sent_view_alone_announces_nothing() {
    // Stock sends no `0x003e` for these and the client comparison counts them: a self
    // reference change and a replacement snapshot refresh the map at the size the client
    // already has.
    each_pass(|vm, pass| {
        let (mut server, conn, _lobby) = connected(vm, pass);
        let observer = new_mob(vm);
        sync(&mut server, vm, pass, |server, vm| {
            assert!(server.resync_view(vm, conn, target(observer, THERE, OLD_VIEW)));
        });
        let frames = plain_frames(&server.clients[0]);
        assert!(frames.iter().any(|(typ, _)| *typ == S2C_SELFREF), "{pass:?}");
        assert!(frames.iter().any(|(typ, _)| *typ == S2C_MAPGRID), "{pass:?}");
        assert!(!frames.iter().any(|(typ, _)| *typ == S2C_BOUNDS), "{pass:?}");
        assert_grids_announced(&frames, bounds(OLD_VIEW), pass);
        server.clients[0].out.clear();

        server.set_world(world());
        sync(&mut server, vm, pass, |server, vm| {
            assert!(server.resync_view(vm, conn, target(observer, THERE, OLD_VIEW)));
        });
        let frames = plain_frames(&server.clients[0]);
        assert!(frames.iter().any(|(typ, _)| *typ == S2C_MAPGRID), "{pass:?}");
        assert!(!frames.iter().any(|(typ, _)| *typ == S2C_BOUNDS), "{pass:?}");
        assert_grids_announced(&frames, bounds(OLD_VIEW), pass);
    });
}

#[test]
fn a_move_after_a_replacement_snapshot_still_gets_the_map() {
    // The snapshot forgot the link's map cache along with the sent view. A move or a
    // teleport sends only what a step needs; if it marked the view as sent, the view
    // sync after it would send no map at all.
    for teleport in [false, true] {
        each_pass(|vm, pass| {
            let (mut server, conn, mob) = connected(vm, pass);
            server.set_world(world());
            assert!(server.clients[0].cache.is_none() && server.clients[0].view_sent.is_none());
            let step = (HERE.0 + 1, HERE.1, HERE.2);
            sync(&mut server, vm, pass, |server, vm| {
                if teleport {
                    server.teleport_own_mob(mob, step, true);
                } else {
                    assert!(server.apply_moved_to(conn, mob, step, 2));
                }
                assert!(server.resync_view(vm, conn, target(mob, step, OLD_VIEW)));
            });
            let frames = plain_frames(&server.clients[0]);
            let what = format!("{pass:?} teleport={teleport}");
            assert!(frames.iter().any(|(typ, _)| *typ == S2C_MAPGRID), "{what}: the replacement map is sent");
            assert!(!frames.iter().any(|(typ, _)| *typ == S2C_BOUNDS), "{what}");
            assert_grids_announced(&frames, bounds(OLD_VIEW), pass);
            assert!(server.clients[0].cache.is_some() && server.clients[0].view_sent.is_some(), "{what}");
        });
    }
}
