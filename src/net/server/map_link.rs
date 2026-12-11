//! VM-free map operations shared by immediate sends and frozen link jobs.
use super::*;

impl MapLink {
    pub(super) fn identity(
        &mut self,
        world: Option<&WireWorld>,
        mob: u32,
        appid: u32,
        body: &[u8],
    ) -> bool {
        if self.sent_refresh || self.identity_bound_sent {
            if let Some(world) = world {
                self.send_appearance(world, body);
            } else {
                self.ensure_verbs_for_body(body);
                self.send(S2C_APPEARANCE, body);
            }
            self.send(
                S2C_REFBIND,
                &WireWorld::refbind_body(self.self_rec.reference, appid),
            );
            self.sent_appids.insert(appid);
        }
        self.identity_mob = Some(mob);
        self.identity_appid = Some(appid);
        self.identity_body = Some(body.into());
        true
    }

    pub(super) fn bind_self(&mut self, mob: u32, me: SelfRec) {
        let old = self.self_rec;
        let had_old = self.self_mob.is_some();
        self.self_mob = Some(mob);
        self.self_rec = me;
        self.particles_records_dirty = true;
        self.anim_pending.push(mob);
        // The new self may have been held as another client's mob.
        self.unhold(mob);
        if self.sent_refresh || self.selfref_sent {
            if had_old && old != me {
                self.send_frames(WireWorld::offview_frames(
                    Table::Mob,
                    &[(old.reference, old.key)],
                ));
            }
            self.send(S2C_SELFREF, &WireWorld::self_ref_body(me.reference));
            self.trace_here("self_change", |link| format!(
                "mob={mob} sent={}", link_trace::view_words(link.view_sent.as_ref())
            ));
            self.view_sent = None;
        }
    }

    pub(super) fn update_hud(&mut self, world: Option<&WireWorld>, hud: WireHud) -> bool {
        let connection = self.conn_id;
        // The first batch belongs in the world burst, which sends it as op 2
        // exactly once. A tick refresh can regenerate the HUD before that
        // burst runs; unchanged atoms then have no new bodies, so keep the
        // pending bodies for every appid the placements still reference.
        if !self.sent_refresh {
            let referenced: std::collections::HashSet<u32> =
                hud.placements.iter().map(|p| p.appid).collect();
            let new_ids: std::collections::HashSet<u32> =
                hud.appearances.iter().map(|(id, _)| *id).collect();
            let mut appearances: Vec<(u32, Vec<u8>)> = self
                .hud
                .as_ref()
                .map(|old| {
                    old.appearances
                        .iter()
                        .filter(|(id, _)| referenced.contains(id) && !new_ids.contains(id))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if !hud.appearances.is_empty() {
                appearances.extend(hud.appearances.iter().cloned());
                appearances.sort_by_key(|(id, _)| *id);
            } else if !appearances.windows(2).all(|w| w[0].0 <= w[1].0) {
                appearances.sort_by_key(|(id, _)| *id);
            }
            self.set_hud(Arc::new(WireHud { appearances, ..hud }));
            return true;
        }
        let old = self.hud.clone();
        if crate::net::trace("hud_detail") {
            let old_ids: Vec<u32> = old
                .as_ref()
                .map(|h| h.placements.iter().map(|p| p.object_id).collect())
                .unwrap_or_default();
            let new_ids: Vec<u32> = hud.placements.iter().map(|p| p.object_id).collect();
            eprintln!(
                "[hud_detail] conn={connection} hud old={old_ids:?} new={new_ids:?} equal={}",
                old.as_deref() == Some(&hud)
            );
        }
        if old.as_deref() == Some(&hud) {
            return true;
        }
        // Stock DD emits one `0x0076` frame: old-list updates/removals first,
        // then new-list additions. Appearance bodies go out in that same order
        // before the frame that references them.
        let diff = WireHudDiff::between(old.as_deref(), &hud);
        if crate::net::trace("hud_detail") {
            eprintln!(
                "[hud_detail] conn={connection} diff removals={} adds={} updates={}",
                diff.removals, diff.adds, diff.updates
            );
        }
        // Only nodes DD emits as op 2 get a fresh animate() list. A replaced
        // UI block also re-adds the trailing item atoms, not just the new UI.
        self.anim_pending.extend(diff.added_ids.iter().copied());
        fn lookup_sorted<'a>(list: &'a [(u32, Vec<u8>)], appid: u32) -> Option<&'a [u8]> {
            list.binary_search_by_key(&appid, |(id, _)| *id)
                .ok()
                .map(|i| list[i].1.as_slice())
                .or_else(|| list.iter().find(|(id, _)| *id == appid).map(|(_, b)| b.as_slice()))
        }
        let new_apps: std::collections::HashMap<u32, &[u8]> = hud
            .appearances
            .iter()
            .map(|(id, body)| (*id, body.as_slice()))
            .collect();
        let mut appearances = 0usize;
        for appid in &diff.appids {
            let new_body = new_apps.get(appid).copied();
            let old_body = old.as_ref().and_then(|o| lookup_sorted(&o.appearances, *appid));
            if let Some(body) = new_body.filter(|body| Some(*body) != old_body) {
                match world {
                    Some(world) => self.send_appearance(world, body),
                    None => {
                        self.ensure_verbs_for_body(body);
                        self.send(S2C_APPEARANCE, body);
                    }
                }
                self.sent_appids.insert(*appid);
                appearances += 1;
            }
        }
        for body in &diff.bodies {
            self.send(S2C_HUD, body);
        }
        // A generated snapshot only carries bodies that changed on this tick.
        // Keep the old bodies for placements that still reference them, or the
        // next `hud_from_vm` loses its cache and needlessly allocates fresh ids.
        let referenced: std::collections::HashSet<u32> =
            hud.placements.iter().map(|p| p.appid).collect();
        let mut stored_appearances: Vec<(u32, Vec<u8>)> = old
            .as_ref()
            .map(|old| {
                old.appearances
                    .iter()
                    .filter(|(id, _)| referenced.contains(id) && !new_apps.contains_key(id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !hud.appearances.is_empty() {
            stored_appearances.extend(hud.appearances.iter().cloned());
            stored_appearances.sort_by_key(|(id, _)| *id);
        } else if !stored_appearances.windows(2).all(|w| w[0].0 <= w[1].0) {
            stored_appearances.sort_by_key(|(id, _)| *id);
        }
        self.set_hud(Arc::new(WireHud {
            appearances: stored_appearances,
            ..hud
        }));
        self.hud_sent = true;
        if wire_log_enabled() && (appearances + diff.removals + diff.adds + diff.updates) > 0 {
            eprintln!(
                "[hud] conn={} appearances={} removals={} adds={} updates={}",
                connection, appearances, diff.removals, diff.adds, diff.updates
            );
        }
        true
    }

    pub(super) fn set_desired_view(
        &mut self,
        target: ViewTarget,
        (x, y, z): (u16, u16, u16),
        viewport: Viewport,
        eye: Option<EyeState>,
    ) {
        let dir = target.dir;
        self.player_x = x;
        self.player_y = y;
        self.player_z = z;
        self.player_dir = dir;
        let view = self
            .view
            .get_or_insert_with(|| ClientView::from_viewport(target.mob, x, y, z, dir, viewport));
        view.mob = target.mob;
        view.eye = target.eye;
        view.mob_mapped = target.mob_mapped;
        if let Some(eye) = eye {
            view.eye_state = eye;
        }
        view.focus_turf(i32::from(x) + 1, i32::from(y) + 1, i32::from(z) + 1);
        view.dir = dir;
        view.set_viewport(viewport);
    }

    pub(super) fn resync(
        &mut self,
        world: &WireWorld,
        target: ViewTarget,
        (x, y, z): (u16, u16, u16),
        viewport: Viewport,
        eye: Option<EyeState>,
    ) -> bool {
        let dir = target.dir;
        let prev_position = (self.player_x, self.player_y);
        self.set_desired_view(target, (x,y,z), viewport, eye);
        let view = self.view.as_ref().expect("resync installed the desired view");
        // Compare against the bounds this link was last *told* (`bounds_sent`), not
        // against `view_sent`: a mob bind, a self reference change, a replacement
        // snapshot and a world resize forget the sent view to force a refresh, and a
        // view size that changes in the same sync still has to be announced before
        // the first grid built for it.
        let bounds = world.bounds_body_with(true, viewport);
        let bounds_changed = self.bounds_sent.as_ref().map(|told| &told[..]) != bounds.get(4..);
        // Only a view sync that differs from what was sent; an idle link has one a tick.
        if let Some(trace) = &mut self.trace
            && (bounds_changed || self.view_sent.as_ref() != Some(view))
        {
            trace.line("resync", &format!(
                "want={} sent={} told={} bounds_changed={} refreshed={}",
                link_trace::view_words(Some(view)),
                link_trace::view_words(self.view_sent.as_ref()),
                link_trace::bounds_words(self.bounds_sent.as_ref()),
                u8::from(bounds_changed),
                u8::from(self.sent_refresh),
            ));
        }
        let only_bounds = bounds_changed
            && !self.self_bare_pending
            && self.view_sent.as_ref().is_some_and(|sent| {
                sent.mob == view.mob
                    && sent.eye == view.eye
                    && sent.mob_mapped == view.mob_mapped
                    && sent.dir == view.dir
                    && sent.x == view.x
                    && sent.y == view.y
                    && sent.z == view.z
            });
        if !self.sent_refresh {
            // New may have yielded before assigning client.mob. A later VM
            // view sync has now resolved its turf and staged the actual eye.
            self.player_ready = true;
            return true;
        }
        // A turn in place is not a viewport change. Matching DD, the new
        // facing goes out as a small `0x0007` self record; the map cache and
        // grids a real recentre needs would only add a visible refresh pause.
        let dir_only = !bounds_changed
            && self
                .view_sent
                .as_ref()
                .is_some_and(|sent| only_dir_changed(sent, view));
        if dir_only {
            let eye = view.eye_state;
            let eye_mob = view.mob;
            let eye_atom = view.eye;
            let sent = view.clone();
            let delta = self.take_vision(&eye, Some(prev_position));
            let self_appid = self.self_appearance_appid(Some(world), eye_mob, dir);
            self.ensure_appid(world, self_appid);
            let (record, mode) = self.take_self_record(Some(world), eye_mob, eye_atom);
            self.send(
                S2C_WORLDSTATE,
                &world.worldstate_for_live_eye_mode(
                    x, y, z, dir, false, viewport, &eye, record, &delta, self_appid, mode, eye_mob,
                    eye_atom,
                ),
            );
            self.view_sent = Some(sent);
            if wire_log_enabled() {
                self.log(format!(
                    "direction-only update mob={eye_mob} dir={dir} at ({x},{y},{z})"
                ));
            }
            return true;
        }
        // DD diffs the vision fields every map tick: a change with the eye
        // still in place goes out alone, in a `0x0007` without an eye block.
        let only_vision = !bounds_changed && self.view_sent.as_ref().is_some_and(|sent| {
            ClientView {
                eye_state: view.eye_state,
                ..sent.clone()
            } == *view
        });
        if only_vision {
            let eye = view.eye_state;
            let eye_mob = view.mob;
            let eye_atom = view.eye;
            let sent = view.clone();
            // Of the eye block's values only the glide size is compared with
            // what was sent; eye_flags and view_mode ride on the next frame
            // that carries the eye block (byond-re 101e4d00).
            if self.view_sent.as_ref().is_some_and(|old| old.eye_state.pixel != eye.pixel) {
                self.sync_objects(world, None);
            }
            let glided = self
                .view_sent
                .as_ref()
                .is_some_and(|old| old.eye_state.glide_size.to_bits() != eye.glide_size.to_bits());
            let delta = self.take_vision(&eye, Some(prev_position));
            if glided {
                let (record, mode) = self.take_self_record(Some(world), eye_mob, eye_atom);
                self.send(
                    S2C_WORLDSTATE,
                    &world.glide_body(
                        x, y, viewport, &eye, &delta, record, mode, eye_mob, eye_atom,
                    ),
                );
            } else if !delta.is_empty() {
                self.send(S2C_WORLDSTATE, &WireWorld::vision_body(&delta));
                if wire_log_enabled() {
                    self.log(format!("vision update {delta:?}"));
                }
            }
            self.view_sent = Some(sent);
            return true;
        }
        let sent = view.clone();
        let eye = sent.eye_state;
        // The snapshot caches appearance bodies around one estimated player,
        // which is not necessarily where this client's eye is. Publish any body
        // this viewport references before the grids that name its appid.
        let mut needed: Vec<u32> = world
            .view_appids_with(x, y, z, viewport)
            .into_iter()
            .collect();
        needed.push(world.player.appid);
        needed.push(world.client_appid);
        needed.sort_unstable();
        needed.dedup();
        // The turfs of the cells the grid is about to name go out whole (`ensure_turf_look`);
        // for a client that has reported nothing this is the same loop as before.
        let turfs: HashSet<u32> = if self.drops_reported {
            let cells = world.cache_gain(x, y, viewport, (u16::MAX, u16::MAX));
            world.cell_appids(&cells, z).0.into_iter().collect()
        } else {
            HashSet::new()
        };
        let mut whole = HashMap::new();
        for id in needed {
            if turfs.contains(&id) {
                self.ensure_turf_look(&world.appearances, id, &mut whole);
            } else {
                self.ensure_appid(world, id);
            }
        }
        self.trace_turfs_again();
        self.note_map_frame();
        // The client is already in the world; send the new viewport rather than
        // waiting for it to move again. A direction-only change still needs the
        // world state so the sprite turns.
        if bounds_changed {
            self.send(S2C_BOUNDS, &bounds);
        }
        self.send(S2C_MAPGRID, &world.map_grid_body_with(x, y, z, viewport));
        if self.trace.is_some() {
            self.trace_named_cells(world, world.cache_gain(x, y, viewport, (u16::MAX, u16::MAX)), z);
        }
        let mut bound = std::mem::take(&mut self.areas_bound);
        let area_grid = world.turf_grid_body_bound(x, y, z, viewport, &mut bound);
        self.areas_bound = bound;
        let (ox, oy, w, h) = world.cache_rect(x, y, viewport);
        self.cache = Some((ox, oy, z, w, h));
        self.cache_centre = Some((x, y, z));
        self.sync_remote_anchors(world, Some(&area_grid));
        self.sync_objects(world, None);
        self.send_view_origin(world, x, y, viewport);
        let mut delta = self.take_vision(&eye, Some(prev_position));
        if bounds_changed {
            delta.force_eye = true;
        }
        delta.area_changed = self.take_area_change(world, x, y, z);
        let self_appid = self.self_appearance_appid(Some(world), target.mob, dir);
        let (record, mode) = if only_bounds {
            (self.self_rec, SelfRecordMode::Empty)
        } else {
            self.take_self_record(Some(world), target.mob, target.eye)
        };
        self.send(
            S2C_WORLDSTATE,
            &world.worldstate_for_live_eye_mode(
                x, y, z, dir, false, viewport, &eye, record, &delta, self_appid, mode, target.mob,
                target.eye,
            ),
        );
        self.note_view_origin(world, x, y, viewport);
        self.view_sent = Some(sent);
        if wire_log_enabled() {
            self.log(format!(
                "resync view mob={} eye={} to ({x},{y},{z}) viewport={}x{}",
                target.mob, target.eye, viewport.view_w, viewport.view_h
            ));
        }
        true
    }

    pub(super) fn handle_world_resize(
        &mut self,
        world: &WireWorld,
        old_xy: (u16, u16),
        single_axis_growth: bool,
    ) {
        if !self.sent_refresh {
            return;
        }
        let viewport = self.viewport_in(world);
        self.send(0x003e, &world.bounds_body_with(true, viewport));

        // Turf vis_contents records and VIS_TURF items carry flat cell IDs
        // (x + y*width + z*width*height). Stock clears shifted turf holders with
        // appid=0xffff before re-sending them with the new world dimensions.
        let (old_w, old_h) = (u32::from(old_xy.0), u32::from(old_xy.1));
        let (new_w, new_h) = (u32::from(world.width), u32::from(world.height));
        let mut shifted_turfs = Vec::new();
        for (&id, rec) in &self.vis_sent {
            if let crate::net::vis::VisRecord::Turf { x, y, z, .. } = *rec {
                let old_cell = (u32::from(z) * old_h + u32::from(y)) * old_w + u32::from(x);
                let new_cell = (u32::from(z) * new_h + u32::from(y)) * new_w + u32::from(x);
                if old_cell != new_cell || x >= world.width || y >= world.height || z >= world.depth {
                    shifted_turfs.push((id, x, y, z));
                }
            }
        }
        shifted_turfs.sort_unstable();
        for (id, x, y, z) in shifted_turfs {
            self.vis_sent.remove(&id);
            self.vis_resize_clears.push(crate::net::vis::turf_record(x, y, z, 0xffff, Vec::new()));
            self.vis_full = true;
        }
        if !self.vis_remote.is_empty() || !self.vis_remote_sent.is_empty() {
            if old_xy != (world.width, world.height) {
                let mut shifted_remote: Vec<_> = self.vis_remote_sent.keys().copied().collect();
                shifted_remote.sort_unstable_by_key(|&(x, y, z)| (z, y, x));
                for (x, y, z) in shifted_remote {
                    self.vis_resize_clears.push(crate::net::vis::turf_record(x, y, z, 0xffff, Vec::new()));
                }
            }
            self.vis_remote.clear();
            self.vis_remote_sent.clear();
            self.vis_full = true;
        }
        if self.vis_sent.values().any(|rec| {
            matches!(
                rec,
                crate::net::vis::VisRecord::Atom { items, .. }
                    if items.iter().any(|it| it.kind == crate::net::vis::VIS_TURF)
            )
        }) {
            self.vis_full = true;
        }

        let (x, y, z) = (self.player_x, self.player_y, self.player_z);
        if x >= world.width || y >= world.height || z >= world.depth {
            self.cache = None;
            self.view_sent = None;
            self.terrain_animations_seen.clear();
            self.pending_resize_ready = false;
            return;
        }

        let (ox, oy, w, h) = world.cache_rect(x, y, viewport);
        if single_axis_growth {
            if let Some((oox, ooy, oz, ow, oh)) = self.cache {
                if oz == z && (ox, oy, z, w, h) != (oox, ooy, oz, ow, oh) {
                    let mut cells = Vec::new();
                    let mut bindings = Vec::new();
                    let mut whole = HashMap::new();
                    for cy in oy..oy.saturating_add(h).min(world.height) {
                        for cx in ox..ox.saturating_add(w).min(world.width) {
                            let was_in = cx >= oox
                                && cx < oox.saturating_add(ow)
                                && cy >= ooy
                                && cy < ooy.saturating_add(oh)
                                && cx < old_xy.0
                                && cy < old_xy.1;
                            if was_in {
                                continue;
                            }
                            let cell = (u32::from(z) * u32::from(world.height) + u32::from(cy))
                                * u32::from(world.width)
                                + u32::from(cx);
                            let appid = world.turf_appid(cx, cy, z);
                            let area = world.turf_area_index_at_cell(cell as usize).unwrap_or(0xffff);
                            self.ensure_turf_look(&world.appearances, appid, &mut whole);
                            if area != 0xffff
                                && self.areas_bound.insert(area)
                                && let Some(area_appid) = world.area_appids.get(area)
                            {
                                self.ensure_appid(world, area_appid);
                                bindings.push((area, area_appid));
                            }
                            cells.push((cell, appid, area));
                        }
                    }
                    self.trace_turfs_again();
                    self.note_map_frame();
                    for body in WireWorld::cell_refresh_bodies(&cells, &bindings) {
                        self.send(S2C_CELL_REFRESH, &body);
                    }
                    self.cache = Some((ox, oy, z, w, h));
                    self.cache_centre = Some((x, y, z));
                    self.sync_objects(world, None);
                }
            }
            self.pending_resize_ready = true;
            return;
        }

        // Dual-axis change or shrink: stock sends 0x0012 (not 0x0061), 0x0020,
        // 0x0008 (empty if no object deltas), and empty 0x0007, then replays
        // active terrain animations at their new flat cell IDs.
        let cells = world.cache_gain(x, y, viewport, (u16::MAX, u16::MAX));
        let (turfs, areas) = world.cell_appids(&cells, z);
        let mut whole = HashMap::new();
        for id in turfs {
            self.ensure_turf_look(&world.appearances, id, &mut whole);
        }
        self.trace_turfs_again();
        self.note_map_frame();
        self.send(S2C_MAPGRID_RESIZE, &world.map_grid_body_with(x, y, z, viewport));
        for id in areas {
            self.ensure_appid(world, id);
        }
        let mut bound = std::mem::take(&mut self.areas_bound);
        let area_grid = world.turf_grid_body_bound(x, y, z, viewport, &mut bound);
        self.areas_bound = bound;
        self.cache = Some((ox, oy, z, w, h));
        self.cache_centre = Some((x, y, z));
        self.sync_remote_anchors(world, Some(&area_grid));
        let before_objs = self.out.len();
        self.sync_objects(world, None);
        if self.out.len() == before_objs {
            self.send(S2C_INVIEW, &EMPTY_TABLE_BODY);
        }
        self.send(S2C_WORLDSTATE, &EMPTY_TABLE_BODY);
        self.terrain_animations_seen.clear();
        self.pending_resize_ready = false;
    }

    pub(super) fn publish_vis(
        &mut self,
        world: &WireWorld,
        state: &VisState,
        records: &HashMap<u32, WireObject>,
        recycled: &[u32],
        required: VisRequirements,
    ) {
        for id in recycled {
            self.sent_appids.remove(id);
        }
        // A turf reference in 0xd8 is an index, not an appearance. Publish
        // each newly projected cell (or changed cell) before any holder
        // names it. The ordinary map grid still owns its appearance.
        self.vis_full |= self.vis_remote.len() != required.turfs.len();
        self.vis_remote.retain(|coords, _| required.turfs.contains(coords));
        let mut cells = Vec::new();
        let mut areas = Vec::new();
        for (x, y, z) in required.turfs {
            let cell = (u32::from(z) * u32::from(world.height) + u32::from(y))
                * u32::from(world.width) + u32::from(x);
            let appid = world.turf_appid(x, y, z);
            let area = world.turf_area_index_at_cell(cell as usize).unwrap_or(0xffff);
            let previous = self.vis_remote.insert((x, y, z), (appid, area));
            self.vis_full |= previous.is_none();
            if previous.is_some_and(|(old_appid, _)| old_appid != appid) {
                self.vis_touched.extend(
                    state.turfs.range((z, y, x, 0)..=(z, y, x, u32::MAX)).map(|p| p.3),
                );
            }
            // Recycled numeric IDs need their new body even when the ID did not change.
            self.ensure_appid(world, appid);
            if previous == Some((appid, area)) && self.cache == self.vis_cache_seen { continue; }
            self.ensure_cell_look(&world.appearances, appid);
            if let Some(area_appid) = world.area_appids.get(area)
                && self.areas_bound.insert(area)
            {
                self.ensure_appid(world, area_appid);
                areas.push((area, area_appid));
            }
            cells.push((cell, appid, area));
        }
        for body in WireWorld::cell_refresh_bodies(&cells, &areas) {
            self.send(S2C_CELL_REFRESH, &body);
        }
        let old = if self.vis_required.is_empty() && required.movables.is_empty() {
            crate::net::snapshot::Shared::default()
        } else {
            let next = crate::net::snapshot::Shared::from(required.movables);
            let old = std::mem::replace(&mut self.vis_required, next);
            self.vis_full |= *old != *self.vis_required;
            old
        };
        let mut updates = Vec::new();
        let ordered: std::collections::BTreeSet<_> = self.vis_required.iter().copied().collect();
        for id in ordered {
            if self.self_mob == Some(id)
                || self.hud_by_object.contains_key(&id)
            {
                continue;
            }
            if let Some(record) = records.get(&id) {
                let table = Table::for_kind(record.kind);
                if self.held.get(&(table, record.reference)) != Some(&Held::of(record)) {
                    self.ensure_appid(world, record.appid);
                    updates.push(record);
                }
            }
        }
        self.send_frames(WireWorld::object_frames(&updates));
        for record in updates {
            self.hold(Table::for_kind(record.kind), record);
        }
        let unsent = self.sync_vis(world, state);
        // Remove only this connection's visual ownership; another holder may
        // still use the same child, and the VM atom remains alive.
        let mut gone = Vec::new();
        let mut removed: Vec<_> = old.difference(&self.vis_required).copied().collect();
        removed.sort_unstable();
        for id in removed {
            if !self.vis_root(world, id)
                && let Some(record) = self.unhold(id)
            {
                gone.push(record);
            }
        }
        for table in [Table::Obj, Table::Mob] {
            let refs: Vec<_> = gone
                .iter()
                .filter(|(t, _, _)| *t == table)
                .map(|&(_, reference, key)| (reference, key))
                .collect();
            self.send_frames(WireWorld::offview_frames(table, &refs));
        }
        note_unsent_vis(unsent);
    }

    pub(super) fn object_deltas(&mut self, world: &WireWorld, changed: &[u32], deleted: &[u32]) {
        if !deleted.is_empty() {
            self.forget_objects(deleted);
        }
        if !changed.is_empty() {
            self.sync_objects(world, Some(changed));
        } else if !deleted.is_empty() && !self.remote_anchors.is_empty() {
            self.sync_remote_anchors(world, None);
        }
    }

    pub(super) fn teleport(
        &mut self,
        world: &WireWorld,
        id: u32,
        (x, y, z): (u16, u16, u16),
        mob_mapped: bool,
    ) {
        let mut eye = self
            .view
            .as_ref()
            .map(|view| view.eye_state)
            .unwrap_or_else(|| world.eye_state());
        let eye_atom = self.view.as_ref().map_or(id, |view| view.eye);
        eye.eye_ref = wire_eye_ref(world, eye_atom, id);
        // A teleport can be the first notification that the mob entered a
        // container, so arm its one bare record here too.
        self.note_self_change(id, eye_atom, mob_mapped);
        let view = self.viewport_in(world);
        let prev = (self.player_x, self.player_y);
        self.player_x = x;
        self.player_y = y;
        self.player_z = z;
        if let Some(view) = self.view.as_mut() {
            view.focus_turf(i32::from(x) + 1, i32::from(y) + 1, i32::from(z) + 1);
            view.mob_mapped = mob_mapped;
        }
        self.follow_eye(world, x, y, z, view);
        self.send_view_origin(world, x, y, view);
        self.sync_objects(world, None);
        let mut delta = self.take_vision(&eye, Some(prev));
        delta.area_changed = self.take_area_change(world, x, y, z);
        let (record, mode) = self.take_self_record(Some(world), id, eye_atom);
        let worldstate = world.teleport_worldstate_body_with_eye(
            (x, y, z),
            prev,
            view,
            record,
            &eye,
            &delta,
            mode,
            id,
            eye_atom,
        );
        self.send(S2C_WORLDSTATE, &worldstate);
        self.note_view_origin(world, x, y, view);
        if self.cache.is_some() && let Some(view) = self.view.clone() {
            // The compact frames already moved the camera; do not let the
            // generic view sync send a second full viewport refresh. Without a map
            // cache there is no map behind them (a replacement snapshot or a removed
            // level forgot it): the view stays unsent and that sync sends the map.
            self.view_sent = Some(view);
        }
        if crate::net::trace("map") {
            eprintln!("[map] teleport mob={id} to ({x},{y},{z})");
        }
    }

    pub(super) fn project_position(&mut self, x: u16, y: u16, z: u16) {
        self.player_x = x;
        self.player_y = y;
        self.player_z = z;
        if let Some(view) = self.view.as_mut() {
            view.focus_turf(i32::from(x) + 1, i32::from(y) + 1, i32::from(z) + 1);
        }
    }

    pub(super) fn moved(
        &mut self,
        world: Option<&WireWorld>,
        mob: u32,
        (x, y, z): (u16, u16, u16),
        dir: u8,
    ) -> bool {
        // A move must not silently turn an eye on another atom back into the mob.
        // Capture it before `focus_mob` and use both ids in the world state.
        let eye_atom = self.view.as_ref().map_or(mob, |view| view.eye);
        let self_appid = self.self_appearance_appid(world, mob, dir);
        let prev_position = (self.player_x, self.player_y);
        self.player_x = x;
        self.player_y = y;
        self.player_z = z;
        self.player_dir = dir;
        let view = self.view.get_or_insert_with(|| {
            world.map_or_else(
                || ClientView {
                    mob,
                    eye: mob,
                    mob_mapped: true,
                    x,
                    y,
                    z,
                    dir,
                    eye_state: EyeState::default(),
                    view_w: 0,
                    view_h: 0,
                    win_w: 0,
                    win_h: 0,
                    margin: crate::net::wire::BASE_MARGIN,
                },
                |world| ClientView::new(world),
            )
        });
        view.focus_mob(mob);
        view.eye = eye_atom;
        view.focus_turf(i32::from(x) + 1, i32::from(y) + 1, i32::from(z) + 1);
        view.dir = dir;
        let Some(snapshot) = world else {
            self.send(S2C_APPEARANCE, world::appearance_for_dir(dir));
            self.send(S2C_WORLDSTATE, &world::worldstate_for_move(dir, x, y));
            self.send(S2C_STAT_PANEL, world::stat_for_dir(dir));
            return true;
        };
        if !self.sent_refresh {
            // The world burst reads the position when it goes out.
            return true;
        }
        let me = self.self_rec;
        // The stepped appid belongs to this connection, not to the shared boot
        // map. Fall back to the snapshot only before the client has a live
        // identity body.
        let appid = self
            .identity_appid
            .unwrap_or_else(|| snapshot.player_appid(dir));
        // The lobby fixture binds the client to the captured player. Rebind to
        // the real VM mob the first time the desktop player moves.
        if !self.vm_bound {
            self.send(S2C_REFBIND, &WireWorld::refbind_body(me.reference, appid));
            self.vm_bound = true;
        }
        // `ServerSendAppearanceMsg` (101e05e0) publishes a body only when this
        // link has not already been sent that appid. The live identity body is
        // this client's own look; the snapshot body is only the boot preview's.
        if !self.sent_appids.contains(&appid) {
            if self.identity_appid == Some(appid) {
                if let Some(body) = self.identity_body.clone() {
                    self.send_appearance(snapshot, &body);
                    self.sent_appids.insert(appid);
                }
            } else if let Some(body) = snapshot.appearance_body(appid) {
                self.send_appearance(snapshot, body);
                self.sent_appids.insert(appid);
            }
        }
        let viewport = self.viewport_in(snapshot);
        let mut eye = self
            .view
            .as_ref()
            .map(|view| view.eye_state)
            .unwrap_or_else(|| snapshot.eye_state());
        eye.eye_ref = wire_eye_ref(snapshot, eye_atom, mob);
        self.follow_eye(snapshot, x, y, z, viewport);
        self.send_view_origin(snapshot, x, y, viewport);
        // Send any refreshed eye map record before the `0x0007` that may have
        // to replace the mob's self record because of it.
        self.sync_objects(snapshot, None);
        let mut delta = self.take_vision(&eye, Some(prev_position));
        delta.area_changed = self.take_area_change(snapshot, x, y, z);
        let (record, mode) = self.take_self_record(Some(snapshot), mob, eye_atom);
        self.send(
            S2C_WORLDSTATE,
            &snapshot.worldstate_for_live_eye_mode(
                x, y, z, dir, false, viewport, &eye, record, &delta, self_appid, mode, mob,
                eye_atom,
            ),
        );
        self.note_view_origin(snapshot, x, y, viewport);
        // The stat panel learns the new loc from the next stat cycle's frame
        // (section 8): DD sends `0x006a` only at the end of a cycle.
        // As in `teleport`: a link whose map cache was forgotten still needs its map.
        if self.cache.is_some() && let Some(view) = self.view.clone() {
            self.view_sent = Some(view);
        }
        if wire_log_enabled() {
            self.log(format!("move mob={mob} dir={dir} to ({x},{y},{z})"));
        }
        true
    }

    pub(super) fn step_eye(
        &mut self,
        mob: u32,
        eye_atom: u32,
        mob_mapped: bool,
        dir: u8,
        eye: Option<EyeState>,
    ) {
        // Containment is read from the VM independently of whether an eye
        // state could be built, so a bare record must not wait on `eye`.
        self.note_self_change(mob, eye_atom, mob_mapped);
        if let Some(view) = self.view.as_mut() {
            view.eye = eye_atom;
            view.mob_mapped = mob_mapped;
            view.dir = dir;
            if let Some(eye) = eye {
                view.eye_state = eye;
            }
        }
    }

    pub(super) fn image_frame(&mut self, looks: &Looks, pending: PendingImageFrame) {
        use crate::net::images::{
            Out, S2C_IMAGE_CREATE, S2C_IMAGE_DELETE, S2C_IMAGE_MODIFY, delete_body,
        };
        match pending.frame {
            Out::Create { image, flush } => {
                self.ensure_look(looks, image.appid);
                if !flush.is_empty() {
                    let ids: Vec<u32> = flush.iter().map(|gone| gone.image_id).collect();
                    self.send(S2C_IMAGE_DELETE, &delete_body(&ids));
                }
                self.send(S2C_IMAGE_CREATE, &image.body());
            }
            Out::Modify(image) => {
                self.ensure_look(looks, image.appid);
                self.send(S2C_IMAGE_MODIFY, &image.body());
            }
            Out::Delete(images) => {
                let ids: Vec<u32> = images.iter().map(|gone| gone.image_id).collect();
                self.send(S2C_IMAGE_DELETE, &delete_body(&ids));
            }
        }
        // The removed image's children go out with the `0x0034`, as in DD's
        // immediate rescan. Waiting for the end-of-tick state pass leaves the
        // old radial slices clickable for another network pass.
        if let Some(retracted) = pending.retracted {
            Server::send_image_retractions(
                self,
                retracted
                    .get()
                    .expect("image deletion prepared before send"),
            );
        }
        // The image frame named child refs; only now do those children get their
        // appearance and atom records. Sending them earlier makes stock
        // DreamSeeker ignore the blank holder's slices instead of drawing them.
        for record in &pending.children {
            let table = Table::for_kind(record.kind);
            if self.held.get(&(table, record.reference)) != Some(&Held::of(record)) {
                self.ensure_look(looks, record.appid);
                self.send_frames(WireWorld::object_frames(std::slice::from_ref(&record)));
                self.hold(table, record);
            }
            // Several images can name the same child. Remember provenance on
            // every publish, not just when this frame created the record, so
            // removing the last image that names it still retracts it.
            self.image_children
                .insert(record.object_id, (table, record.reference));
            // TG animates the slice in SetElement() before show_to() publishes
            // it as the holder image's vis_contents child. DD's image sender
            // sends the child's cached list once the record lands, so queue the
            // newly named child for the animation replay at the end of the pass.
            self.anim_pending.push(record.object_id);
        }
    }

    pub(super) fn reconcile_children(
        &mut self,
        world: &WireWorld,
        wanted: Option<&HashMap<u32, (Table, u32)>>,
    ) {
        let mut stale: Vec<(u32, Table, u32)> = self
            .image_children
            .iter()
            .filter(|(object, record)| wanted.map_or(true, |w| w.get(object) != Some(record)))
            .map(|(&object, &(table, reference))| (object, table, reference))
            .collect();
        if stale.is_empty() {
            return;
        }
        stale.sort_by_key(|&(object, _, _)| object);
        let mut retracted = Vec::new();
        for (object, table, reference) in stale {
            self.image_children.remove(&object);
            // Another image, an ordinary vis holder or a live map record can
            // still make this atom visible; only its image provenance ends.
            if self.vis_required.contains(&object)
                || self.vis_root(world, object)
                || world
                    .objects
                    .get(object)
                    .is_some_and(|o| self.caches_cell(o.x, o.y, o.z))
            {
                continue;
            }
            if self.held_by_object.get(&object) != Some(&(table, reference)) {
                continue;
            }
            let Some(record) = self.held.get(&(table, reference)) else {
                continue;
            };
            retracted.push(ImageRetraction {
                object,
                table,
                reference,
                key: record.key,
            });
        }
        Server::send_image_retractions(self, &retracted);
    }

    pub(super) fn animation(
        &mut self,
        looks: &Looks,
        object: u32,
        frame: &AnimFrame,
        send_time: f64,
        published_target: Option<(u8, u32, u16)>,
    ) {
        use crate::net::animate::{S2C_ANIMATE, animate_body};
        if !self.sent_refresh {
            return;
        }
        let hud = self.hud_by_object.get(&object)
            .map(|p| (p.kind, p.ref_id, p.ver));
        let target = (self.vm_client == Some(object)).then_some((5, 0, 0)).or(hud)
            .or_else(|| {
                (self.self_mob == Some(object)).then_some((
                    3u8,
                    self.self_rec.reference,
                    self.self_rec.key,
                ))
            })
            .or_else(|| {
                let &(table, reference) = self.held_by_object.get(&object)?;
                let key = self.held.get(&(table, reference))?.key;
                Some((if table == Table::Mob { 3 } else { 2 }, reference, key))
            })
            .or(published_target);
        let Some((kind, reference, ver)) = target else {
            return;
        };
        for step in &frame.steps {
            self.ensure_look(looks, step.from);
            self.ensure_look(looks, step.to);
        }
        self.send(
            S2C_ANIMATE,
            &animate_body(
                kind,
                reference,
                ver,
                frame.continued,
                &frame.steps,
                send_time,
            ),
        );
        self.anim_delivered.insert(object);
    }

    /// The record this connection holds for `object`, as array ten of a record
    /// frame names it: a screen object by the key of its `0x0008` record, the
    /// own mob by its `0x0007` record, anything else by the record it holds.
    fn particle_record(&self, object: u32) -> Option<(Table, u32, u16)> {
        if let Some(p) = self.hud_by_object.get(&object) {
            return Some((Table::for_wire_kind(p.kind), p.ref_id, p.key));
        }
        if self.self_mob == Some(object) {
            return Some((Table::Mob, self.self_rec.reference, self.self_rec.key));
        }
        let &(table, reference) = self.held_by_object.get(&object)?;
        Some((table, reference, self.held.get(&(table, reference))?.key))
    }

    /// Bring the particles this connection was sent in line with `defs` (VM
    /// object id to its current `/particles` definition).
    ///
    /// A record the connection holds gets its definition once, the whole
    /// definition again when it changes, and particle id `0xffff` when the
    /// atom stops having one. A record the connection lost took its emitter
    /// with it on the client, so nothing is sent for it; when the record comes
    /// back (under any key) it gets the definition again.
    #[cfg(test)]
    pub(super) fn publish_particles(&mut self, defs: &ParticleDefs) {
        self.particles_records_dirty = true;
        self.publish_particles_versioned(self.particles_version_seen, defs);
    }

    pub(super) fn publish_particles_versioned(&mut self, version: u64, defs: &ParticleDefs) {
        use crate::net::wire::particles::{frames, Record};
        if !self.sent_refresh {
            return;
        }
        if self.particles_version_seen == version && !self.particles_records_dirty {
            return;
        }
        self.particles_version_seen = version;
        self.particles_records_dirty = false;
        let mut out: Vec<(Table, Record)> = Vec::new();
        let sent = std::mem::take(&mut self.particles_sent);
        for (object, (record, old)) in sent {
            if self.particle_record(object) != Some(record) {
                continue;
            }
            if defs.contains_key(&object) {
                self.particles_sent.insert(object, (record, old));
            } else {
                let (table, reference, key) = record;
                out.push((table, Record { reference, key, definition: None }));
            }
        }
        for (&object, definition) in defs {
            let Some(record) = self.particle_record(object) else {
                continue;
            };
            let previous = self.particles_sent.get(&object).map(|(_, old)| old.clone());
            if previous.as_ref().is_some_and(|old| Arc::ptr_eq(old, definition) || **old == **definition) {
                continue;
            }
            let (table, reference, key) = record;
            out.push((table, Record { reference, key, definition: Some(definition.clone()) }));
            self.particles_sent.insert(object, (record, definition.clone()));
        }
        if out.is_empty() {
            return;
        }
        for table in [Table::Obj, Table::Mob] {
            let records: Vec<Record> = out
                .iter()
                .filter(|(t, _)| *t == table)
                .map(|(_, record)| record.clone())
                .collect();
            self.send_frames(frames(table, &records));
        }
    }

    pub(super) fn flick(&mut self, world: Option<&WireWorld>, object: u32, kind: u8, effect: &FlickIcon) {
        let mut target_kind = kind;
        let mut ref_id = object;
        let mut aux = 1u16;
        let mut appid = 0xffffu32;
        let mut icon = 0xffffu32;
        let mut found = false;
        if let Some(p) = self.hud_by_object.get(&object) {
            target_kind = p.kind;
            ref_id = p.ref_id;
            aux = p.ver;
            appid = p.appid;
            icon = p.icon;
            found = true;
        }
        if !found {
            if let Some(w) = world {
                // The `aux` word is the record's generation key, as the
                // HUD path's `ver` is.
                let mapped = if self.self_mob == Some(object) {
                    let appid = self
                        .identity_appid
                        .unwrap_or_else(|| w.player_appid(self.player_dir));
                    Some((self.self_rec.reference, self.self_rec.key, appid))
                } else {
                    self.held_by_object
                        .get(&object)
                        .and_then(|k| self.held.get(k).map(|h| (k.1, h.key, h.appid)))
                };
                if let Some((mapped_ref, key, mapped_appid)) = mapped {
                    ref_id = mapped_ref;
                    aux = key;
                    appid = mapped_appid;
                    icon = w
                        .appearance_body(appid)
                        .map(appearance_icon)
                        .unwrap_or(0xffff);
                    found = true;
                }
            }
        }
        if !found {
            return;
        }
        // Stock sends the target bind for objs/mobs; turfs and areas get
        // only the state frame. Mob state frames use kind 0, not 3.
        if target_kind == 2 || target_kind == 3 {
            self.send(
                S2C_FLICK_TARGET,
                &flick_target(target_kind, ref_id, aux, appid),
            );
        }
        let state_kind = if target_kind == 3 { 0 } else { target_kind };
        self.send(
            S2C_FLICK_STATE,
            &match effect {
                FlickIcon::State(state) => flick_state(state, state_kind, ref_id, icon, aux),
                FlickIcon::Resource(ordinal) => flick_resource(*ordinal, state_kind, ref_id, aux),
            },
        );
    }

    pub(super) fn sound(&mut self, sound: &SoundFields) {
        let atom = sound.atom.and_then(|(object, kind)| {
            if self.self_mob == Some(object) {
                return Some(SoundAtomRef {
                    kind,
                    ref_id: self.self_rec.reference,
                    key: self.self_rec.key,
                });
            }
            if let Some(p) = self.hud_by_object.get(&object) {
                return Some(SoundAtomRef {
                    kind: p.kind,
                    ref_id: p.ref_id,
                    key: p.ver,
                });
            }
            self.held_by_object.get(&object).and_then(|k| {
                self.held.get(k).map(|h| SoundAtomRef {
                    kind,
                    ref_id: k.1,
                    key: h.key,
                })
            })
        });
        if sound.atom.is_some() && atom.is_none() && wire_log_enabled() {
            self.log(
                "[rustyond] sound atom unknown to this client; 0x400 block omitted".to_string(),
            );
        }
        self.send(S2C_SOUND, &sound_play(sound, atom));
    }
}
