//! A tick records serial scene edits in publication order. Only the small
//! projection used to resolve later VM inputs exists on the preparing thread.
//! The original link, including its queued ciphertext, moves into one job.
use super::*;
use std::sync::Mutex;

type SendAction = Box<dyn FnOnce(&mut MapLink) + Send>;
pub(super) struct MapPlan {
    pub(super) original: Box<MapLink>,
    pub(super) reserved_frames: usize,
    actions: Vec<SendAction>,
    /// Only these held records can affect a later VM-side vis/image decision.
    roots: Arc<[u32]>,
}

impl MapLink {
    pub(super) fn begin_map(&mut self, roots: Arc<[u32]>) {
        assert!(self.plan.is_none());
        let mut p = MapLink::new(self.addr, self.conn_id);
        p.require_hub_cert = self.require_hub_cert;
        p.phase = self.phase;
        p.key = self.key;
        p.sent_refresh = self.sent_refresh;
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
        p.hud_fingerprint = self.hud_fingerprint;
        p.player_x = self.player_x;
        p.player_y = self.player_y;
        p.player_z = self.player_z;
        p.player_dir = self.player_dir;
        p.view = self.view.clone();
        p.cache = self.cache;
        p.cache_centre = self.cache_centre;
        p.perspective_sent = self.perspective_sent;
        p.self_mob = self.self_mob;
        p.self_rec = self.self_rec;
        p.identity_mob = self.identity_mob;
        p.identity_appid = self.identity_appid;
        p.identity_body = self.identity_body.clone();
        p.image_children = self.image_children.clone();
        for id in roots.iter().chain(self.image_children.keys()) {
            if let Some(&key) = self.held_by_object.get(id) {
                p.held_by_object.insert(*id, key);
                if let Some(&record) = self.held.get(&key) {
                    p.held.insert(key, record);
                }
            }
            if self.vis_required.contains(id) {
                p.vis_required.insert(*id);
            }
        }
        let original = Box::new(std::mem::replace(self, p));
        self.plan = Some(MapPlan {
            original,
            reserved_frames: 0,
            roots,
            actions: Vec::new(),
        });
    }

    pub(super) fn publish(&mut self, f: impl FnOnce(&mut MapLink) + Send + 'static) {
        if let Some(p) = &mut self.plan {
            p.actions.push(Box::new(f));
        } else {
            f(self);
        }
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
            plan.actions.push(Box::new(move |link| f(link, &looks)));
        } else {
            f(self, looks);
        }
    }

    pub(super) fn publish_cell(&mut self, looks: &Looks, cell: u32, appid: u32, area: u32, area_appid: Option<u32>) {
        self.publish_looks(looks, move |c, looks| {
            c.ensure_look(looks, appid);
            let binding = area_appid.filter(|_| c.areas_bound.insert(area))
                .map(|area_appid| {
                    c.ensure_look(looks, area_appid);
                    (area, area_appid)
                });
            for body in WireWorld::cell_refresh_bodies(&[(cell, appid, area)], binding.as_slice()) {
                c.send(S2C_CELL_REFRESH, &body);
            }
        });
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
            p.actions.push(Box::new(move |link| f(link, &scene)));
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
    pub(super) fn project_objects(&mut self, world: &WireWorld, only: Option<&[u32]>) {
        let Some(p) = &self.plan else { return };
        let roots = Arc::clone(&p.roots);
        let view = self.viewport_in(world);
        let (ox, oy, w, h) = world.cache_rect(self.player_x, self.player_y, view);
        let tracked = roots
            .iter()
            .copied()
            .chain(self.image_children.keys().copied())
            .collect::<Vec<_>>();
        for id in tracked {
            if only.is_some_and(|ids| ids.binary_search(&id).is_err()) {
                continue;
            }
            if let Some(o) = world.objects.get(id).filter(|o| {
                Some(id) != self.self_mob
                    && o.z == self.player_z
                    && o.x >= ox
                    && o.x - ox < w
                    && o.y >= oy
                    && o.y - oy < h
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
                self.hold(table, o);
            } else if !self.vis_required.contains(&id) && !self.image_children.contains_key(&id) {
                self.unhold(id);
            }
        }
    }

    pub(super) fn project_follow(
        &mut self,
        world: &WireWorld,
        x: u16,
        y: u16,
        z: u16,
        view: Viewport,
    ) {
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
        self.cache = Some((ox, oy, z, w, h));
        self.cache_centre = Some((x, y, z));
    }
}

impl Server {
    pub(crate) fn begin_map_tick(&mut self, vm: &Vm<'_>) {
        let _wire = crate::serve_samples::WireStage::Prepare.time();
        let _send = crate::serve_samples::SendTimer::start(false);
        self.map_checkpoint("tick-start", vm);
        if self.capture_serial {
            // The serial oracle encodes during preparation. Publish lighting
            // before its first action and skip the join at the end of the pass.
            vm.run_tick_window(&[], |_, _| {});
            return;
        }
        if self.clients.is_empty() {
            return;
        }
        if self.world.is_some() {
            self.prepared_vis_dirty.extend(vm.take_vis_dirty());
        }
        if self.world.is_some() && !self.vis_scanned {
            self.prepared_vis_dirty.extend(vm.vis_holders());
            self.vis_scanned = true;
        }
        let mut roots = self.prepared_vis_dirty.clone();
        roots.extend(self.vis.holders.keys().copied());
        roots.sort_unstable();
        roots.dedup();
        let roots: Arc<[u32]> = roots.into();
        for c in &mut self.clients {
            c.begin_map(roots.clone());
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
        vm.run_tick_window(&ids, |i, _lights| {
            // Taking the plan inside the reservation leaves it intact if another
            // outstanding VM borrow refuses the freeze before a job starts.
            let mut slot = links[i].lock().unwrap();
            let link = &mut **slot;
            let plan = link.plan.take().expect("prepared link");
            let original = *plan.original;
            assert_eq!(ids[i], original.conn_id);
            *link = original;
            for action in plan.actions {
                action(link);
            }
        });
        self.vis.changed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        staged.begin_map(Arc::from([]));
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
        let mut finished = *plan.original;
        for action in plan.actions { action(&mut finished); }
        assert!(!serial.out.is_empty());
        assert_eq!(finished.out.to_vec(), serial.out.to_vec());
    }
}
