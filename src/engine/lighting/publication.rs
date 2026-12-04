//! A hull move needs its two rectangles before the VM yields. Reuse the tick's
//! source caster and page reducer, including their stable source summation order.
use super::holder_appearance::Template;
use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::runtime::{Frame, Val, WORLD};

/// Direct update() paints the published corners before subsequent callbacks
/// inspect this holder. Return 1/2 for dark/lit so DM runs its virtual
/// visibility setter after the underlay change, or zero for the full DM path.
pub(super) fn paint_holder(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let fallback = || Ok(BridgeOut::Value(Val::num(0.)));
    let [holder, defaults] = *args else { unreachable!() };
    let Some(registry) = vm.world.lighting.get() else { return fallback() };
    let heap = vm.heap();
    let Some(class) = registry.borrow().holders.reviewed_class() else { return fallback() };
    if holder.tag != 0x29 || heap.class_of(holder.data) != Some(class) || defaults.tag != 0x28
        || vm.lists().is_alist(defaults.data) {
        return fallback();
    }
    let Some(turf) = vm.field_by_name(holder, super::names::HOLDER_TURF).filter(|v| v.tag == 0x29) else { return fallback() };
    let Some(p) = vm.world.grid.borrow().positions.coords(turf.data) else { return fallback() };
    if vm.field_by_name(turf, super::names::HOLDER) != Some(holder) {
        return fallback();
    }
    let class = heap.class_of(turf.data);
    if !class.and_then(|c| vm.class_method(c as usize, "rd_light_colors"))
        .is_some_and(|i| vm.proc_paths[i] == "/turf/proc/rd_light_colors" && vm.previous_proc[i].is_none()) {
        if let Some(c) = class {
            crate::engine::report::fallback(vm, "lighting.publication", u64::from(c), || {
                format!("{} does not use /turf/proc/rd_light_colors", vm.class_paths[c as usize])
            });
        }
        return fallback();
    }
    let (tile, fields) = {
        let reg = registry.borrow();
        let Some(tile) = reg.tile(p) else { return fallback() };
        (tile, *reg.holders.paint.get_or_init(|| super::holder_appearance::PaintFields::new(vm)))
    };
    let mut frame = vm.standalone_frame(turf, cx.depth);
    let default = vm.lists().index_get(defaults.data, Val::num(p.2 as f32));
    let Some(plane) = fields.template_plane(vm, &frame, default) else { return fallback() };
    let Some(mask) = vm.field_by_name(holder, super::names::HOLDER_MASK) else { return fallback() };
    if !fields.paint(vm, &mut frame, cx.depth, turf.data, mask, plane, &tile)? { return fallback() }
    Ok(BridgeOut::Value(Val::num(if tile.lit { 2. } else { 1. })))
}

/// Only the reviewed rd_apply body can be lowered. Use the actual datum, its
/// private mutable appearance and its live underlay list, which DM can alias.
pub(super) struct HolderPainter {
    class: u32,
    holder: u32,
    affected: u32,
    current: u32,
    frame: Frame,
}

impl HolderPainter {
    pub(super) fn new(cx: &BridgeCx, reg: &RefCell<Lighting>) -> Option<Self> {
        let class = reg.borrow().holders.reviewed_class()?;
        let key = |name| cx.vm.alloc_string(String::from(name));
        Some(Self {
            class,
            holder: key(super::names::HOLDER),
            affected: key(super::names::HOLDER_TURF),
            current: key(super::names::HOLDER_MASK),
            frame: cx.vm.standalone_frame(WORLD, 0),
        })
    }

    pub(super) fn paint(
        &mut self,
        cx: &BridgeCx,
        turf: u32,
        template: &Template,
        light: &TileLight,
    ) -> Result<bool, String> {
        let heap = cx.vm.heap();
        let Some(holder) = heap.get(turf, self.holder).filter(|v| v.tag == 0x29) else {
            return Ok(false);
        };
        if heap.class_of(holder.data) != Some(self.class)
            || heap.get(holder.data, self.affected) != Some(Val::object(turf))
        {
            return Ok(false);
        }
        let Some(mask) = heap
            .get(holder.data, self.current)
            .filter(|v| v.tag == 0x29)
        else {
            return Ok(false);
        };
        template.paint_holder(cx.vm, &mut self.frame, cx.depth, turf, mask, light)
    }
}

struct Bounds {
    z: i32,
    left: i32,
    bottom: i32,
    right: i32,
    top: i32,
}

impl Bounds {
    fn read(cx: &BridgeCx, value: Val) -> Result<Self, String> {
        let row = api::list_items(cx, value)?;
        if row.len() != 5 {
            return Err("expected [z, min_x, min_y, max_x, max_y]".into());
        }
        let coord = |i| {
            i32::try_from(api::arg_int(cx, &row, i)?)
                .map_err(|_| "lighting rectangle exceeds i32".to_string())
        };
        let rect = Self {
            z: coord(0)?,
            left: coord(1)?,
            bottom: coord(2)?,
            right: coord(3)?,
            top: coord(4)?,
        };
        let (w, h, d) = cx.vm.world.grid.borrow().dimensions;
        if !(1..=d).contains(&rect.z)
            || rect.left < 1
            || rect.bottom < 1
            || rect.right < rect.left
            || rect.top < rect.bottom
            || rect.right > w
            || rect.top > h
        {
            return Err("lighting rectangle outside map".into());
        }
        Ok(rect)
    }

    fn includes_corner_page(&self, (px, py, z): PageKey) -> bool {
        z == self.z
            && ((self.left - 1) / SIDE..=self.right / SIDE).contains(&px)
            && ((self.bottom - 1) / SIDE..=self.top / SIDE).contains(&py)
    }

    fn may_receive(&self, (x, y, z): Coords, src: &Source, multiz: bool) -> bool {
        if z != self.z && !multiz {
            return false;
        }
        // Vertical portals may shift a footprint sideways. Even there the
        // attenuation is relative to the original source; negative height can
        // extend its radius. Round outward and include the shared corner.
        let radius = src.range.max(1.)
            + (-src.height).max(0.).sqrt()
            + src.offset[0].abs().max(src.offset[1].abs())
            + 2.;
        (self.left - x).max(x - self.right) as f32 <= radius
            && (self.bottom - y).max(y - self.top) as f32 <= radius
    }
}

pub(super) fn publish_rects(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let rects = [Bounds::read(cx, a[0])?, Bounds::read(cx, a[1])?];
    let Some(reg) = cx.vm.world.lighting.get() else {
        return Ok(BridgeOut::Value(api::make_list(cx, &[])));
    };
    let mut lights = reg.borrow_mut();
    if !lights.pending.is_empty() {
        cx.vm
            .engine
            .jobs
            .with_frozen_world(cx.vm.world.shared(), |world, workers| {
                let relevant = |id: &u32| {
                    // A deleted or moved source may have left both rectangles.
                    if lights.effects.get(id).is_some_and(|old| {
                        old.pages
                            .keys()
                            .any(|&p| rects.iter().any(|r| r.includes_corner_page(p)))
                    }) {
                        return true;
                    }
                    let Some(src) = lights.sources.get(id) else {
                        return false;
                    };
                    let Some(at) = Source::origin(world, *id) else {
                        return false;
                    };
                    let multiz = lights
                        .topology
                        .levels
                        .get(&at.2)
                        .is_some_and(|links| links.0);
                    rects.iter().any(|r| r.may_receive(at, src, multiz))
                };
                let ids: Vec<_> = lights.pending.iter().copied().filter(relevant).collect();
                let publication = lights.compute(world, workers, &ids);
                lights.publish(publication);
            });
    }
    // The cursor tracks all unacknowledged receiver, area and displayed-color
    // changes. Intersect once so overlapping rectangles cannot duplicate rows.
    let mut dirty = Vec::new();
    for (key, requested) in union(rects).0 {
        if let Some(pending) = lights.dirty.0.get(&key) {
            let mask = Mask(std::array::from_fn(|i| pending.0[i] & requested.0[i]));
            dirty.extend(mask.indices().map(|i| position(key, i)));
        }
    }
    drop(lights);
    let rows = super::bridge::render_rows(cx, reg, &dirty, true, true)?;
    let mut lights = reg.borrow_mut();
    for p in dirty {
        lights.dirty.set(p, false);
    }
    Ok(BridgeOut::Value(rows))
}

fn union(rects: [Bounds; 2]) -> TileSet {
    let mut scope = TileSet::default();
    for r in rects {
        scope.rectangle((r.left, r.bottom, r.z), r.right, r.top, true, |_, _| {});
    }
    scope
}

/// Test observer. Compute the ordinary *full* generation on the inputs at the
/// fence, before installing a mask can feed a new luminosity into the next cast.
/// Keep the results private so all normal pending work and cursor rows survive.
pub(super) fn reference_rects(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let scope = union([Bounds::read(cx, a[0])?, Bounds::read(cx, a[1])?]);
    let lights = cx.vm.world.lighting.get().map(RefCell::borrow);
    let mut updated = BTreeMap::new();
    if let Some(lights) = lights.as_deref().filter(|state| !state.pending.is_empty()) {
        let ids: Vec<_> = lights.pending.iter().copied().collect();
        let generation = cx
            .vm
            .engine
            .jobs
            .with_frozen_world(cx.vm.world.shared(), |world, workers| {
                lights.compute(world, workers, &ids)
            });
        for (key, page, _) in generation.pages {
            updated.insert(key, page);
        }
    }
    let mut rows = Vec::new();
    for (key, mask) in scope.0 {
        for i in mask.indices() {
            let p = position(key, i);
            let Some(id) = cx.vm.turf_at(p.0, p.1, p.2) else {
                continue;
            };
            let mut row = vec![Val::object(id)];
            if let Some(lights) = lights.as_deref().filter(|state| state.receivers.has(p)) {
                let raw = corners(p).map(|c| match updated.get(&page(c)) {
                    Some(Some(next)) => next.sums[slot(c)],
                    Some(None) => [0.; 3],
                    None => lights.raw(c),
                });
                super::bridge::append_colors(&mut row, TileLight::from_corners(raw));
            }
            rows.push(api::make_list(cx, &row));
        }
    }
    Ok(BridgeOut::Value(api::make_list(cx, &rows)))
}
