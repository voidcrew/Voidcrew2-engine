//! Server-side visibility of movables extending away from their location.
//! 516.1689 measures a look and its nested looks (101F3CA0), adds movable
//! offsets and visual contents (10210080), then indexes qualifying rectangles
//! by square buckets measured in pixels (101F3F20, 10223AB0).
use super::{AppearanceRecord, Looks, OverlaySink, ResourceFile, Viewport, WireWorld};
use crate::net::ids::DrawRect;
use crate::runtime::{Icon, Vm};
use std::collections::{HashMap, HashSet};

const TILE_BOUND_WORD: u32 = 1 << 29;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    left: f64,
    bottom: f64,
    right: f64,
    top: f64,
}

impl Rect {
    fn size([w, h]: [u32; 2]) -> Self {
        Self {
            left: 0.,
            bottom: 0.,
            right: w.into(),
            top: h.into(),
        }
    }

    fn translate(self, x: f64, y: f64) -> Self {
        Self {
            left: self.left + x,
            bottom: self.bottom + y,
            right: self.right + x,
            top: self.top + y,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            bottom: self.bottom.min(other.bottom),
            right: self.right.max(other.right),
            top: self.top.max(other.top),
        }
    }

    fn large(self, tw: f64, th: f64, iso: bool) -> bool {
        let dy = if iso { tw / 2. } else { th };
        self.left < -tw || self.bottom < -dy || self.right > tw * 2. || self.top > th + dy
    }

    fn transform(self, matrix: [f32; 6], [px, py]: [f64; 2]) -> Self {
        let [a, b, c, d, e, f] = matrix.map(f64::from);
        let w = self.right - self.left;
        let h = self.top - self.bottom;
        // The server's integer spatial bounds at 1009DCF0 use the X span
        // for the horizontal products and the Y span for the vertical ones.
        let x = self.left + (1. - a) * px - b * py + c;
        let y = self.bottom + (1. - e) * py - d * px + f;
        Self {
            left: (x + a.min(0.) * w + b.min(0.) * w).floor(),
            bottom: (y + d.min(0.) * h + e.min(0.) * h).floor(),
            right: (x + a.max(0.) * w + b.max(0.) * w).ceil(),
            top: (y + d.max(0.) * h + e.max(0.) * h).ceil(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    before_transform: Rect,
    pivot: [f64; 2],
    transform: Option<[f32; 6]>,
    tile_bound: bool,
    vis_hidden: bool,
}

impl Shape {
    fn transformed(self) -> Rect {
        self.transform.map_or(self.before_transform, |m| {
            self.before_transform.transform(m, self.pivot)
        })
    }
}

type IconSizes = HashMap<u32, [u32; 2]>;
type LookSizes = HashMap<u32, ([u32; 2], Shape)>;

#[derive(Debug, Clone, Default)]
pub(super) struct DrawGeometry {
    icons: IconSizes,
    looks: LookSizes,
    tile_bound: HashSet<u32>,
}

impl DrawGeometry {
    pub(super) fn forget(&mut self, id: u32) {
        self.looks.remove(&id);
        self.tile_bound.remove(&id);
    }
}

struct Measure<'a> {
    bodies: &'a Looks,
    resources: &'a [ResourceFile],
    dynamic: &'a dyn Fn(u32) -> Option<std::sync::Arc<[u8]>>,
    icons: &'a mut IconSizes,
    cache: &'a mut LookSizes,
    format: u16,
    tile: [u32; 2],
    active: HashSet<u32>,
}

impl Measure<'_> {
    fn look(&mut self, id: u32, inherited: [u32; 2]) -> Option<Shape> {
        if let Some(&(size, shape)) = self.cache.get(&id)
            && size == inherited
        {
            return Some(shape);
        }
        let record = AppearanceRecord::decode(
            self.bodies.get(&id)?,
            crate::net::appearance::wide_verb_ids(),
        )?;
        let layered = !record.overlays.is_empty() || !record.underlays.is_empty();
        if layered && !self.active.insert(id) {
            return None;
        }
        let shape = self.record(&record, inherited);
        if layered {
            self.active.remove(&id);
        }
        self.cache.insert(id, (inherited, shape));
        Some(shape)
    }

    fn record(&mut self, r: &AppearanceRecord, inherited: [u32; 2]) -> Shape {
        let size = if r.icon == 0xffff {
            inherited
        } else {
            *self.icons.entry(r.icon).or_insert_with(|| {
                if let Some(file) = self.resources.get(r.icon as usize) {
                    Icon::frame_dimensions(&file.data)
                } else {
                    (self.dynamic)(r.icon).and_then(|bytes| Icon::frame_dimensions(&bytes))
                }
                .unwrap_or(self.tile)
            })
        };
        let mut own = Rect::size(size);
        if !r.maptext.is_empty() {
            let [x, y] = r.maptext_offset.map(f64::from);
            own = own.union(Rect::size(r.maptext_size.map(u32::from)).translate(x, y));
        }
        let [x, y, w, z] = r.vars.pixel.map(i32::from);
        let (x, y) = project_offset(self.format, self.tile, x.into(), y.into());
        let [iw, iz] = r.vars.icon_wz.map(i32::from);
        let x = x + f64::from(w - iw);
        let mut y = y + f64::from(z - iz);
        if self.format == super::MAP_ISOMETRIC {
            y -= ((f64::from(size[0]) - f64::from(self.tile[0])) / 4.).floor();
        }
        let mut bounds = own.translate(x, y);
        for &id in r.underlays.iter().chain(&r.overlays) {
            if let Some(shape) = self.look(id, size) {
                bounds = bounds.union(shape.transformed());
            }
        }
        Shape {
            before_transform: bounds,
            pivot: [x + f64::from(size[0] / 2), y + f64::from(size[1] / 2)],
            transform: r.vars.transform,
            tile_bound: r.word & TILE_BOUND_WORD != 0,
            vis_hidden: r.vars.vis_flags & 0x80 != 0,
        }
    }
}

/// A vis_contents child can be in nullspace and have no published map look.
/// Give its overlay descriptions temporary IDs while measuring, without
/// allocating a network appearance ID or a reference to the child.
#[derive(Default)]
struct LocalLooks {
    bodies: Looks,
    layers: HashMap<u32, f32>,
}

impl OverlaySink for LocalLooks {
    fn known(&mut self, value: u32) -> Option<(u32, f32)> {
        Some((value, *self.layers.get(&value)?))
    }
    fn intern(&mut self, value: u32, body: Vec<u8>, layer: f32, _: bool) -> u32 {
        self.bodies.insert(value, body.into());
        self.layers.insert(value, layer);
        value
    }
}

fn project_offset(format: u16, tile: [u32; 2], x: f64, y: f64) -> (f64, f64) {
    match format {
        super::MAP_ISOMETRIC => (((x + y) / 2.).floor(), ((y - x) / 4.).floor()),
        2 => (x, (y * f64::from(tile[1]) / f64::from(tile[0])).trunc()),
        _ => (x, y),
    }
}

/// ISO and SIDE maps measure both virtual tile axes by world.icon_size's
/// width. TOPDOWN can have a distinct height even before projection.
fn projected_tile(format: u16, tile: [u32; 2], x: i32, y: i32) -> (f64, f64) {
    let height = if matches!(format, super::MAP_ISOMETRIC | 2) {
        tile[0]
    } else {
        tile[1]
    };
    project_offset(
        format,
        tile,
        f64::from(x) * f64::from(tile[0]),
        f64::from(y) * f64::from(height),
    )
}

fn bucket_size(tile_width: u16) -> f64 {
    if tile_width <= 1 {
        16.
    } else {
        f64::from(u32::from(tile_width).next_power_of_two().min(256) * 32)
    }
}

/// All world-pixel bounds are half open. Signed coordinates let isometric
/// cells south of the projected origin share the same index.
fn bucket_range(rect: Rect, side: f64) -> DrawRect {
    let coord = |value: f64| value as i32;
    DrawRect {
        left: coord((rect.left / side).floor()),
        bottom: coord((rect.bottom / side).floor()),
        right: coord(((rect.right / side).ceil() - 1.).max((rect.left / side).floor())),
        top: coord(((rect.top / side).ceil() - 1.).max((rect.bottom / side).floor())),
    }
}

impl WireWorld {
    /// Stock queries the chunks around the actual eye. Its map-grid origin
    /// can lag a moving eye, and clamps to the map border independently.
    pub(in crate::net) fn draw_view(&self, x: u16, y: u16, view: Viewport) -> DrawRect {
        self.draw_view_offset(x, y, view, [0; 4])
    }

    pub(in crate::net) fn draw_view_offset(
        &self,
        x: u16,
        y: u16,
        view: Viewport,
        pixel: [i16; 4],
    ) -> DrawRect {
        let [tw, th] = [self.tile_w.max(1), self.tile_h.max(1)].map(f64::from);
        let (x, y) = (i32::from(x), i32::from(y));
        let rx = i32::from(view.win_w / 2 + 1);
        let ry = i32::from(view.win_h / 2 + 1);
        let rect = if self.map_format == super::MAP_ISOMETRIC {
            let cx = (x + y) / 2;
            Rect {
                left: f64::from(cx - rx) * tw,
                right: f64::from(cx + 1 + rx) * tw,
                bottom: f64::from((y - x) / 4 - ry / 2) * tw,
                top: f64::from((y - x + 2) / 4 + ry / 2) * tw,
            }
        } else {
            Rect {
                left: f64::from(x - rx) * tw,
                right: f64::from(x + 1 + rx) * tw,
                bottom: f64::from(y - ry) * th,
                top: f64::from(y + 1 + ry) * th,
            }
        };
        let [x, y, w, z] = pixel.map(f64::from);
        let tile = [u32::from(self.tile_w.max(1)), u32::from(self.tile_h.max(1))];
        let (x, y) = project_offset(self.map_format, tile, x, y);
        bucket_range(rect.translate(x + w, y + z), bucket_size(self.tile_w))
    }

    fn draw_shape(&mut self, vm: &Vm<'_>, resources: &[ResourceFile], id: u32) -> Option<Shape> {
        let tile = [u32::from(self.tile_w.max(1)), u32::from(self.tile_h.max(1))];
        let appid = self.objects.get(id).map(|o| o.appid).or_else(|| {
            if super::live_object_kind(vm, id) != Some(0x0a) {
                return None;
            }
            crate::net::server::vm_turf_cell(vm, self, id)
                .and_then(|cell| self.turf_appid_at_cell(cell))
        });
        if let Some(appid) = appid {
            let mut m = Measure {
                bodies: &self.appearances,
                resources,
                tile,
                format: self.map_format,
                dynamic: &|ord| vm.icon_store.client_icon_bytes(ord),
                icons: &mut self.draw_geometry.icons,
                cache: &mut self.draw_geometry.looks,
                active: HashSet::new(),
            };
            return m.look(appid, tile);
        }
        let mut local = LocalLooks::default();
        let body = super::map_appearance_body(vm, resources, id, 0, &mut local)?;
        let record = AppearanceRecord::decode(&body, crate::net::appearance::wide_verb_ids())?;
        let mut m = Measure {
            bodies: &local.bodies,
            resources,
            tile,
            format: self.map_format,
            dynamic: &|ord| vm.icon_store.client_icon_bytes(ord),
            icons: &mut self.draw_geometry.icons,
            cache: &mut HashMap::new(),
            active: HashSet::new(),
        };
        Some(m.record(&record, tile))
    }

    fn movable_bounds(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        id: u32,
        active: &mut HashSet<u32>,
    ) -> Option<Rect> {
        let mut shape = self.draw_shape(vm, resources, id)?;
        if !active.is_empty() && shape.vis_hidden {
            return None;
        }
        let tile = [u32::from(self.tile_w.max(1)), u32::from(self.tile_h.max(1))];
        if shape.tile_bound {
            return Some(Rect::size(tile));
        }
        let children = vm.vis_contents_of(id);
        if !children.is_empty() {
            if !active.insert(id) {
                return None;
            }
            let turf_pos = |child| {
                if super::live_object_kind(vm, child) != Some(0x0a) {
                    return None;
                }
                vm.world.grid.borrow().positions.coords(child)
            };
            let origin = children
                .iter()
                .filter_map(|&child| turf_pos(child))
                .fold((i32::MAX, i32::MAX), |(x, y), (cx, cy, _)| {
                    (x.min(cx), y.min(cy))
                });
            for child in children {
                let shift = if let Some((x, y, _)) = turf_pos(child) {
                    projected_tile(self.map_format, tile, x - origin.0, y - origin.1)
                } else if matches!(super::live_object_kind(vm, child), Some(0x08 | 0x09)) {
                    (0., 0.)
                } else {
                    continue;
                };
                if let Some(bounds) = self.movable_bounds(vm, resources, child, active) {
                    shape.before_transform = shape
                        .before_transform
                        .union(bounds.translate(shift.0, shift.1));
                }
            }
            active.remove(&id);
        }
        if super::live_object_kind(vm, id) == Some(0x0a) {
            return Some(shape.transformed());
        }
        let pixels = self
            .objects
            .get(id)
            .map(|o| o.pixel)
            .unwrap_or_else(|| super::pixel_offsets(vm, id));
        let [x, y, w, z] = pixels.map(f64::from);
        let field = |fid| f64::from(super::num_of(super::field_of(vm, id, Some(fid)), 0.));
        let (x, y) = project_offset(
            self.map_format,
            tile,
            x + field(vm.world.step_x_id),
            y + field(vm.world.step_y_id),
        );
        let pad = (w - field(vm.world.bound_x_id))
            .abs()
            .max((z - field(vm.world.bound_y_id)).abs());
        let b = shape.transformed().translate(x, y);
        Some(Rect {
            left: b.left - pad,
            bottom: b.bottom - pad,
            right: b.right + pad,
            top: b.top + pad,
        })
    }

    pub(in crate::net) fn refresh_draw_bounds(
        &mut self,
        vm: &Vm<'_>,
        resources: &[ResourceFile],
        id: u32,
    ) -> bool {
        let Some(o) = self.objects.get(id) else {
            return false;
        };
        // A TILE_BOUND mob can own thousands of overlays and attachments.
        // Stock returns its anchor tile before calculating any of those.
        let appid = o.appid;
        if self.draw_geometry.tile_bound.contains(&appid) {
            return self.objects.set_draw_bounds(id, None);
        }
        if !self.draw_geometry.looks.contains_key(&appid)
            && self
                .appearance_body(appid)
                .and_then(crate::net::appearance::appearance_flags)
                .is_some_and(|(_, flags)| flags & 0x100 != 0)
        {
            self.draw_geometry.tile_bound.insert(appid);
            return self.objects.set_draw_bounds(id, None);
        }
        let [tw, th] = [self.tile_w.max(1), self.tile_h.max(1)].map(f64::from);
        let tile = [u32::from(self.tile_w.max(1)), u32::from(self.tile_h.max(1))];
        let (x, y) = projected_tile(self.map_format, tile, i32::from(o.x), i32::from(o.y));
        let iso = self.map_format == super::MAP_ISOMETRIC;
        let rect = self
            .movable_bounds(vm, resources, id, &mut HashSet::new())
            .filter(|b| b.large(tw, th, iso))
            .map(|b| bucket_range(b.translate(x, y), bucket_size(self.tile_w)));
        self.objects.set_draw_bounds(id, rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_offset_and_parent_matrix_extend_the_root_as_one_picture() {
        let mut leaf = AppearanceRecord::template(crate::net::world::APP_OBSTACLE).unwrap();
        leaf.icon = 0xffff;
        leaf.vars.pixel = [0, 0, 704, 0];
        let mut plane = leaf.clone();
        plane.vars.pixel = [0; 4];
        plane.underlays = vec![10];
        let mut root = plane.clone();
        root.underlays.clear();
        root.overlays = vec![11];
        root.vars.transform = Some([1., 0., 64., 0., 1., 0.]);
        let mut bodies = Looks::default();
        for (id, r) in [(10, leaf), (11, plane), (12, root)] {
            bodies.insert(id, r.encode([32, 32]).into());
        }
        let mut m = Measure {
            bodies: &bodies,
            resources: &[],
            icons: &mut HashMap::new(),
            dynamic: &|_| None,
            cache: &mut HashMap::new(),
            format: 0,
            tile: [32, 32],
            active: HashSet::new(),
        };
        let shape = m.look(12, [32, 32]).unwrap();
        let b = shape.transformed();
        assert_eq!(
            b,
            Rect {
                left: 64.,
                bottom: 0.,
                right: 800.,
                top: 32.
            }
        );
        assert!(b.large(32., 32., false));
        let relative = b.translate(29. * 32., 11. * 32.);
        assert_eq!(
            bucket_range(relative, 1024.),
            DrawRect {
                left: 0,
                bottom: 0,
                right: 1,
                top: 0
            }
        );
    }

    #[test]
    fn large_threshold_is_strict_and_draw_buckets_are_half_open() {
        let ordinary = Rect {
            left: -32.,
            bottom: -32.,
            right: 64.,
            top: 64.,
        };
        assert!(!ordinary.large(32., 32., false));
        assert!(ordinary.translate(-1., 0.).large(32., 32., false));
        assert!(ordinary.translate(0., 1.).large(32., 32., false));
        let b = Rect {
            left: 32.,
            bottom: -1024.,
            right: 1024.,
            top: 0.,
        };
        assert_eq!(
            bucket_range(b, bucket_size(32)),
            DrawRect {
                left: 0,
                right: 0,
                bottom: -1,
                top: -1
            }
        );
        assert_eq!(bucket_size(48), 2048.);
    }

    #[test]
    fn a_four_direction_dmi_uses_frame_dimensions_for_visibility() {
        let dmi = include_bytes!("../../../tests/probes_diff/level/tile.dmi");
        assert_eq!(u32::from_be_bytes(dmi[16..20].try_into().unwrap()), 64);
        assert_eq!(Icon::frame_dimensions(dmi), Some([32, 32]));
    }

    #[test]
    fn non_square_tiles_project_virtual_y_for_side_and_isometric_maps() {
        assert_eq!(projected_tile(2, [32, 24], 3, 5), (96., 120.));
        assert_eq!(project_offset(2, [32, 24], 9., -3.), (9., -2.));
        assert_eq!(
            projected_tile(crate::net::wire::MAP_ISOMETRIC, [32, 64], 3, 5),
            (128., 16.)
        );
    }

    #[test]
    fn filtered_oversized_appearance_still_measures_its_overlays() {
        let mut leaf = AppearanceRecord::template(crate::net::world::APP_OBSTACLE).unwrap();
        leaf.icon = 0xffff;
        leaf.vars.pixel = [0, 0, 704, 0];
        let mut blur = crate::net::appearance::FilterRecord::new(1);
        blur.flags = 1;
        blur.num_1 = Some(8.0);
        let mut root = AppearanceRecord::template(crate::net::world::APP_OBSTACLE).unwrap();
        root.icon = 0xffff;
        root.overlays = vec![10];
        root.vars.color = [255, 255, 255, 0];
        root.vars.plane = -4;
        root.vars.transform = Some([1.35, 0., 0., 0., 1.35, 0.]);
        root.vars.filters = Some(vec![blur]);
        let mut bodies = Looks::default();
        bodies.insert(10, leaf.encode([32, 32]).into());
        bodies.insert(11, root.encode([32, 32]).into());
        let mut m = Measure {
            bodies: &bodies,
            resources: &[],
            icons: &mut HashMap::new(),
            dynamic: &|_| None,
            cache: &mut HashMap::new(),
            format: 0,
            tile: [32, 32],
            active: HashSet::new(),
        };
        let shape = m.look(11, [32, 32]).expect("filtered look decodes");
        let b = shape.transformed();
        assert!(b.large(32., 32., false));
        assert!(b.right > 900.0);
    }
}
