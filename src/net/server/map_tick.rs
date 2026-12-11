//! A tick records serial scene edits in publication order. Only the small
//! projection used to resolve later VM inputs exists on the preparing thread.
//! The original link, including its queued ciphertext, moves into one job.
use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

type SendAction = Box<dyn FnOnce(&mut MapLink) + Send>;
type Broadcast = Box<dyn Fn(&mut MapLink) + Send + Sync>;

/// The game thread writes each broadcast once. Every link consumes the same
/// immutable sequence, interleaved with its own private actions. Neither
/// slots nor closure captures survive a successful join.
#[derive(Default)]
pub(super) struct MapJournal {
    position: Option<Arc<AtomicUsize>>,
    actions: Vec<Broadcast>,
    cell_bindings: HashSet<u32>,
}

impl MapJournal {
    pub(super) fn publish(&mut self, clients: &mut [Client], action: impl Fn(&mut MapLink) + Send + Sync + 'static) {
        if let Some(position) = &self.position {
            self.actions.push(Box::new(action));
            position.store(self.actions.len(), Ordering::Relaxed);
        } else if clients.iter().any(|c| c.plan.is_some()) {
            // A caller may prepare individual links without opening a server tick.
            let action = Arc::new(action);
            for c in clients {
                let action = Arc::clone(&action);
                c.publish(move |link| action(link));
            }
        } else {
            for c in clients { action(c); }
        }
    }

    /// Capture only the store this action reads, at its publication position.
    /// Serial callers consume the live store immediately.
    pub(super) fn publish_version<T: Send + Sync + 'static>(
        &mut self,
        clients: &mut [Client],
        live: &T,
        snapshot: impl FnOnce(&T) -> T,
        action: impl Fn(&mut MapLink, &T) + Send + Sync + 'static,
    ) {
        if self.position.is_some() || clients.iter().any(|c| c.plan.is_some()) {
            let version = snapshot(live);
            self.publish(clients, move |link| action(link, &version));
        } else {
            for c in clients { action(c, live); }
        }
    }

    pub(super) fn cell(&mut self, clients: &mut [Client], looks: &Looks,
        coords: (u16, u16, u16), cell: u32, appid: u32, area: u32, area_appid: Option<u32>) {
        let (x, y, z) = coords;
        if !clients.iter().any(|c| c.sent_refresh && c.may_cache_cell(x, y, z)) { return; }
        if self.position.is_some() && area_appid.is_some() {
            self.cell_bindings.insert(area);
        }
        self.publish_version(clients, looks, Clone::clone, move |c, looks| {
            if c.sent_refresh && c.caches_cell(x, y, z) {
                c.send_cell(looks, cell, appid, area, area_appid);
            }
            if c.sent_refresh { c.update_remote_cell(looks, coords, appid, area, area_appid); }
        });
    }

    pub(super) fn area(&mut self, clients: &mut [Client], looks: &Looks, index: u32, appid: u32) {
        if !clients.iter().any(|c| c.sent_refresh && (c.areas_bound.contains(&index)
            || c.plan.as_ref().is_some_and(|p| p.original.areas_bound.contains(&index)
                || p.pending_area_bindings || (p.position.is_none() && !p.actions.is_empty()))
            || self.cell_bindings.contains(&index))) { return; }
        self.publish_version(clients, looks, Clone::clone, move |c, looks| {
            if !c.sent_refresh || !c.areas_bound.contains(&index) { return; }
            c.ensure_look(looks, appid);
            for body in WireWorld::cell_refresh_bodies(&[], &[(index, appid)]) {
                c.send(S2C_CELL_REFRESH, &body);
            }
        });
    }
}

pub(super) struct MapPlan {
    pub(super) original: Box<MapLink>,
    pub(super) reserved_frames: usize,
    position: Option<Arc<AtomicUsize>>,
    pending_area_bindings: bool,
    // A resync can keep the old cache for an unchanged view or replace it for
    // a real viewport change. Only the worker owns the authoritative view_sent.
    possible_caches: Vec<(u16, u16, u16, u16, u16)>,
    actions: Vec<(usize, SendAction)>,
}

impl MapPlan {
    fn push(&mut self, action: SendAction) {
        let at = self.position.as_ref().map_or(0, |p| p.load(Ordering::Relaxed));
        self.actions.push((at, action));
    }

    fn apply(self, link: &mut MapLink, shared: &[Broadcast]) {
        *link = *self.original;
        let mut previous = 0;
        for (at, action) in self.actions {
            for broadcast in &shared[previous..at] { broadcast(link); }
            action(link);
            previous = at;
        }
        for broadcast in &shared[previous..] { broadcast(link); }
    }
}

impl MapLink {
    pub(super) fn begin_map(&mut self) {
        assert!(self.plan.is_none());
        let mut p = MapLink::new(self.addr, self.conn_id);
        p.require_hub_cert = self.require_hub_cert;
        p.phase = self.phase;
        p.key = self.key;
        p.sent_refresh = self.sent_refresh;
        p.header_sent = self.header_sent;
        p.selfref_sent = self.selfref_sent;
        p.identity_bound_sent = self.identity_bound_sent;
        p.verb_definitions = Arc::clone(&self.verb_definitions);
        p.sent_verb_defs = self.sent_verb_defs.clone();
        p.vm_client = self.vm_client;
        p.res_listed = self.res_listed;
        p.res_sent = self.res_sent;
        p.res_decl_credits = self.res_decl_credits;
        p.out_queue_cap = self.out_queue_cap;
        p.pushed_transfer_bytes = self.pushed_transfer_bytes;
        p.out_overflow = self.out_overflow;
        p.limits_applied = self.limits_applied;
        p.hud = self.hud.clone();
        p.hud_by_ref = self.hud_by_ref.clone();
        p.hud_by_object = self.hud_by_object.clone();
        p.hud_fingerprint = self.hud_fingerprint;
        p.player_x = self.player_x;
        p.player_y = self.player_y;
        p.player_z = self.player_z;
        p.player_dir = self.player_dir;
        p.view = self.view.clone();
        p.cache = self.cache;
        p.cache_centre = self.cache_centre;
        p.area_sent = self.area_sent;
        p.perspective_sent = self.perspective_sent;
        p.self_mob = self.self_mob;
        p.self_rec = self.self_rec;
        p.identity_mob = self.identity_mob;
        p.identity_appid = self.identity_appid;
        p.identity_body = self.identity_body.clone();
        p.image_children = self.image_children.clone();
        // Share previous record ownership so a newly dirty holder can query
        // its generation before this tick's vis graph has been published.
        p.held_by_object = self.held_by_object.clone();
        p.held = self.held.clone();
        p.vis_required = self.vis_required.clone();
        let original = Box::new(std::mem::replace(self, p));
        self.plan = Some(MapPlan {
            original,
            reserved_frames: 0,
            position: None,
            pending_area_bindings: false,
            possible_caches: Vec::new(),
            actions: Vec::new(),
        });
    }

    pub(super) fn publish(&mut self, f: impl FnOnce(&mut MapLink) + Send + 'static) {
        if let Some(p) = &mut self.plan {
            p.push(Box::new(f));
        } else {
            f(self);
        }
    }

    pub(super) fn may_cache_cell(&self, x: u16, y: u16, z: u16) -> bool {
        self.caches_cell(x, y, z) || self.remote_anchors.contains_key(&(x, y, z))
            || self.plan.as_ref().is_some_and(|p| p.original.remote_anchors.contains_key(&(x, y, z))
            || p.possible_caches.iter().any(|&(ox, oy, cz, w, h)| {
                cz == z && x.checked_sub(ox).is_some_and(|dx| dx < w)
                    && y.checked_sub(oy).is_some_and(|dy| dy < h)
            }))
    }

    pub(super) fn may_view_z(&self, z: u16) -> bool {
        !self.sent_refresh
            || self.player_z == z
            || self.cache.is_some_and(|(_, _, cz, _, _)| cz == z)
            || self.remote_anchors.keys().any(|&(_, _, cz)| cz == z)
            || self.plan.as_ref().is_some_and(|p| {
                p.original.remote_anchors.keys().any(|&(_, _, cz)| cz == z)
                    || p.possible_caches.iter().any(|&(_, _, cz, _, _)| cz == z)
            })
    }

    pub(super) fn may_view_cell(&self, x: u16, y: u16, z: u16, pad: u16) -> bool {
        if !self.sent_refresh {
            return true;
        }
        let (px_pad, py_pad) = self.view.as_ref().map_or((0, 0), |v| {
            let [px, py, pw, pz] = v.eye_state.pixel;
            let dx = (i32::from(px) + i32::from(pw)).unsigned_abs();
            let dy = (i32::from(py) + i32::from(pz)).unsigned_abs();
            (((dx + 15) / 16).min(256) as u16, ((dy + 15) / 16).min(256) as u16)
        });
        let pad_x = pad.saturating_add(px_pad);
        let pad_y = pad.saturating_add(py_pad);
        let in_rect = |ox: u16, oy: u16, cz: u16, w: u16, h: u16| -> bool {
            cz == z
                && x >= ox.saturating_sub(pad_x)
                && x < ox.saturating_add(w).saturating_add(pad_x)
                && y >= oy.saturating_sub(pad_y)
                && y < oy.saturating_add(h).saturating_add(pad_y)
        };
        if let Some((ox, oy, cz, w, h)) = self.cache
            && in_rect(ox, oy, cz, w, h)
        {
            return true;
        }
        if self.player_z == z {
            let rx = self
                .view
                .as_ref()
                .map_or(16u16, |v| v.win_w / 2 + v.margin.into_iter().max().unwrap_or(0) + 2)
                .saturating_add(pad_x);
            let ry = self
                .view
                .as_ref()
                .map_or(16u16, |v| v.win_h / 2 + v.margin.into_iter().max().unwrap_or(0) + 2)
                .saturating_add(pad_y);
            if x.abs_diff(self.player_x) <= rx && y.abs_diff(self.player_y) <= ry {
                return true;
            }
        }
        if self.remote_anchors.contains_key(&(x, y, z)) {
            return true;
        }
        if let Some(p) = &self.plan {
            if p.original.remote_anchors.contains_key(&(x, y, z)) {
                return true;
            }
            if p.possible_caches.iter().any(|&(ox, oy, cz, w, h)| in_rect(ox, oy, cz, w, h)) {
                return true;
            }
        }
        false
    }

    pub(super) fn note_pending_cache(&mut self, world: &WireWorld, (x,y,z): (u16,u16,u16), view: Viewport) {
        if let Some(p) = &mut self.plan {
            let (ox,oy,w,h) = world.cache_rect(x,y,view);
            for rect in self.cache.into_iter().chain(Some((ox,oy,z,w,h))) {
                if !p.possible_caches.contains(&rect) { p.possible_caches.push(rect); }
            }
            p.pending_area_bindings = true;
        }
    }

    pub(super) fn note_area_bindings(&mut self) {
        if let Some(p) = &mut self.plan { p.pending_area_bindings = true; }
    }

    pub(super) fn publish_scene(
        &mut self,
        world: &WireWorld,
        f: impl FnOnce(&mut MapLink, &WireWorld) + Send + 'static,
    ) {
        self.publish_eye_scene(world, None, f);
    }

    /// Only the appearance bodies (including overlay children) need to survive
    /// until a queued cell/area refresh runs. Holding the grids here forces a
    /// full z-plane copy on the next changed tile during shuttle transfers.
    pub(super) fn publish_looks(
        &mut self,
        looks: &Looks,
        f: impl FnOnce(&mut MapLink, &Looks) + Send + 'static,
    ) {
        if let Some(plan) = &mut self.plan {
            let looks = looks.clone();
            plan.push(Box::new(move |link| f(link, &looks)));
        } else {
            f(self, looks);
        }
    }

    pub(super) fn publish_cell(&mut self, looks: &Looks, cell: u32, appid: u32, area: u32, area_appid: Option<u32>) {
        self.publish_looks(looks, move |c, looks| c.send_cell(looks, cell, appid, area, area_appid));
    }

    pub(super) fn send_cell(&mut self, looks: &Looks, cell: u32, appid: u32, area: u32, area_appid: Option<u32>) {
        self.ensure_cell_look(looks, appid);
        let binding = area_appid.filter(|_| self.areas_bound.insert(area)).map(|area_appid| {
            self.ensure_look(looks, area_appid);
            (area, area_appid)
        });
        for body in WireWorld::cell_refresh_bodies(&[(cell, appid, area)], binding.as_slice()) {
            self.send(S2C_CELL_REFRESH, &body);
        }
        self.trace_named_cell(looks, cell, appid);
    }

    pub(super) fn publish_eye_scene(
        &mut self,
        world: &WireWorld,
        eye: Option<u32>,
        f: impl FnOnce(&mut MapLink, &WireWorld) + Send + 'static,
    ) {
        if let Some(p) = &mut self.plan {
            let mut scene = world.send_snapshot();
            // Only the explicit eye consults the allocator. Capture its binding
            // and generation so later self-mob/HUD allocation cannot change it.
            if let Some(id) = eye
                && let Some(o) = world.objects.get(id)
            {
                let table = Table::for_kind(o.kind);
                if let Some((r, k)) = world.refs.get(table, id) {
                    scene.refs.assign(table, id, r, k);
                }
            }
            p.push(Box::new(move |link| f(link, &scene)));
        } else {
            f(self, world);
        }
    }

    pub(super) fn forget_appid(&mut self, id: u32) {
        self.publish(move |link| {
            link.sent_appids.remove(&id);
        });
    }

    /// Predict just the ownership predicates used by serial reachability.
    /// The full held map, generation keys and encoded deltas belong to the job.
    /// Returns true if any object was newly held or re-keyed on this projection.
    pub(super) fn project_objects(&mut self, world: &WireWorld, only: Option<&[u32]>) -> bool {
        if self.plan.is_none() { return false; }
        let mut gained = false;
        let view = self.viewport_in(world);
        let (ox, oy, w, h) = world.cache_rect(self.player_x, self.player_y, view);
        let eye = self.draw_view(world, view);
        // Sparse deltas already name their candidates. For a full refresh or
        // a large transfer, only previously held or locally mapped objects
        // can enter or leave this link's ownership.
        let mut local = Vec::new();
        let candidates = match only {
            Some(ids) if ids.len() <= self.held_by_object.len().max(16) => ids,
            _ => {
                local.extend(self.held_by_object.keys().copied());
                local.extend(world.objects.drawn_in_rect(ox, oy, w, h, self.player_z, eye).iter().map(|o| o.object_id));
                local.sort_unstable();
                local.dedup();
                if let Some(ids) = only { local.retain(|id| ids.binary_search(id).is_ok()); }
                &local
            }
        };
        for &id in candidates {
            if let Some(o) = world.objects.get(id).filter(|o| {
                Some(id) != self.self_mob
                    && world.objects.drawn_in_rect_one(o, ox, oy, w, h, self.player_z, eye)
            }) {
                let table = Table::for_kind(o.kind);
                if only.is_some()
                    && self
                        .held_by_object
                        .get(&id)
                        .is_some_and(|&key| key != (table, o.reference))
                {
                    self.unhold(id);
                }
                if self.held_by_object.get(&id) != Some(&(table, o.reference))
                    || self.held.get(&(table, o.reference)) != Some(&Held::of(o))
                {
                    let prev_ref = self.held_by_object.get(&id).copied();
                    let prev_key = prev_ref.and_then(|k| self.held.get(&k).map(|h| h.key));
                    self.hold(table, o);
                    if prev_ref != Some((table, o.reference)) || prev_key != Some(o.key) {
                        gained = true;
                    }
                }
                if world.objects.has_draw_bounds(id) {
                    self.note_remote_anchor((o.x, o.y, o.z));
                    self.note_area_bindings();
                }
            } else if !self.vis_required.contains(&id) && !self.image_children.contains_key(&id) {
                self.unhold(id);
            }
        }
        gained
    }

    pub(super) fn project_follow(
        &mut self,
        world: &WireWorld,
        x: u16,
        y: u16,
        z: u16,
        view: Viewport,
    ) {
        if self.plan.as_ref().is_some_and(|p| !p.possible_caches.is_empty()) {
            // A prior resync may have selected a different centre, so the
            // worker can move even if this projection still falls within slack.
            self.note_pending_cache(world, (x,y,z), view);
        }
        let Some((cx, cy, cz)) = self.cache_centre else {
            return;
        };
        if cz == z && x.abs_diff(cx) <= CACHE_SLACK && y.abs_diff(cy) <= CACHE_SLACK {
            return;
        }
        let (ox, oy, w, h) = world.cache_rect(x, y, view);
        if cz == z && self.cache.is_some_and(|c| (c.0, c.1, c.2) == (ox, oy, z)) {
            return;
        }
        self.note_area_bindings();
        self.cache = Some((ox, oy, z, w, h));
        self.cache_centre = Some((x, y, z));
    }
}

impl Server {
    pub(crate) fn begin_map_tick(&mut self, vm: &Vm<'_>) {
        let _wire = crate::serve_samples::WireStage::Prepare.time();
        let _send = crate::serve_samples::SendTimer::start(false);
        self.map_checkpoint("tick-start", vm);
        // Before any link is replaced by its projection: these send on the real link.
        if debug_drop_delay().is_some() {
            let now = Instant::now();
            for c in &mut self.clients {
                c.apply_held_drops(now);
            }
        }
        let now = Instant::now();
        for c in &mut self.clients {
            c.tick_age_ms = now.saturating_duration_since(c.connected).as_millis() as u32;
        }
        if let Some(world) = self.world.as_ref() {
            for c in &mut self.clients {
                c.repair_screen(world);
            }
        }
        if self.capture_serial {
            // The serial oracle encodes during preparation. Publish lighting
            // before its first action and skip the join at the end of the pass.
            vm.run_tick_window(&[], |_, _| {});
            return;
        }
        if self.clients.is_empty() {
            return;
        }
        let position = Arc::new(AtomicUsize::new(0));
        self.map_journal.position = Some(Arc::clone(&position));
        for c in &mut self.clients {
            c.begin_map();
            c.plan.as_mut().unwrap().position = Some(Arc::clone(&position));
        }
    }

    pub(crate) fn finish_map_tick(&mut self, vm: &Vm<'_>) {
        let _wire = crate::serve_samples::WireStage::Workers.time();
        if self.capture_serial {
            return;
        }
        let ids: Vec<_> = self.clients.iter().map(|c| c.conn_id).collect();
        let links: Vec<_> = self
            .clients
            .iter_mut()
            .map(|c| Mutex::new(&mut c.map))
            .collect();
        let shared = &self.map_journal.actions;
        vm.run_link_window(&self.link_workers, &ids, |i, _lights| {
            // Taking the plan inside the reservation leaves it intact if another
            // outstanding VM borrow refuses the freeze before a job starts.
            let mut slot = links[i].lock().unwrap();
            let link = &mut **slot;
            let plan = link.plan.take().expect("prepared link");
            assert_eq!(ids[i], plan.original.conn_id);
            plan.apply(link, shared);
        });
        self.map_journal = MapJournal::default();
        self.vis.changed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resync_then_move_preserves_explicit_eye_and_changed_viewport_for_cell_broadcast() {
        fn run(serial: bool) -> Vec<u8> {
            let mut bytes = Vec::new();
            crate::runtime::with_test_vm(|vm| {
                vm.engine.jobs = crate::engine::jobs::JobSystem::new(2);
                let mut server = Server::bind(ServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(), ..Default::default()
                }).unwrap();
                server.capture_serial = serial;
                let mut world = crate::net::wire::capture_world_for_tests();
                world.width = 160;
                world.height = 120;
                let cells = usize::from(world.width) * usize::from(world.height);
                world.turf_ids = vec![vec![1;cells]].into();
                world.turf_appids = vec![vec![2;cells]].into();
                world.turf_area_index = vec![vec![0;cells]].into();
                world.refs.assign(Table::Obj, 1, 7, 3);
                world.set_appearance_body(1000, 1000u32.to_le_bytes().to_vec());
                server.set_world(world);
                let (mut c, _peer) = super::super::tests::loopback_client();
                c.key = Some(123);
                c.sent_refresh = true;
                c.phase = Phase::Active;
                c.self_mob = Some(900);
                let conn = c.conn_id;
                server.clients.push(c);
                server.begin_map_tick(vm);
                let target = ViewTarget { mob:900, eye:1, pos:Some((6,6,0)), dir:2,
                    view:(41,25), eye_perspective:true, mob_mapped:true };
                assert!(server.resync_view(vm, conn, target));
                assert!(server.apply_moved_to(conn, 900, (88,55,0), 4));
                let world = server.world.as_ref().unwrap();
                let (ox,oy,width,_) = world.cache_rect(88,55,Viewport::from_view(41,25));
                let x = ox + width - 1;
                let cell = u32::from(oy) * u32::from(world.width) + u32::from(x);
                server.map_journal.cell(&mut server.clients, &world.appearances, (x,oy,0), cell, 1000, 0, None);
                server.finish_map_tick(vm);
                assert!(server.clients[0].sent_appids.contains(&1000));
                bytes = server.clients[0].out.to_vec();
            });
            bytes
        }
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn many_links_write_the_serial_ciphertext_after_each_publication() {
        fn run(serial: bool, workers: usize) -> Vec<Vec<u8>> {
            let mut received = vec![Vec::new(); 12];
            crate::runtime::with_test_vm(|vm| {
                vm.engine.jobs = crate::engine::jobs::JobSystem::new(workers);
                let mut server = Server::bind(ServerConfig {
                    listen: "127.0.0.1:0".parse().unwrap(),
                    ..Default::default()
                }).unwrap();
                server.capture_serial = serial;
                server.set_world(crate::net::wire::capture_world_for_tests());
                let mut peers = Vec::new();
                for n in 0..received.len() {
                    let (mut c, peer) = super::super::tests::loopback_client();
                    c.stream.set_nonblocking(true).unwrap();
                    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    c.phase = Phase::Active;
                    c.conn_id = n as u64 + 1;
                    c.key = Some(0x10203040 + n as u32);
                    c.sent_refresh = true;
                    c.skin_sent = true;
                    c.cache = Some((0, 0, 0, 4 + n as u16, 1));
                    c.send(S2C_OUTPUT, b"earlier bytes");
                    peers.push(peer);
                    server.clients.push(c);
                }
                let caller = std::thread::current().id();
                for tick in 0..3u32 {
                    server.begin_map_tick(vm);
                    for version in 0..12u32 {
                        server.world.as_mut().unwrap().set_appearance_body(100, [100u32.to_le_bytes(), (tick * 12 + version).to_le_bytes()].concat());
                        server.invalidate_appid(100);
                        for c in &mut server.clients {
                            if c.conn_id % 2 == 0 {
                                c.send(S2C_OUTPUT, &version.to_le_bytes());
                                c.send(S2C_OUTPUT, &tick.to_le_bytes());
                            }
                        }
                        let looks = &server.world.as_ref().unwrap().appearances;
                        server.map_journal.cell(&mut server.clients, looks, (version as u16,0,0), version, 100, 1, Some(100));
                        server.map_journal.area(&mut server.clients, looks, 1, 100);
                    }
                    if !serial {
                        assert_eq!(server.map_journal.actions.len(), 36);
                    }
                    for c in &mut server.clients {
                        c.publish(move |link| {
                            assert_eq!(std::thread::current().id() != caller, !serial && workers != 0);
                            link.send(S2C_OUTPUT, &link.conn_id.to_le_bytes());
                        });
                    }
                    server.map_journal.publish(&mut server.clients, |link| link.send(S2C_OUTPUT, b"last broadcast"));
                    server.finish_map_tick(vm);
                    let sizes: Vec<_> = server.clients.iter().map(|c| c.out.len()).collect();
                    server.poll_with_jobs(Duration::ZERO, Some(&vm.engine.jobs)).unwrap();
                    assert_eq!(server.clients.len(), peers.len());
                    for (n, &size) in sizes.iter().enumerate() {
                        assert!(size > 0);
                        assert!(server.clients[n].out.is_empty());
                        let mut batch = vec![0; size];
                        peers[n].read_exact(&mut batch).unwrap();
                        received[n].extend(batch);
                    }
                }
            });
            received
        }
        let reference = run(true, 0);
        for workers in [0, 1, 4] {
            assert_eq!(run(false, workers), reference);
        }
    }

    #[test]
    fn queued_cell_refreshes_pin_appearance_versions_without_copying_z_planes() {
        let mut world = crate::net::wire::capture_world_for_tests();
        world.width = 255;
        world.height = 255;
        world.depth = 1;
        world.turf_appids = vec![vec![0; 255 * 255]].into();
        world.turf_area_index = vec![vec![0; 255 * 255]].into();
        let initial_app_plane = world.turf_appids[0].as_ptr();
        let initial_area_plane = world.turf_area_index[0].as_ptr();
        let addr = "127.0.0.1:29680".parse().unwrap();
        let mut serial = MapLink::new(addr, 1);
        let mut staged = MapLink::new(addr, 1);
        serial.key = Some(1234);
        staged.key = serial.key;
        staged.begin_map();
        // Recycle the same appearance during one map tick: the worker must
        // see the body that existed at each action, in serial wire order.
        for cell in 0..256u32 {
            world.set_turf_appid(cell as usize, 100);
            world.set_turf_area_index(cell as usize, 1);
            assert_eq!(world.turf_appids[0].as_ptr(), initial_app_plane);
            assert_eq!(world.turf_area_index[0].as_ptr(), initial_area_plane);
            world.set_appearance_body(100, [100u32.to_le_bytes(), cell.to_le_bytes()].concat());
            for link in [&mut serial, &mut staged] {
                link.forget_appid(100);
                link.publish_cell(&world.appearances, cell, 100, 1, None);
            }
        }
        let plan = staged.plan.take().unwrap();
        plan.apply(&mut staged, &[]);
        assert!(!serial.out.is_empty());
        assert_eq!(staged.out.to_vec(), serial.out.to_vec());
    }

    #[test]
    fn staged_particles_match_the_serial_stream() {
        use crate::net::wire::particles::{Definition, Fixed, Value};
        let addr = "127.0.0.1:29680".parse().unwrap();
        let mut serial = MapLink::new(addr, 1);
        let mut staged = MapLink::new(addr, 1);
        let object = |id: u32, reference: u32| WireObject {
            pixel: [0; 4], object_id: id, appid: 3, x: 1, y: 1, z: 0, dir: 2, kind: 0x09, reference, key: 1,
        };
        for link in [&mut serial, &mut staged] {
            link.key = Some(1234);
            link.sent_refresh = true;
            for n in 0..3u32 {
                link.hold(Table::Obj, &object(100 + n, 1 + n));
            }
        }
        let define = |id: u32, spawning: f32| Arc::new(Definition::new(
            id, &Fixed { spawning, ..Fixed::default() }, &[(0x145, Value::Num(11.0))],
        ).unwrap());
        // Attach three, edit one and clear one, then clear the rest.
        let passes: Vec<ParticleDefs> = vec![
            (100..103u32).map(|id| (id, define(id, 1.0))).collect(),
            [(100u32, define(100, 2.0)), (102u32, define(102, 1.0))].into_iter().collect(),
            ParticleDefs::new(),
        ];
        staged.begin_map();
        for defs in passes {
            let defs = Arc::new(defs);
            serial.publish_particles(&defs);
            staged.publish(move |link| link.publish_particles(&defs));
        }
        let plan = staged.plan.take().unwrap();
        plan.apply(&mut staged, &[]);
        assert!(!serial.out.is_empty());
        assert_eq!(staged.out.to_vec(), serial.out.to_vec());
    }
}
