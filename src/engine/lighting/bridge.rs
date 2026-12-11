use super::*;
use crate::engine::bridge::{
    self as api, BridgeCx, BridgeEntry, BridgeFn, BridgeOut, BridgeResult,
};
use crate::runtime::{Val, colors};

const fn entry(name: &'static str, min_args: u8, max_args: u8, call: BridgeFn) -> BridgeEntry {
    BridgeEntry {
        name,
        system: "lighting",
        min_args,
        max_args,
        call,
    }
}
pub(crate) fn entries() -> &'static [BridgeEntry] {
    const ENTRIES: &[BridgeEntry] = &[
        entry("rd_light_set", 4, 9, set),
        entry("rd_light_remove", 1, 1, remove),
        entry("rd_light_batch", 1, 1, batch),
        entry("rd_light_region", 6, 6, region),
        entry("rd_light_receiver_plan", 6, 8, holders::plan),
        entry("rd_light_terrain_batch", 11, 11, holders::terrain_batch),
        entry("rd_light_install_level", 11, 13, holders::install_level),
        entry("rd_light_dm_holder", 1, 1, holders::dm_holder),
        entry("rd_light_retire_plan", 2, 2, holders::retire_plan),
        entry("rd_light_holder_stats", 0, 0, holders::stats),
        entry("rd_light_stack", 4, 4, stack),
        entry("rd_light_links", 4, 4, links),
        entry("rd_light_lum", 1, 4, lum),
        entry("rd_light_colors", 1, 1, tile_colors),
        entry("rd_light_paint_holder", 2, 2, publication::paint_holder),
        entry("rd_light_drain", 1, 2, drain),
        entry("rd_light_publish_rects", 2, 2, publication::publish_rects),
        entry("rd_light_pending", 0, 0, pending),
        entry("rd_light_publication_ms", 0, 0, publication_ms),
        entry("rd_light_receiver", 1, 1, receiver),
        entry("rd_light_bleed_target_near", 2, 3, neighbors::bleed_target_near),
        entry("rd_light_sky_target_near", 3, 3, neighbors::sky_target_near),
        entry("rd_light_boundary_work", 3, 7, neighbors::boundary_work),
    ];
    ENTRIES
}

pub(crate) const RECT_REFERENCE: BridgeEntry =
    entry("rd_test_light_reference_rects", 2, 2, publication::reference_rects);

/// Hand-over: an atom's row in the source registry, as numbers
/// (range, power, r, g, b, height, angle, dir, offset x, offset y).
pub(crate) fn handover_source(vm: &Vm, id: u32) -> Option<[f32; 10]> {
    let reg = vm.world.lighting.get()?.borrow();
    let s = reg.sources.get(&id)?;
    Some([s.range, s.power, s.rgb[0], s.rgb[1], s.rgb[2], s.height, s.angle, s.dir as f32, s.offset[0], s.offset[1]])
}

/// Hand-over: whether a tile takes light.
pub(crate) fn handover_receiver(vm: &Vm, id: u32) -> bool {
    vm.world.lighting.get().is_some_and(|r| r.borrow().receiver_at(id))
}

/// Hand-over: all active light source object IDs (for sound GC-root reachability).
pub(crate) fn handover_source_ids(vm: &Vm) -> Vec<u32> {
    vm.world.lighting.get().map_or_else(Vec::new, |r| r.borrow().sources.keys().copied().collect())
}

/// Coalesce tile IDs into sorted, maximal contiguous horizontal spans `(z, y, x0, x1)` so
/// lighting receiver updates touch whole rows instead of repeating per-tile 1x1 lookups.
pub(crate) fn handover_coalesce_spans(tiles: &[u32]) -> Vec<(i32, i32, i32, i32)> {
    if tiles.is_empty() {
        return Vec::new();
    }
    let mut coords: Vec<(i32, i32, i32)> = tiles
        .iter()
        .map(|&id| {
            let (x, y, z) = crate::engine::tiles::tile_xyz(id);
            (i32::from(z), i32::from(y), i32::from(x))
        })
        .collect();
    coords.sort_unstable();
    coords.dedup();
    let mut spans = Vec::new();
    let mut it = coords.into_iter();
    if let Some((mut cur_z, mut cur_y, mut x0)) = it.next() {
        let mut x1 = x0;
        for (z, y, x) in it {
            if z == cur_z && y == cur_y && x == x1 + 1 {
                x1 = x;
            } else {
                spans.push((cur_z, cur_y, x0, x1));
                cur_z = z;
                cur_y = y;
                x0 = x;
                x1 = x;
            }
        }
        spans.push((cur_z, cur_y, x0, x1));
    }
    spans
}

/// Compute horizontal receiver spans to clear for replaced turfs that are not receivers in the
/// installed ruin but previously held a live receiver mark.
pub(crate) fn handover_prepare_clear_spans(
    cx: &BridgeCx,
    replaced_turfs: &[u32],
    receivers: &[u32],
) -> Vec<(i32, i32, i32, i32)> {
    if replaced_turfs.is_empty() {
        return Vec::new();
    }
    let Some(reg) = cx.vm.world.lighting.get() else {
        return Vec::new();
    };
    let receiver_set: std::collections::HashSet<u32> = receivers.iter().copied().collect();
    let lights = reg.borrow();
    let to_clear: Vec<u32> = replaced_turfs
        .iter()
        .copied()
        .filter(|id| !receiver_set.contains(id) && lights.receiver_at(*id))
        .collect();
    handover_coalesce_spans(&to_clear)
}

/// Apply a slice of horizontal receiver spans `(z, y, x0, x1)` to the lighting registry.
pub(crate) fn handover_apply_receiver_spans(
    cx: &BridgeCx,
    spans: &[(i32, i32, i32, i32)],
    enabled: bool,
) {
    if spans.is_empty() {
        return;
    }
    let mut lights = registry(cx).borrow_mut();
    let tiles = cx.vm.world.tiles.as_ref();
    for &(z, y, x0, x1) in spans {
        if let Some(tiles) = tiles {
            tiles.band_watch.checked_region(z, x0, y, x1 - x0 + 1, 1);
        }
        lights.region((x0, y, z), x1, y, enabled);
    }
}

/// Apply a slice of lighting sources to the lighting registry.
pub(crate) fn handover_apply_sources(cx: &BridgeCx, sources: &[(u32, [f32; 10])]) {
    if sources.is_empty() {
        return;
    }
    for &(id, _) in sources {
        watch_source(cx, id);
    }
    let mut lights = registry(cx).borrow_mut();
    for &(id, r) in sources {
        let src = Source {
            range: r[0],
            power: r[1],
            rgb: [r[2], r[3], r[4]],
            height: r[5],
            angle: r[6],
            dir: r[7] as i32,
            offset: [r[8], r[9]],
        };
        lights.set(id, src);
    }
}

/// Hand-over: the same rows put into this world's registry, as `rd_light_region` and
/// `rd_light_set` would. Replaced turfs that are not receivers have stale receiver marks cleared.
/// The next publication casts the sources.
pub(crate) fn handover_install(cx: &BridgeCx, replaced_turfs: &[u32], receivers: &[u32], sources: &[(u32, [f32; 10])]) {
    let clear_spans = handover_prepare_clear_spans(cx, replaced_turfs, receivers);
    let recv_spans = handover_coalesce_spans(receivers);
    handover_apply_receiver_spans(cx, &clear_spans, false);
    handover_apply_receiver_spans(cx, &recv_spans, true);
    handover_apply_sources(cx, sources);
}

fn publication_ms(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let ms = cx.vm.world.lighting.get().map_or(0., |r| r.borrow().last_publication_ms);
    Ok(BridgeOut::Value(Val::num(ms)))
}

pub(super) fn registry<'a>(cx: &'a BridgeCx) -> &'a RefCell<Lighting> {
    cx.vm
        .world
        .lighting
        .get_or_init(|| RefCell::new(Lighting::new(cx.vm)))
}
fn ok() -> BridgeResult {
    Ok(BridgeOut::Value(Val::num(1.)))
}
fn num(cx: &BridgeCx, args: &[Val], i: usize, default: f32) -> Result<f32, String> {
    if args.get(i).is_none_or(|v| v.tag == 0) {
        return Ok(default);
    }
    let n = api::arg_num(cx, args, i)?;
    n.is_finite()
        .then_some(n)
        .ok_or_else(|| format!("argument {} must be finite", i + 1))
}
fn integer(cx: &BridgeCx, a: &[Val], i: usize) -> Result<i32, String> {
    api::arg_int(cx, a, i)?
        .try_into()
        .map_err(|_| format!("argument {} exceeds i32", i + 1))
}
fn atom(cx: &BridgeCx, a: &[Val]) -> Result<u32, String> {
    let id = api::arg_object(cx, a, 0)?;
    matches!(cx.vm.heap().kind_of(id), 0x08..=0x0a)
        .then_some(id)
        .ok_or("expected a turf or movable".into())
}
pub(super) fn turf(cx: &BridgeCx, a: &[Val], i: usize) -> Result<Coords, String> {
    let id = api::arg_object(cx, a, i)?;
    if cx.vm.heap().kind_of(id) == 0x0a
        && let Some(p) = cx.vm.world.grid.borrow().positions.coords(id)
    {
        return Ok(p);
    }
    Err(format!("argument {} must be a mapped turf", i + 1))
}

fn source(cx: &BridgeCx, a: &[Val]) -> Result<(u32, Option<Source>), String> {
    if !(4..=9).contains(&a.len()) {
        return Err("source rows require 4..9 values".into());
    }
    let id = atom(cx, a)?;
    let range = num(cx, a, 1, 0.)?;
    let power = num(cx, a, 2, 0.)?;
    if range == 0. || power == 0. {
        return Ok((id, None));
    }
    let rgb = if a[3].tag == 0 {
        0xffffff
    } else {
        colors::parse(&api::arg_text(cx, a, 3)?)
            .ok_or("bad light color")?
            .0
    };
    let [_, r, g, b] = rgb.to_be_bytes();
    let src = Source {
        range,
        power,
        rgb: [r, g, b].map(|v| f32::from(v) / 255.),
        height: num(cx, a, 4, 1.)?,
        dir: num(cx, a, 5, 0.)? as i32,
        angle: num(cx, a, 6, 360.)?,
        offset: [num(cx, a, 7, 0.)?, num(cx, a, 8, 0.)?],
    };
    Ok((id, Some(src)))
}

fn apply(lights: &mut Lighting, (id, src): (u32, Option<Source>)) {
    if let Some(s) = src {
        lights.set(id, s);
    } else {
        lights.remove(id);
    }
}
fn set(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let row = source(cx, a)?;
    watch_source(cx, row.0);
    apply(&mut registry(cx).borrow_mut(), row);
    ok()
}
fn batch(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let rows = api::list_items(cx, a[0])?
        .into_iter()
        .map(|row| source(cx, &api::list_items(cx, row)?))
        .collect::<Result<Vec<_>, _>>()?;
    let count = rows.len();
    let mut lights = registry(cx).borrow_mut();
    for row in rows {
        watch_source(cx, row.0);
        apply(&mut lights, row);
    }
    Ok(BridgeOut::Value(Val::num(count as f32)))
}
fn remove(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let id = atom(cx, a)?;
    watch_source(cx, id);
    cx.vm.world.light_deleted(id);
    ok()
}

fn watch_source(cx: &BridgeCx, id: u32) {
    if let Some(tiles) = cx.vm.world.tiles.as_ref()
        && tiles.band_watch.checked()
    {
        tiles.band_watch.write(id);
    }
}

fn region(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let (z, x, y, w, h) = (
        integer(cx, a, 0)?,
        integer(cx, a, 1)?,
        integer(cx, a, 2)?,
        integer(cx, a, 3)?,
        integer(cx, a, 4)?,
    );
    let dims = cx.vm.world.grid.borrow().dimensions;
    if !(1..=dims.2).contains(&z)
        || x < 1
        || y < 1
        || w < 1
        || h < 1
        || i64::from(x) + i64::from(w) - 1 > i64::from(dims.0)
        || i64::from(y) + i64::from(h) - 1 > i64::from(dims.1)
    {
        return Err("receiver rectangle outside map".into());
    }
    if let Some(tiles) = cx.vm.world.tiles.as_ref() {
        tiles.band_watch.checked_region(z, x, y, w, h);
    }
    registry(cx)
        .borrow_mut()
        .region((x, y, z), x + (w - 1), y + (h - 1), a[5].truthy());
    if let Some(trace) = &cx.vm.engine.bridge.light_trace {
        let rect = crate::engine::level::Rect { z: z as u16, x: x as u16, y: y as u16, w: w as u16, h: h as u16 };
        trace.region(cx.vm, rect, if a[5].truthy() { "receiver_enable" } else { "receiver_disable" });
    }
    ok()
}
fn stack(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let z = integer(cx, a, 0)?;
    let links = (a[1].truthy(), integer(cx, a, 2)?, integer(cx, a, 3)?);
    let depth = cx.vm.world.grid.borrow().dimensions.2;
    if !(1..=depth).contains(&z)
        || [links.1, links.2]
            .iter()
            .any(|n| *n == z || !(0..=depth).contains(n))
    {
        return Err("invalid stack levels".into());
    }
    let mut lights = registry(cx).borrow_mut();
    if lights.topology.levels.get(&z).copied().unwrap_or_default() != links {
        if let Some(tiles) = cx.vm.world.tiles.as_ref()
            && tiles.band_watch.checked()
        {
            let old = lights.topology.levels.get(&z).copied().unwrap_or_default();
            for level in [z, old.1, old.2, links.1, links.2] {
                tiles
                    .band_watch
                    .checked_region(level, 1, 1, i32::MAX, i32::MAX);
            }
        }
        lights.topology.levels.insert(z, links);
        if let Some(tiles) = cx.vm.world.tiles.as_deref()
            && tiles.see_through.active()
        {
            tiles.see_through.bump();
        }
        if let Some(tiles) = cx.vm.world.tiles.as_deref().filter(|t| t.level_may_have(z as u16, |c|
            t.vertical.get(c).is_some_and(crate::engine::level::vertical::Vertical::transparent))) {
            drop(lights);
            let (w, h, _) = tiles.dims();
            for id in (Rect { z: z as u16, x: 1, y: 1, w, h }).ids() {
                cx.vm.world.light_class_links(id);
            }
            lights = registry(cx).borrow_mut();
        }
        // Sources on other floors can have followed a shaft into this one.
        let lights = &mut *lights;
        for (&(_, _, watched_z), ids) in &lights.watchers {
            if watched_z == z {
                lights.pending.extend(ids);
            }
        }
    }
    ok()
}
fn links(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let p = turf(cx, a, 0)?;
    let dest = |i: usize| {
        if a[i].tag == 0 {
            Ok(None)
        } else {
            turf(cx, a, i).map(Some)
        }
    };
    let row = source::Links {
        declared: false,
        transparent: a[1].truthy(),
        below: dest(2)?,
        above: dest(3)?,
    };
    let mut lights = registry(cx).borrow_mut();
    let old = lights.topology.tiles.get(&p).copied().unwrap_or_default();
    if lights.topology.set_links(p, Some(row)) {
        if let Some(tiles) = cx.vm.world.tiles.as_ref()
            && tiles.band_watch.checked()
        {
            for (x, y, z) in [Some(p), old.above, old.below, row.above, row.below]
                .into_iter()
                .flatten()
            {
                tiles.band_watch.checked_region(z, x, y, 1, 1);
            }
        }
        lights.invalidate_point(p);
    }
    ok()
}

fn receiver(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let p = turf(cx, a, 0)?;
    let enabled = cx
        .vm
        .world
        .lighting
        .get()
        .is_some_and(|r| r.borrow().receivers.has(p));
    Ok(BridgeOut::Value(Val::num(u8::from(enabled) as f32)))
}


fn lum(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let p = turf(cx, a, 0)?;
    let Some(reg) = cx.vm.world.lighting.get() else {
        return ok();
    };
    let dynamic = if a.len() < 4 {
        cx.vm
            .field_by_name(a[0], "dynamic_lumcount")
            .filter(|v| v.tag == 0x2a)
            .map_or(0., |v| v.as_f32())
    } else {
        num(cx, a, 3, 0.)?
    };
    let result = reg
        .borrow()
        .lum(p, num(cx, a, 1, 0.)?, num(cx, a, 2, 1.)?, dynamic)?;
    Ok(BridgeOut::Value(Val::num(result)))
}

pub(super) fn append_colors(row: &mut Vec<Val>, tile: TileLight) {
    row.push(Val::num(u8::from(tile.lit) as f32));
    row.extend(tile.colors.into_iter().flatten().map(Val::num));
}
fn tile_colors(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let p = turf(cx, a, 0)?;
    let Some(tile) = cx.vm.world.lighting.get().and_then(|r| r.borrow().tile(p)) else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let mut row = Vec::with_capacity(13);
    append_colors(&mut row, tile);
    Ok(BridgeOut::Value(api::make_list(cx, &row)))
}
fn drain(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let limit = usize::try_from(api::arg_int(cx, a, 0)?).map_err(|_| "negative drain limit")?;
    let Some(reg) = cx.vm.world.lighting.get() else {
        return Ok(BridgeOut::Value(api::make_list(cx, &[])));
    };
    let dirty = reg.borrow_mut().dirty.take(limit);
    let owned = a.get(1).is_some_and(Val::truthy);
    Ok(BridgeOut::Value(render_rows(cx, reg, &dirty, owned, false)?))
}

pub(super) fn render_rows(
    cx: &BridgeCx,
    reg: &RefCell<Lighting>,
    dirty: &[Coords],
    owned: bool,
    bounded: bool,
) -> Result<Val, String> {
    let mut rows = Vec::with_capacity(dirty.len());
    let mut templates = HashMap::new();
    let mut painter = bounded.then(|| publication::HolderPainter::new(cx, reg)).flatten();
    for &p in dirty {
        let Some(turf) = cx.vm.turf_at(p.0, p.1, p.2) else {
            continue;
        };
        let mut row = Vec::with_capacity(14);
        row.push(Val::object(turf));
        let tile = reg.borrow().tile(p);
        if owned && reg.borrow().holders.is_planned(turf) {
            let template = templates
                .entry(p.2)
                .or_insert_with(|| holders::RenderTemplate::for_level(cx, p.2));
            if holders::render(cx, turf, tile.as_ref(), template) {
                row.push(Val::null());
                rows.push(api::make_list(cx, &row));
                continue;
            }
        }
        if let Some(tile) = tile {
            if let Some(painter) = painter.as_mut()
                && let holders::RenderTemplate::Level(template) = templates
                    .entry(p.2).or_insert_with(|| holders::RenderTemplate::for_level(cx, p.2))
                && painter.paint(cx, turf, template, &tile)?
            {
                // DM still publishes visible luminosity through the turf's virtual callback.
                row.extend([Val::null(), Val::num(u8::from(tile.lit) as f32)]);
            } else {
                append_colors(&mut row, tile);
            }
        }
        rows.push(api::make_list(cx, &row));
    }
    Ok(api::make_list(cx, &rows))
}
fn pending(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let count = cx
        .vm
        .world
        .lighting
        .get()
        .map_or(0, |r| r.borrow().pending.len());
    Ok(BridgeOut::Value(Val::num(count as f32)))
}
