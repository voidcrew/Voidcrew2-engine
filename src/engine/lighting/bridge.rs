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
        entry("rd_light_dm_holder", 1, 1, holders::dm_holder),
        entry("rd_light_holder_stats", 0, 0, holders::stats),
        entry("rd_light_stack", 4, 4, stack),
        entry("rd_light_links", 4, 4, links),
        entry("rd_light_lum", 1, 4, lum),
        entry("rd_light_colors", 1, 1, tile_colors),
        entry("rd_light_drain", 1, 2, drain),
        entry("rd_light_publish_rects", 2, 2, publication::publish_rects),
        entry("rd_light_pending", 0, 0, pending),
        entry("rd_light_publication_ms", 0, 0, publication_ms),
        entry("rd_light_receiver", 1, 1, receiver),
        entry("rd_light_bleed_target_near", 2, 2, bleed_target_near),
        entry("rd_light_boundary_work", 3, 3, boundary_work),
    ];
    ENTRIES
}

pub(crate) const RECT_REFERENCE: BridgeEntry =
    entry("rd_test_light_reference_rects", 2, 2, publication::reference_rects);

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
fn turf(cx: &BridgeCx, a: &[Val], i: usize) -> Result<Coords, String> {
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

/// The live receiver and area-policy predicate in update_ambient_bleed().
/// Never query the holder field: observing a renderer-owned mask creates a DM datum.
fn bleed_target_near(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let (center_x, center_y, z) = turf(cx, a, 0)?;
    let excluded = a[1];
    api::arg_class(cx, a, 1)?;
    let Some(registry) = cx.vm.world.lighting.get() else {
        return Ok(BridgeOut::Value(Val::num(0.)));
    };
    let lights = registry.borrow();
    let heap = cx.vm.heap();
    for y in center_y - 1..=center_y + 1 {
        for x in center_x - 1..=center_x + 1 {
            if !lights.receivers.has((x, y, z)) {
                continue;
            }
            let Some(id) = cx.vm.turf_at(x, y, z) else { continue };
            let Some(area) = heap.loc_of(id) else { continue };
            if ambient_area(cx, &lights.fields, area) {
                continue;
            }
            if !cx.vm.istype_value(cx.frame, Val::object(id), excluded) {
                return ok();
            }
        }
    }
    Ok(BridgeOut::Value(Val::num(0.)))
}

fn field_enabled(cx: &BridgeCx, atom: u32, fields: &[u32]) -> bool {
    fields.iter()
        .find_map(|&id| cx.vm.heap().get(atom, id))
        .is_some_and(|v| cx.vm.truthy(&v))
}

fn ambient_area(cx: &BridgeCx, f: &Fields, area: u32) -> bool {
    field_enabled(cx, area, &f.ambient)
        && !field_enabled(cx, area, &f.static_lighting)
        && field_enabled(cx, area, &f.base_alpha)
}

/// Can any cell require one of the requested boundary callbacks? Only elide
/// the entire pass when none can do work. Once any callback can run, DM
/// evaluates the rest in order against the world that callback leaves behind.
fn boundary_work(cx: &BridgeCx, a: &[Val]) -> BridgeResult {
    let (center_x, center_y, z) = turf(cx, a, 0)?;
    let registry = registry(cx).borrow();
    let f = &registry.fields;
    let sky = a[1].truthy();
    let ambient = a[2].truthy();
    for y in center_y - 1..=center_y + 1 {
        for x in center_x - 1..=center_x + 1 {
            let Some(id) = cx.vm.turf_at(x, y, z) else { continue };
            if sky && cx.vm.istype_value(cx.frame, Val::object(id), f.space) {
                // An already-lit ordinary space turf returns immediately from
                // enable_starlight(TRUE). Open shafts also maintain a signal below.
                let standard = f.enable_starlight.is_some_and(|base| {
                    cx.vm.heap().class_of(id)
                        .and_then(|c| cx.vm.class_method(c as usize, "enable_starlight")) == Some(base)
                });
                if !standard || !field_enabled(cx, id, &f.light_on) {
                    return ok();
                }
            } else if ambient
                && cx.vm.heap().loc_of(id).is_some_and(|area| ambient_area(cx, f, area))
            {
                return ok();
            }
        }
    }
    Ok(BridgeOut::Value(Val::num(0.)))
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
