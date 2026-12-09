use super::*;
use std::collections::BTreeSet;

type Coords = (u16, u16, u16);

#[derive(Clone, Copy, Debug)]
pub(super) struct RemoteCell {
    look: u32,
    area: u32,
    confirmed: bool,
}

struct RemoteUpdate {
    pos: Coords,
    look: Option<u32>,
    area: Option<u32>,
    area_look: Option<u32>,
}

impl RemoteCell {
    fn changes(
        self,
        pos: Coords,
        previous: Option<Self>,
        area_look: Option<u32>,
    ) -> Option<RemoteUpdate> {
        let old = previous.filter(|cell| cell.confirmed);
        let look = (old.map(|c| c.look) != Some(self.look)).then_some(self.look);
        let area = (old.map(|c| c.area) != Some(self.area)).then_some(self.area);
        (look.is_some() || area.is_some()).then_some(RemoteUpdate {
            pos,
            look,
            area,
            area_look,
        })
    }
}

fn write_coords(w: &mut Writer, (x, y, z): Coords) {
    w.u8(0).u16le(x).u16le(y).u16le(z);
}

impl MapLink {
    pub(super) fn draw_view(&self, world: &WireWorld, view: Viewport) -> crate::net::ids::DrawRect {
        let pixel = self.view.as_ref().map_or([0; 4], |v| v.eye_state.pixel);
        world.draw_view_offset(self.player_x, self.player_y, view, pixel)
    }

    pub(super) fn note_remote_anchor(&mut self, pos: Coords) {
        self.remote_anchors.entry(pos).or_insert(RemoteCell {
            look: 0xffff,
            area: 0xffff,
            confirmed: false,
        });
    }

    pub(super) fn map_root_visible(&self, world: &WireWorld, object: &WireObject) -> bool {
        let Some((ox, oy, z, w, h)) = self.cache else {
            return false;
        };
        let eye = self.draw_view(world, self.viewport_in(world));
        world
            .objects
            .drawn_in_rect_one(object, ox, oy, w, h, z, eye)
    }

    /// A large movable contributes its anchor turf to the link's remote set,
    /// including when the anchor is also supplied by a regular grid. Several
    /// movables can keep the same turf alive. The grid pass announces new cells,
    /// and the next incremental publication confirms them (DD 516.1689).
    pub(super) fn sync_remote_anchors(&mut self, world: &WireWorld, area_grid: Option<&[u8]>) {
        let eye = self.draw_view(world, self.viewport_in(world));
        let candidates = world.objects.remote_in_rect(eye, self.player_z);
        if candidates.is_empty() && self.remote_anchors.is_empty() {
            if let Some(grid) = area_grid {
                self.send(S2C_TURFGRID, grid);
            }
            return;
        }
        let coords: BTreeSet<_> = candidates.into_iter().map(|o| (o.x, o.y, o.z)).collect();
        let mut removed = Vec::new();
        self.remote_anchors.retain(|pos, _| {
            let keep = area_grid.is_some() || coords.contains(pos);
            if !keep {
                removed.push(*pos);
            }
            keep
        });
        // Keep frames below the normal map packet size even for a large custom view.
        for group in removed.chunks(4096) {
            let mut w = Writer::new();
            w.u8(0).u16le(group.len() as u16);
            for &pos in group {
                write_coords(&mut w, pos);
            }
            self.send(S2C_REMOTE_REMOVE, &w.buf);
        }
        let mut updates = Vec::new();
        for pos @ (x, y, z) in coords {
            let cell = (usize::from(z) * usize::from(world.height) + usize::from(y))
                * usize::from(world.width)
                + usize::from(x);
            let look = world.turf_appid(x, y, z);
            let area = world.turf_area_index_at_cell(cell).unwrap_or(0xffff);
            let cell = RemoteCell {
                look,
                area,
                confirmed: area_grid.is_none(),
            };
            let old = self.remote_anchors.get(&pos).copied();
            if let Some(update) = cell.changes(pos, old, world.area_appids.get(area)) {
                self.remote_anchors.insert(pos, cell);
                updates.push(update);
            }
        }
        self.send_remote_updates(&world.appearances, &updates, area_grid);
    }

    pub(super) fn update_remote_cell(
        &mut self,
        looks: &Looks,
        pos: Coords,
        look: u32,
        area: u32,
        binding: Option<u32>,
    ) {
        let Some(old) = self.remote_anchors.get_mut(&pos) else {
            return;
        };
        let cell = RemoteCell {
            look,
            area,
            confirmed: true,
        };
        if let Some(update) = cell.changes(pos, Some(*old), binding) {
            *old = cell;
            self.send_remote_updates(looks, &[update], None);
        }
    }

    fn send_remote_updates(
        &mut self,
        looks: &Looks,
        updates: &[RemoteUpdate],
        grid: Option<&[u8]>,
    ) {
        for group in updates.chunks(4096) {
            let mut turfs = Writer::new();
            for update in group {
                if let Some(look) = update.look {
                    self.ensure_look(looks, look);
                    write_coords(&mut turfs, update.pos);
                    turfs.u32le(look);
                }
            }
            if !turfs.buf.is_empty() {
                self.send(S2C_REMOTE_TURFS, &turfs.buf);
            }
        }
        if let Some(grid) = grid {
            self.send(S2C_TURFGRID, grid);
        }
        for group in updates.chunks(4096) {
            let mut areas = Writer::new();
            let mut bindings = Vec::new();
            for update in group {
                if let Some(area) = update.area {
                    write_coords(&mut areas, update.pos);
                    areas.u32le(area);
                    if let Some(id) = update.area_look
                        && self.areas_bound.insert(area)
                    {
                        bindings.push((area, id));
                    }
                }
            }
            if !areas.buf.is_empty() {
                self.send(S2C_REMOTE_AREAS, &areas.buf);
            }
            if !bindings.is_empty() {
                let mut w = Writer::new();
                w.u16le(bindings.len() as u16);
                for (area, id) in bindings {
                    self.ensure_look(looks, id);
                    w.u32le(area).u32le(id);
                }
                self.send(S2C_TURFGRID, &w.buf);
            }
        }
    }
}
