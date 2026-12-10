use super::*;

impl Lighting {
    pub(crate) fn receiver_at(&self, id: u32) -> bool {
        let (x, y, z) = crate::engine::tiles::tile_xyz(id);
        self.receivers.has((i32::from(x), i32::from(y), i32::from(z)))
    }

    pub(super) fn invalidate_all(&mut self) {
        self.pending.extend(self.sources.keys());
    }

    pub(super) fn invalidate_point(&mut self, p: Coords) {
        if let Some(ids) = self.watchers.get_mut(&page(p)) {
            // Once queued, all subsequent writes are covered by the next cast.
            // Publication re-arms this source on the pages it actually read.
            ids.retain(|id| {
                if self.effects[id].watches(p) {
                    self.pending.insert(*id);
                    false
                } else {
                    true
                }
            });
        }
    }

    fn invalidate_turf(&mut self, world: &WorldState, id: u32) {
        if let Some(p) = world.grid.borrow().positions.coords(id) {
            self.invalidate_point(p);
        }
    }

    pub(crate) fn area_changed(&mut self, world: &WorldState, id: u32) {
        if let Some(p) = world.grid.borrow().positions.coords(id) {
            self.invalidate_point(p);
            if self.receivers.has(p) {
                self.dirty.set(p, true);
            }
        }
    }

    pub(crate) fn resize(&mut self, world: &WorldState) {
        let (w, h, d) = world.grid.borrow().dimensions;
        let previous = std::mem::replace(&mut self.dimensions, (w, h, d));
        // Stack and shaft destinations are validated against the live dimensions.
        // An appended plane has no incoming link until registration invalidates it.
        if previous.0 == w && previous.1 == h && previous.2 < d {
            return;
        }
        // Pure growth keeps every existing holder, receiver, dirty tile and link
        // inside bounds. Only sources that may have sampled out-of-bounds cells
        // across the old east or north border need recasting.
        if w >= previous.0 && h >= previous.1 && d >= previous.2 {
            let x_grew = w > previous.0;
            let y_grew = h > previous.1;
            let edge_px = previous.0 / SIDE;
            let edge_py = previous.1 / SIDE;
            for (&(px, py, _), ids) in &self.watchers {
                if (x_grew && px >= edge_px) || (y_grew && py >= edge_py) {
                    self.pending.extend(ids.iter().copied());
                }
            }
            return;
        }
        self.holders.resize((w, h, d));
        let inside = |(x, y, z): Coords| {
            (1..=w).contains(&x) && (1..=h).contains(&y) && (1..=d).contains(&z)
        };
        for tiles in [&mut self.receivers, &mut self.dirty] {
            tiles.0.retain(|&key, mask| {
                for i in mask.indices() {
                    if !inside(position(key, i)) {
                        mask.set(i, false);
                    }
                }
                *mask != Mask::default()
            });
        }
        self.topology.levels.retain(|&z, links| {
            if links.1 > d {
                links.1 = 0;
            }
            if links.2 > d {
                links.2 = 0;
            }
            z <= d
        });
        self.topology.retain_links(|p, links| {
            links.above = links.above.filter(|p| inside(*p));
            links.below = links.below.filter(|p| inside(*p));
            inside(p)
        });
        self.invalidate_all();
    }

    fn replace_region(&mut self, r: Rect, retiring: bool) {
        self.holders.release(r);
        let (x0, y0, z) = (i32::from(r.x), i32::from(r.y), i32::from(r.z));
        let (x1, y1) = (x0 + i32::from(r.w), y0 + i32::from(r.h));
        let inside = |(x, y, cz): Coords| cz == z && (x0..x1).contains(&x) && (y0..y1).contains(&y);
        for px in x0 / SIDE..=(x1 - 1) / SIDE {
            for py in y0 / SIDE..=(y1 - 1) / SIDE {
                self.invalidate((px, py, z));
            }
        }
        let mut affected = BTreeSet::new();
        self.receivers
            .rectangle((x0, y0, z), x1 - 1, y1 - 1, false, |_, _| {});
        self.dirty
            .rectangle((x0, y0, z), x1 - 1, y1 - 1, false, |_, _| {});
        // Packed turf IDs are contiguous within a row. The rectangle is
        // guaranteed free of movables by level::Rect::empty.
        let mut removed = BTreeSet::new();
        for y in r.y..r.y + r.h {
            let first = crate::engine::tiles::tile_id(r.x, y, r.z);
            let last = first + u32::from(r.w - 1);
            removed.extend(self.sources.range(first..=last).map(|(&id, _)| id));
            removed.extend(self.pending.range(first..=last));
        }
        for id in removed {
            self.sources.remove(&id);
            self.pending.remove(&id);
            if let Some(effect) = self.effects.remove(&id) {
                for key in effect.watched {
                    self.unwatch(key, id);
                }
                for key in effect.pages.into_keys() {
                    self.pages.get_mut(&key).unwrap().sources.remove(&id);
                    affected.insert(key);
                }
            }
        }
        // A terrain install replaces the turf at a still-live coordinate.
        // External shafts and shifted reservations continue to point there.
        // A release gives the slot back and must sever incoming links too.
        self.topology.retain_links(|p, links| {
            if retiring {
                links.above = links.above.filter(|q| !inside(*q));
                links.below = links.below.filter(|q| !inside(*q));
            }
            !inside(p)
        });
        for key in affected {
            let page = &self.pages[&key];
            if !page.sources.is_empty() {
                self.pending.extend(&page.sources);
                continue;
            }
            // Last contributor left. Neighbours sharing these corners can
            // outlive the released slot and must receive their new dark look.
            let old = self.pages.remove(&key).unwrap();
            for (i, &raw) in old.sums.iter().enumerate() {
                if raw == [0.; 3] {
                    continue;
                }
                let (x, y, z) = position(key, i);
                for p in [(x, y, z), (x + 1, y, z), (x, y + 1, z), (x + 1, y + 1, z)] {
                    if self.receivers.has(p) {
                        self.dirty.set(p, true);
                    }
                }
            }
        }
    }
}

impl WorldState {
    pub(crate) fn light_plane_registered(&self, rect: Rect) -> bool {
        let (w, h, _) = self.grid.borrow().dimensions;
        if (rect.x, rect.y, i32::from(rect.w), i32::from(rect.h)) != (1, 1, w, h) {
            return false;
        }
        let z = i32::from(rect.z);
        self.lighting.get().is_some_and(|reg| {
            reg.borrow()
                .topology
                .levels
                .iter()
                .any(|(&level, &(enabled, below, above))| {
                    (level == z && (enabled || below != 0 || above != 0))
                        || below == z
                        || above == z
                })
        })
    }
    pub(crate) fn light_below_z(&self, z: i32) -> Option<Option<u16>> {
        let reg = self.lighting.get()?;
        let lights = reg.borrow();
        lights
            .topology
            .levels
            .get(&z)
            .map(|&(_, below, _)| u16::try_from(below).ok().filter(|&b| b >= 1))
    }

    pub(crate) fn light_cleanup_cells(
        &self,
        rect: Rect,
        receivers: bool,
        mut visit: impl FnMut(u32, bool, bool),
    ) {
        let Some(reg) = self.lighting.get() else {
            return;
        };
        let lights = reg.borrow();
        for y in rect.y..rect.y + rect.h {
            let first = crate::engine::tiles::tile_id(rect.x, y, rect.z);
            for (&id, _) in lights.sources.range(first..=first + u32::from(rect.w - 1)) {
                visit(id, true, false);
            }
        }
        let tiles = self.tiles.as_deref();
        let depth = tiles.map_or(0, |t| t.dims().2);
        let native_st = |id: u32| tiles.is_some_and(|t| t.see_through.is_tile(t, id));
        let mut linked_zs = Vec::new();
        let rz = i32::from(rect.z);
        for (&level, &(_, below, above)) in &lights.topology.levels {
            let candidates = if level == rz {
                [below, above]
            } else if below == rz || above == rz {
                [level, 0]
            } else {
                [0, 0]
            };
            for nz in candidates {
                if let Ok(nz16) = u16::try_from(nz)
                    && nz16 >= 1
                    && nz16 <= depth
                    && nz16 != rect.z
                    && !linked_zs.contains(&nz16)
                {
                    linked_zs.push(nz16);
                }
            }
        }
        for id in rect.ids() {
            let (x, y, z) = crate::engine::tiles::tile_xyz(id);
            let p = (i32::from(x), i32::from(y), i32::from(z));
            let tile_oblig = lights.topology.tiles.get(&p).is_some_and(|row| {
                receivers || !(row.declared && native_st(id))
            });
            let incoming_oblig = lights.topology.incoming.get(&p).is_some_and(|&count| {
                if receivers {
                    return count != 0;
                }
                let mut native_count = 0usize;
                for &nz in &linked_zs {
                    let other_id = crate::engine::tiles::tile_id(x, y, nz);
                    let other_p = (p.0, p.1, i32::from(nz));
                    if native_st(other_id)
                        && let Some(row) = lights.topology.tiles.get(&other_p)
                        && row.declared
                    {
                        if row.below == Some(p) {
                            native_count += 1;
                        }
                        if row.above == Some(p) {
                            native_count += 1;
                        }
                    }
                }
                count > native_count
            });
            if tile_oblig || incoming_oblig {
                visit(id, false, false);
            }
            if receivers && lights.receivers.has(p) {
                visit(id, false, true);
            }
        }
    }
    pub(crate) fn light_replace_region(&self, r: Rect, retiring: bool) {
        if let Some(reg) = self.lighting.get() {
            reg.borrow_mut().replace_region(r, retiring);
        }
        if retiring {
            self.light_release_plane(r);
        }
    }
    pub(crate) fn light_release_plane(&self, r: Rect) {
        if let Some(reg) = self.lighting.get() {
            let mut lights = reg.borrow_mut();
            let (w, h, _) = self.grid.borrow().dimensions;
            if (r.x, r.y, i32::from(r.w), i32::from(r.h)) == (1, 1, w, h) {
                let z = i32::from(r.z);
                lights.topology.levels.remove(&z);
                for (_, below, above) in lights.topology.levels.values_mut() {
                    if *below == z {
                        *below = 0;
                    }
                    if *above == z {
                        *above = 0;
                    }
                }
                if let Some(tiles) = self.tiles.as_deref()
                    && tiles.see_through.active()
                {
                    tiles.see_through.bump();
                }
            }
        }
    }
    pub(crate) fn light_deleted(&self, id: u32) {
        if let Some(reg) = self.lighting.get() {
            reg.borrow_mut().remove(id);
        }
    }
    /// Rebuild the ordinary stack row from the installed class. Explicit trait
    /// changes and shifted reservations own their coordinates until replacement.
    pub(crate) fn light_class_links(&self, id: u32) {
        let (Some(tiles), Some(reg)) = (self.tiles.as_deref(), self.lighting.get()) else { return };
        if !crate::engine::level::vertical::aperture(tiles, id) {
            return;
        }
        let (x, y, z) = crate::engine::tiles::tile_xyz(id);
        let p = (i32::from(x), i32::from(y), i32::from(z));
        let mut lights = reg.borrow_mut();
        if lights.topology.tiles.get(&p).is_some_and(|row| !row.declared) {
            return;
        }
        let (_, below, above) = lights.topology.levels.get(&p.2).copied().unwrap_or_default();
        let row = (below > 0 || above > 0).then_some(source::Links {
            transparent: true,
            below: (below > 0).then_some((p.0, p.1, below)),
            above: (above > 0).then_some((p.0, p.1, above)),
            declared: true,
        });
        if lights.topology.set_links(p, row) {
            lights.invalidate_point(p);
            tiles.band_watch.write(id);
            for z in [below, above].into_iter().filter(|z| *z > 0) {
                tiles.band_watch.checked_region(z, p.0, p.1, 1, 1);
            }
        }
    }

    pub(crate) fn light_vertical_counts(&self, id: u32) -> (bool, bool, usize) {
        let Some(reg) = self.lighting.get() else { return (false, false, 0) };
        let (x, y, z) = crate::engine::tiles::tile_xyz(id);
        let p = (i32::from(x), i32::from(y), i32::from(z));
        let lights = reg.borrow();
        let row = lights.topology.tiles.get(&p);
        (row.is_some_and(|r| r.transparent && r.below.is_some()), row.is_some(),
            lights.topology.incoming.get(&p).copied().unwrap_or_default())
    }
    pub(crate) fn light_turf_replaced(&self, id: u32) {
        if let Some(reg) = self.lighting.get() {
            let mut lights = reg.borrow_mut();
            lights.remove(id);
            lights.invalidate_turf(self, id);
            if let Some(p) = self.grid.borrow().positions.coords(id) {
                if lights.holders.forget_replaced(id) {
                    lights.receivers.set(p, false);
                    lights.dirty.set(p, false);
                }
                lights.topology.set_links(p, None);
                if lights.receivers.has(p) {
                    lights.dirty.set(p, true);
                }
            }
        }
    }

    pub(crate) fn light_moved(&self, id: u32, from: Option<u32>, to: Option<u32>) {
        let Some(reg) = self.lighting.get() else {
            return;
        };
        let mut lights = reg.borrow_mut();
        if lights.sources.is_empty() {
            return;
        }
        if lights.sources.contains_key(&id) {
            lights.pending.insert(id);
        }
        // update_light chooses the emitting movable's immediate holder. A
        // directly contained source also moves when that holder moves.
        for &child in self.contents.borrow().get(id) {
            if lights.sources.contains_key(&child) {
                lights.pending.insert(child);
            }
        }
        let has = |ids: &[u32]| {
            ids.iter()
                .find_map(|&f| self.heap().get(id, f))
                .is_some_and(|v| v.truthy())
        };
        if has(&lights.fields.opacity) || has(&lights.fields.luminosity) {
            for turf in from.into_iter().chain(to) {
                lights.invalidate_turf(self, turf);
            }
        }
    }

    pub(crate) fn light_field_changed(&self, id: u32, kind: u8, field: u32) {
        let Some(reg) = self.lighting.get() else {
            return;
        };
        let mut lights = reg.borrow_mut();
        if lights.sources.is_empty() {
            return;
        }
        let f = &lights.fields;
        if !(f.opacity.contains(&field)
            || f.directional.contains(&field)
            || f.luminosity.contains(&field)
            || f.invisibility.contains(&field)
            || ((f.flags.contains(&field) || f.dir.contains(&field))
                && f.opacity
                    .iter()
                    .any(|&key| self.heap().get(id, key).is_some_and(|v| v.truthy()))))
        {
            return;
        }
        match kind {
            0x0b if f.luminosity.contains(&field) => {
                if let Some(tiles) = &self.tiles {
                    let Lighting { watchers, pending, .. } = &mut *lights;
                    tiles.visit_area_pages(id, SIDE, watchers.keys().copied(), |key| {
                        if let Some(ids) = watchers.get(&key) {
                            pending.extend(ids);
                        }
                    });
                } else {
                    lights.invalidate_all();
                }
            }
            0x0a => lights.invalidate_turf(self, id),
            0x08 | 0x09 => {
                if let Some(loc) = self.heap().loc_of(id) {
                    lights.invalidate_turf(self, loc);
                }
            }
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{test_light_call, with_lighting_fixture};
    use crate::runtime::Val;

    #[test]
    fn invalidate_only_sources_that_read_changed_cells_or_levels() {
        with_lighting_fixture(1, |vm, proto| {
            let p = |x, y, z| Val::object(vm.turf_at(x, y, z).unwrap());
            let light = p(2, 2, 1);
            test_light_call(vm, "rd_light_set", &[light, Val::num(2.), Val::num(1.), Val::null()]).unwrap();
            vm.run_tick_window(&[], |_, _| {});
            let registry = vm.world.lighting.get().unwrap();
            let lum = vm.string_ids("luminosity")[0];
            let empty_area = vm.heap().alloc(vm.world.default_area, &[]);
            vm.world.light_field_changed(empty_area, 0x0b, lum);
            vm.world.light_field_changed(p(13, 2, 1).data, 0x0a, lum);
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 0.].map(Val::num)).unwrap();
            assert!(registry.borrow().pending.is_empty());
            vm.world.light_field_changed(p(3, 2, 1).data, 0x0a, lum);
            assert!(registry.borrow().pending.contains(&light.data));
            assert!(!registry.borrow().watchers[&page((3, 2, 1))].contains(&light.data));
            vm.run_tick_window(&[], |_, _| {});
            assert!(registry.borrow().watchers[&page((3, 2, 1))].contains(&light.data));
            vm.world.light_field_changed(proto.area, 0x0b, lum);
            assert!(registry.borrow().pending.contains(&light.data));
        });
    }

    #[test]
    fn area_luminosity_only_invalidates_pages_containing_that_area() {
        with_lighting_fixture(1, |vm, proto| {
            // Grow to 40x40 so two lights live on distinct 16x16 pages.
            let tiles = vm.world.tiles.as_ref().unwrap();
            tiles.resize_xy_with_default(40, 40, Some(proto));
            vm.world.grid.borrow_mut().dimensions = (40, 40, 2);
            let p = |x, y, z| Val::object(vm.turf_at(x, y, z).unwrap());
            let near_origin = p(2, 2, 1);
            let far_corner = p(36, 36, 1);
            test_light_call(vm, "rd_light_set", &[near_origin, Val::num(2.), Val::num(1.), Val::null()]).unwrap();
            test_light_call(vm, "rd_light_set", &[far_corner, Val::num(2.), Val::num(1.), Val::null()]).unwrap();
            vm.run_tick_window(&[], |_, _| {});
            let registry = vm.world.lighting.get().unwrap();
            assert!(registry.borrow().pending.is_empty());

            let ruin_area = vm.heap().alloc(vm.world.default_area, &[]);
            tiles.set_area(far_corner.data, ruin_area);
            let lum = vm.string_ids("luminosity")[0];
            vm.world.light_field_changed(ruin_area, 0x0b, lum);
            let pending = &registry.borrow().pending;
            assert!(pending.contains(&far_corner.data));
            assert!(!pending.contains(&near_origin.data));
        });
    }

    #[test]
    fn xy_growth_only_invalidates_sources_near_the_old_border() {
        with_lighting_fixture(1, |vm, proto| {
            let tiles = vm.world.tiles.as_ref().unwrap();
            tiles.resize_xy_with_default(40, 40, Some(proto));
            vm.world.grid.borrow_mut().dimensions = (40, 40, 2);
            let p = |x, y, z| Val::object(vm.turf_at(x, y, z).unwrap());
            let interior = p(2, 2, 1);
            let east_edge = p(39, 10, 1);
            test_light_call(vm, "rd_light_set", &[interior, Val::num(2.), Val::num(1.), Val::null()]).unwrap();
            test_light_call(vm, "rd_light_set", &[east_edge, Val::num(3.), Val::num(1.), Val::null()]).unwrap();
            vm.run_tick_window(&[], |_, _| {});
            let registry = vm.world.lighting.get().unwrap();
            assert!(registry.borrow().pending.is_empty());

            // Grow X from 40 to 60: interior light at x=2 stays clean, east-edge light recasts.
            tiles.resize_xy_with_default(60, 40, Some(proto));
            vm.world.grid.borrow_mut().dimensions = (60, 40, 2);
            registry.borrow_mut().resize(&vm.world);
            let pending = &registry.borrow().pending;
            assert!(pending.contains(&east_edge.data));
            assert!(!pending.contains(&interior.data));
        });
    }

    #[test]
    fn installing_terrain_keeps_incoming_links_until_the_slot_is_released() {
        with_lighting_fixture(0, |vm, _| {
            let (w, h, _) = vm.world.grid.borrow().dimensions;
            let plane = Rect { z: 1, x: 1, y: 1, w: w as u16, h: h as u16 };
            let above = (3, 3, 2);
            let below = (5, 6, 1); // A shifted reservation.
            let turf = |(x, y, z)| Val::object(vm.turf_at(x, y, z).unwrap());
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 0.].map(Val::num)).unwrap();
            test_light_call(vm, "rd_light_links",
                &[turf(above), Val::num(1.), turf(below), Val::null()]).unwrap();
            test_light_call(vm, "rd_light_links",
                &[turf(below), Val::num(1.), Val::null(), turf(above)]).unwrap();

            vm.world.light_replace_region(plane, false);
            let registry = vm.world.lighting.get().unwrap();
            {
                let lights = registry.borrow();
                assert_eq!(lights.topology.levels.get(&2), Some(&(true, 1, 0)));
                assert_eq!(lights.topology.tiles[&above].below, Some(below));
                assert_eq!(lights.topology.incoming.get(&below), Some(&1));
                assert!(!lights.topology.tiles.contains_key(&below));
            }
            vm.world.light_replace_region(plane, true);
            let lights = registry.borrow();
            assert_eq!(lights.topology.levels.get(&2), Some(&(true, 0, 0)));
            assert_eq!(lights.topology.tiles[&above].below, None);
            assert!(lights.topology.incoming.is_empty());
        });
    }

    #[test]
    fn native_see_through_declared_links_skip_soft_cleanup_but_stay_strict_for_receivers() {
        with_lighting_fixture(0, |vm, proto| {
            let tiles = vm.world.tiles.as_ref().unwrap();
            let upper = vm.turf_at(3, 3, 2).unwrap();
            let lower = vm.turf_at(3, 3, 1).unwrap();
            let st_class = proto.class;
            tiles.vertical.register(st_class, crate::engine::level::vertical::Vertical::Open).unwrap();
            tiles.see_through.register(st_class, true);
            test_light_call(vm, "rd_light_stack", &[2., 1., 1., 0.].map(Val::num)).unwrap();

            let upper_rect = Rect { z: 2, x: 3, y: 3, w: 1, h: 1 };
            let lower_rect = Rect { z: 1, x: 3, y: 3, w: 1, h: 1 };
            let mut soft_upper = Vec::new();
            vm.world.light_cleanup_cells(upper_rect, false, |id, _, _| soft_upper.push(id));
            let mut soft_lower = Vec::new();
            vm.world.light_cleanup_cells(lower_rect, false, |id, _, _| soft_lower.push(id));
            assert!(soft_upper.is_empty(), "declared native see-through upper should have 0 soft obligations: {soft_upper:?}");
            assert!(soft_lower.is_empty(), "floor below declared native see-through should have 0 soft obligations: {soft_lower:?}");

            // Strict mode (receivers=true) still reports both upper and lower links.
            let mut strict_upper = Vec::new();
            vm.world.light_cleanup_cells(upper_rect, true, |id, _, _| strict_upper.push(id));
            let mut strict_lower = Vec::new();
            vm.world.light_cleanup_cells(lower_rect, true, |id, _, _| strict_lower.push(id));
            assert_eq!(strict_upper, vec![upper]);
            assert_eq!(strict_lower, vec![lower]);

            // Removing see_through restores soft cleanup obligations.
            tiles.see_through.register(st_class, false);
            let mut legacy_upper = Vec::new();
            vm.world.light_cleanup_cells(upper_rect, false, |id, _, _| legacy_upper.push(id));
            let mut legacy_lower = Vec::new();
            vm.world.light_cleanup_cells(lower_rect, false, |id, _, _| legacy_lower.push(id));
            assert_eq!(legacy_upper, vec![upper]);
            assert_eq!(legacy_lower, vec![lower]);
        });
    }
}
