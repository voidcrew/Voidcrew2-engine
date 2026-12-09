//! DM bridge entry points for `system = "liquids"`, version 1.

use super::*;
use crate::engine::bridge::{
    self as api, BridgeCx, BridgeEntry, BridgeFn, BridgeOut, BridgeResult,
};
use crate::runtime::Val;
use std::cell::RefCell;

const fn entry(name: &'static str, min_args: u8, max_args: u8, call: BridgeFn) -> BridgeEntry {
    BridgeEntry {
        name,
        system: "liquids",
        min_args,
        max_args,
        call,
    }
}

pub(crate) fn entries() -> &'static [BridgeEntry] {
    const ENTRIES: &[BridgeEntry] = &[
        entry("rd_liquid_register_kind", 1, 2, register_kind),
        entry("rd_liquid_set_look", 3, 3, set_look),
        entry("rd_liquid_register_class", 2, 3, register_class),
        entry("rd_liquid_set_config", 1, 1, set_config),
        entry("rd_liquid_set_stack", 3, 4, set_stack),
        entry("rd_liquid_set_block", 2, 2, set_block),
        entry("rd_liquid_set_tile", 2, 3, set_tile),
        entry("rd_liquid_set_region", 6, 7, set_region),
        entry("rd_liquid_set_sea", 3, 3, set_sea),
        entry("rd_liquid_set_source", 3, 4, set_source),
        entry("rd_liquid_set_sink", 2, 2, set_sink),
        entry("rd_liquid_add", 3, 3, add),
        entry("rd_liquid_remove", 2, 3, remove),
        entry("rd_liquid_get", 1, 1, get),
        entry("rd_liquid_get_band", 1, 1, get_band),
        entry("rd_liquid_clear_region", 5, 5, clear_region),
        entry("rd_liquid_clear_level", 1, 1, clear_level),
        entry("rd_liquid_watch_classes", 1, 1, watch_classes),
        entry("rd_liquid_watch_tile", 2, 2, watch_tile),
        entry("rd_liquid_watch_region", 6, 6, watch_region),
        entry("rd_liquid_drain_events", 0, 1, drain_events),
        entry("rd_liquid_settle_begin", 2, 3, settle::begin),
        entry("rd_liquid_settle_commit", 1, 1, settle::commit),
        entry("rd_liquid_stats", 0, 0, stats),
    ];
    ENTRIES
}

pub(super) fn registry<'a>(cx: &'a BridgeCx<'_, '_>) -> &'a RefCell<Liquids> {
    cx.vm.world.liquids.get_or_init(|| {
        let (w, h, d) = cx.vm.world.grid.borrow().dimensions;
        RefCell::new(Liquids::new((w as u16, h as u16, d as u16)))
    })
}

fn ok() -> BridgeResult {
    Ok(BridgeOut::Value(Val::num(1.0)))
}

fn turf_coords(cx: &BridgeCx<'_, '_>, args: &[Val], i: usize) -> Result<(u16, u16, u16, u32), String> {
    let id = api::arg_object(cx, args, i)?;
    if cx.vm.heap().kind_of(id) == 0x0a
        && let Some((x, y, z)) = cx.vm.world.grid.borrow().positions.coords(id)
    {
        return Ok((x as u16, y as u16, z as u16, id));
    }
    Err(format!("argument {} must be a mapped turf", i + 1))
}

fn u16_arg(cx: &BridgeCx<'_, '_>, args: &[Val], i: usize) -> Result<u16, String> {
    u16::try_from(api::arg_int(cx, args, i)?)
        .map_err(|_| format!("argument {} must be in 0..=65535", i + 1))
}

fn opt_elevation(cx: &BridgeCx<'_, '_>, args: &[Val], i: usize) -> Result<Option<i16>, String> {
    let Some(&v) = args.get(i) else {
        return Ok(None);
    };
    if v.tag == 0 {
        return Ok(None);
    }
    let n = api::arg_int(cx, args, i)?;
    if !(-32_000..=32_000).contains(&n) {
        return Err(format!("argument {} elevation must be in -32000..=32000", i + 1));
    }
    Ok(Some(n as i16))
}

fn tile_class_props(cx: &BridgeCx<'_, '_>, liq: &Liquids, id: u32) -> (u8, i16) {
    cx.vm
        .heap()
        .class_of(id)
        .map_or((0, 0), |c| liq.classes.get(c))
}

fn register_kind(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let name = api::arg_text(cx, args, 0)?;
    if name.is_empty() {
        return Err("liquid kind name must not be empty".into());
    }
    let mut kind = LiquidKind::new(0, name.clone());
    let mut pending_looks: Vec<(u8, Val)> = Vec::new();
    let mut explicit_full = false;

    if let Some(&spec) = args.get(1)
        && spec.tag != 0
    {
        for (key, val) in api::spec_fields(
            cx,
            spec,
            &["bands", "flow_rate", "fall_rate", "spread_min", "full_amount", "looks"],
        )? {
            match key.as_str() {
                "bands" if val.tag != 0 => {
                    let items = api::list_items(cx, val)?;
                    if items.is_empty() || items.len() > MAX_BANDS {
                        return Err(format!("'bands' must have 1..={MAX_BANDS} ascending thresholds"));
                    }
                    let mut prev = 0u32;
                    for (idx, item) in items.iter().enumerate() {
                        if item.tag != 0x2a {
                            return Err("'bands' entries must be integers".into());
                        }
                        let f = item.as_f32();
                        if f.fract() != 0.0 || f < 1.0 || f > MAX_AMOUNT as f32 {
                            return Err("'bands' entries must be integers in 1..=16000000".into());
                        }
                        let v = f as u32;
                        if v <= prev {
                            return Err("'bands' thresholds must be strictly ascending".into());
                        }
                        kind.bands[idx] = v;
                        prev = v;
                    }
                    kind.band_count = items.len() as u8;
                    if !explicit_full {
                        kind.full_amount = prev;
                    }
                }
                "flow_rate" if val.tag != 0 => {
                    let n = api::arg_int(cx, &[val], 0)?;
                    if !(1..=1000).contains(&n) {
                        return Err("'flow_rate' must be in 1..=1000".into());
                    }
                    kind.flow_rate = n as u16;
                }
                "fall_rate" if val.tag != 0 => {
                    let n = api::arg_int(cx, &[val], 0)?;
                    if !(1..=i64::from(MAX_AMOUNT)).contains(&n) {
                        return Err("'fall_rate' must be in 1..=16000000".into());
                    }
                    kind.fall_rate = n as u32;
                }
                "spread_min" if val.tag != 0 => {
                    let n = api::arg_int(cx, &[val], 0)?;
                    if !(1..=i64::from(MAX_AMOUNT)).contains(&n) {
                        return Err("'spread_min' must be in 1..=16000000".into());
                    }
                    kind.spread_min = n as u32;
                }
                "full_amount" if val.tag != 0 => {
                    let n = api::arg_int(cx, &[val], 0)?;
                    if !(1..=i64::from(MAX_AMOUNT)).contains(&n) {
                        return Err("'full_amount' must be in 1..=16000000".into());
                    }
                    kind.full_amount = n as u32;
                    explicit_full = true;
                }
                "looks" if val.tag != 0 => {
                    let items = api::list_items(cx, val)?;
                    for (idx, entry) in items.into_iter().enumerate() {
                        let band = (idx + 1) as u8;
                        if band as usize > MAX_BANDS {
                            return Err("too many band looks".into());
                        }
                        // Support both plain list indexed 1..=N and assoc list keyed by "1".."N" or 1..N.
                        if let Some(assoc_val) = cx.vm.lists().get(val.data, entry) {
                            let parsed_band = if entry.tag == 0x2a {
                                entry.as_f32() as u8
                            } else if entry.tag == 0x06 {
                                cx.vm.string_of(entry.data).parse::<u8>().unwrap_or(0)
                            } else {
                                0
                            };
                            if parsed_band >= 1 && (parsed_band as usize) <= MAX_BANDS {
                                pending_looks.push((parsed_band, assoc_val));
                            }
                        } else if entry.tag != 0 {
                            pending_looks.push((band, entry));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let reg = registry(cx);
    let kind_id = reg.borrow_mut().register_kind(kind)?;
    for (band, look_val) in pending_looks {
        reg.borrow_mut().looks.set_from_val(cx, kind_id, band, look_val)?;
    }
    ok()
}

fn set_look(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let name = api::arg_text(cx, args, 0)?;
    let band = api::arg_int(cx, args, 1)?;
    if !(1..=MAX_BANDS as i64).contains(&band) {
        return Err(format!("band must be in 1..={MAX_BANDS}"));
    }
    let reg = registry(cx);
    let mut liq_guard = reg.borrow_mut();
    let liq = &mut *liq_guard;
    let kind_id = liq
        .kind_id(&name)
        .ok_or_else(|| format!("unknown liquid kind '{name}'"))?;
    liq.looks.set_from_val(cx, kind_id, band as u8, args[2])?;
    // Mark any currently wet tiles matching this (kind, band) visually dirty.
    let mut dirty = Vec::new();
    let mut dirty_sea = Vec::new();
    for (&z, level) in &liq.levels {
        for (&cc, chunk) in &level.chunks {
            for idx in 0..CHUNK_CELLS {
                if chunk.kind[idx] == kind_id && chunk.band[idx] == band as u8 {
                    let (x, y) = cell_xy(cc, idx);
                    dirty.push((x, y, z));
                }
            }
        }
        if level.sea.is_some_and(|s| s.kind == kind_id) {
            dirty_sea.push(z);
        }
    }
    liq.visual_dirty_cells.extend(dirty);
    for z in dirty_sea {
        if !liq.visual_dirty_sea_levels.contains(&z) {
            liq.visual_dirty_sea_levels.push(z);
        }
    }
    ok()
}

fn register_class(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let class_id = api::arg_class(cx, args, 0)?;
    if args[0].tag != 0x0a {
        return Err("argument 1 must be a turf typepath".into());
    }
    let flags = api::arg_int(cx, args, 1)?;
    if !(0..=i64::from(TILE_FLAG_MASK)).contains(&flags) {
        return Err("flags must be a bitmask in 0..=15".into());
    }
    let elevation = opt_elevation(cx, args, 2)?.unwrap_or(0);
    let reg = registry(cx);
    let mut liq = reg.borrow_mut();
    std::sync::Arc::make_mut(&mut liq.classes).register(
        class_id,
        flags as u8,
        elevation,
        &cx.vm.world.class_parents,
    );
    // Invalidate per-level class sea caches so sea fringes pick up new sea classes.
    for level in liq.levels.values_mut() {
        level.class_sea_cache = None;
    }
    ok()
}

fn set_config(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let fields = api::spec_fields(
        cx,
        args[0],
        &["enabled", "step_interval", "max_events", "max_events_per_tick", "mix_events"],
    )?;
    let reg = registry(cx);
    let mut liq = reg.borrow_mut();
    for (key, val) in fields {
        match key.as_str() {
            "enabled" => liq.config.enabled = val.truthy(),
            "step_interval" => {
                let n = api::arg_int(cx, &[val], 0)?;
                if !(1..=1000).contains(&n) {
                    return Err("'step_interval' must be in 1..=1000".into());
                }
                liq.config.step_interval = n as u32;
            }
            "max_events" => {
                let n = api::arg_int(cx, &[val], 0)?;
                if !(0..=65_536).contains(&n) {
                    return Err("'max_events' must be in 0..=65536".into());
                }
                liq.config.max_events = n as usize;
            }
            "max_events_per_tick" => {
                let n = api::arg_int(cx, &[val], 0)?;
                if !(0..=65_536).contains(&n) {
                    return Err("'max_events_per_tick' must be in 0..=65536".into());
                }
                liq.config.max_events_per_tick = n as usize;
            }
            "mix_events" => liq.config.mix_events = val.truthy(),
            _ => {}
        }
    }
    ok()
}

fn set_stack(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let depth = cx.vm.world.grid.borrow().dimensions.2 as u16;
    let z = u16_arg(cx, args, 0)?;
    let below = u16_arg(cx, args, 1)?;
    let above = u16_arg(cx, args, 2)?;
    if z < 1 || z > depth || below > depth || above > depth || below == z || above == z {
        return Err("invalid stack levels".into());
    }
    let plane_offset = match args.get(3) {
        Some(&v) if v.tag != 0 => Some(u16_arg(cx, args, 3)?),
        _ => None,
    };
    registry(cx).borrow_mut().set_stack(z, below, above, plane_offset);
    ok()
}

fn set_block(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, _) = turf_coords(cx, args, 0)?;
    let mask = api::arg_int(cx, args, 1)?;
    if !(0..=i64::from(DIR_ALL)).contains(&mask) {
        return Err("dir_mask must be in 0..=63".into());
    }
    registry(cx).borrow_mut().set_block(x, y, z, mask as u8);
    ok()
}

fn set_tile(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, _) = turf_coords(cx, args, 0)?;
    let flags = if args[1].tag == 0 {
        None
    } else {
        let f = api::arg_int(cx, args, 1)?;
        if !(0..=i64::from(TILE_FLAG_MASK)).contains(&f) {
            return Err("flags must be in 0..=15 or null".into());
        }
        Some(f as u8)
    };
    let elev = opt_elevation(cx, args, 2)?;
    registry(cx).borrow_mut().set_tile(x, y, z, flags, elev);
    ok()
}

fn set_region(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (mw, mh, md) = cx.vm.world.grid.borrow().dimensions;
    let z = u16_arg(cx, args, 0)?;
    let x = u16_arg(cx, args, 1)?;
    let y = u16_arg(cx, args, 2)?;
    let w = u16_arg(cx, args, 3)?;
    let h = u16_arg(cx, args, 4)?;
    if z < 1
        || i32::from(z) > md
        || x < 1
        || y < 1
        || w < 1
        || h < 1
        || i32::from(x) + i32::from(w) - 1 > mw
        || i32::from(y) + i32::from(h) - 1 > mh
    {
        return Err("region rectangle outside world bounds".into());
    }
    let flags = if args[5].tag == 0 {
        None
    } else {
        let f = api::arg_int(cx, args, 5)?;
        if !(0..=i64::from(TILE_FLAG_MASK)).contains(&f) {
            return Err("flags must be in 0..=15 or null".into());
        }
        Some(f as u8)
    };
    let elev = opt_elevation(cx, args, 6)?;
    registry(cx).borrow_mut().set_region(z, x, y, w, h, flags, elev);
    ok()
}

fn set_sea(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let depth = cx.vm.world.grid.borrow().dimensions.2 as u16;
    let z = u16_arg(cx, args, 0)?;
    if z < 1 || z > depth {
        return Err("z level out of range".into());
    }
    let kind_name = if args[1].tag == 0 {
        None
    } else {
        Some(api::arg_text(cx, args, 1)?)
    };
    let height_i = api::arg_int(cx, args, 2)?;
    if !(-32_000..=i64::from(MAX_AMOUNT)).contains(&height_i) {
        return Err("sea height out of range".into());
    }
    let reg = registry(cx);
    let mut liq = reg.borrow_mut();
    let kind_id = match kind_name {
        Some(name) => Some(
            liq.kind_id(&name)
                .ok_or_else(|| format!("unknown liquid kind '{name}'"))?,
        ),
        None => None,
    };
    if liq.classes.has_sea_classes() {
        super::build_class_sea_cache_for_level(cx.vm, &mut liq, z);
    }
    let classes = std::sync::Arc::clone(&liq.classes);
    let lookup = super::VmStaticLookup { vm: cx.vm, classes };
    liq.set_sea(z, kind_id, height_i as i32, &lookup);
    ok()
}

fn set_source(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, _) = turf_coords(cx, args, 0)?;
    let kind_name = if args[1].tag == 0 {
        None
    } else {
        Some(api::arg_text(cx, args, 1)?)
    };
    let rate_i = api::arg_int(cx, args, 2)?;
    if !(0..=i64::from(MAX_AMOUNT)).contains(&rate_i) {
        return Err("source rate must be in 0..=16000000".into());
    }
    let max_h = match args.get(3) {
        Some(&v) if v.tag != 0 => {
            let n = api::arg_int(cx, args, 3)?;
            if n <= 0 {
                None
            } else {
                Some(n.min(i64::from(MAX_AMOUNT)) as i32)
            }
        }
        _ => None,
    };
    let reg = registry(cx);
    let mut liq = reg.borrow_mut();
    let kind_id = match kind_name {
        Some(name) if rate_i > 0 => Some(
            liq.kind_id(&name)
                .ok_or_else(|| format!("unknown liquid kind '{name}'"))?,
        ),
        _ => None,
    };
    liq.set_source(x, y, z, kind_id, rate_i as u32, max_h);
    ok()
}

fn set_sink(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, _) = turf_coords(cx, args, 0)?;
    let rate_i = api::arg_int(cx, args, 1)?;
    if !(0..=i64::from(MAX_AMOUNT)).contains(&rate_i) {
        return Err("sink rate must be in 0..=16000000".into());
    }
    registry(cx).borrow_mut().set_sink(x, y, z, rate_i as u32);
    ok()
}

fn add(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, id) = turf_coords(cx, args, 0)?;
    let name = api::arg_text(cx, args, 1)?;
    let raw = api::arg_num(cx, args, 2)?;
    if !raw.is_finite() || raw < 0.0 {
        return Err("amount must be finite and nonnegative".into());
    }
    let amount = (raw.round() as u32).min(MAX_AMOUNT);
    let reg = registry(cx);
    let mut liq = reg.borrow_mut();
    let kind_id = liq
        .kind_id(&name)
        .ok_or_else(|| format!("unknown liquid kind '{name}'"))?;
    let (cf, ce) = tile_class_props(cx, &liq, id);
    let (cc, idx) = chunk_of(x, y);
    let (flags, _, _) = liq
        .levels
        .get(&z)
        .and_then(|l| l.statics.get(&cc))
        .map_or((cf, ce, 0), |sc| sc.resolve(idx, cf, ce));
    let (added, band_notice, mix_notice) = liq.add_liquid(x, y, z, kind_id, amount, flags);
    if let Some(ev) = band_notice {
        if (flags & TILE_NO_OVERLAY) == 0 {
            liq.visual_dirty_cells.push((x, y, z));
        }
        let watched = liq.levels.get(&z).is_some_and(|l| l.is_watched(x, y))
            || super::vm_has_watched_occupant(cx.vm, &liq.watch_classes, id);
        if watched {
            let max_ev = liq.config.max_events;
            liq.events.push_band(ev, max_ev);
        }
    }
    if liq.config.mix_events && let Some(ev) = mix_notice {
        let max_ev = liq.config.max_events;
        liq.events.push_mix(ev, max_ev);
    }
    Ok(BridgeOut::Value(Val::num(added as f32)))
}

fn remove(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, id) = turf_coords(cx, args, 0)?;
    let raw = api::arg_num(cx, args, 1)?;
    if !raw.is_finite() || raw < 0.0 {
        return Err("amount must be finite and nonnegative".into());
    }
    let amount = (raw.round() as u32).min(MAX_AMOUNT);
    let Some(reg) = cx.vm.world.liquids.get() else {
        return Ok(BridgeOut::Value(Val::num(0.0)));
    };
    let mut liq = reg.borrow_mut();
    let only_kind = match args.get(2) {
        Some(&v) if v.tag != 0 => {
            let name = api::arg_text(cx, args, 2)?;
            match liq.kind_id(&name) {
                Some(k) => Some(k),
                None => return Ok(BridgeOut::Value(Val::num(0.0))),
            }
        }
        _ => None,
    };
    let (cf, ce) = tile_class_props(cx, &liq, id);
    let (cc, idx) = chunk_of(x, y);
    let (flags, _, _) = liq
        .levels
        .get(&z)
        .and_then(|l| l.statics.get(&cc))
        .map_or((cf, ce, 0), |sc| sc.resolve(idx, cf, ce));
    let (removed, band_notice) = liq.remove_liquid(x, y, z, amount, only_kind);
    if let Some(ev) = band_notice {
        if (flags & TILE_NO_OVERLAY) == 0 {
            liq.visual_dirty_cells.push((x, y, z));
        }
        let watched = liq.levels.get(&z).is_some_and(|l| l.is_watched(x, y))
            || super::vm_has_watched_occupant(cx.vm, &liq.watch_classes, id);
        if watched {
            let max_ev = liq.config.max_events;
            liq.events.push_band(ev, max_ev);
        }
    }
    Ok(BridgeOut::Value(Val::num(removed as f32)))
}

fn get(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, id) = turf_coords(cx, args, 0)?;
    let Some(reg) = cx.vm.world.liquids.get() else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let liq = reg.borrow();
    let (cf, ce) = tile_class_props(cx, &liq, id);
    let Some((kind_id, amount, band, surface_h)) = liq.get_effective(x, y, z, cf, ce) else {
        return Ok(BridgeOut::Value(Val::null()));
    };
    let kind_name = liq
        .kind(kind_id)
        .map(|k| k.name.clone())
        .unwrap_or_default();
    drop(liq);
    Ok(BridgeOut::Value(api::make_list(
        cx,
        &[
            api::make_text(cx, &kind_name),
            Val::num(amount as f32),
            Val::num(f32::from(band)),
            Val::num(surface_h as f32),
        ],
    )))
}

fn get_band(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, id) = turf_coords(cx, args, 0)?;
    let Some(reg) = cx.vm.world.liquids.get() else {
        return Ok(BridgeOut::Value(Val::num(0.0)));
    };
    let liq = reg.borrow();
    let (cf, ce) = tile_class_props(cx, &liq, id);
    let band = liq
        .get_effective(x, y, z, cf, ce)
        .map_or(0, |(_, _, b, _)| b);
    Ok(BridgeOut::Value(Val::num(f32::from(band))))
}

fn clear_region(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (mw, mh, md) = cx.vm.world.grid.borrow().dimensions;
    let z = u16_arg(cx, args, 0)?;
    let x = u16_arg(cx, args, 1)?;
    let y = u16_arg(cx, args, 2)?;
    let w = u16_arg(cx, args, 3)?;
    let h = u16_arg(cx, args, 4)?;
    if z < 1
        || i32::from(z) > md
        || x < 1
        || y < 1
        || w < 1
        || h < 1
        || i32::from(x) + i32::from(w) - 1 > mw
        || i32::from(y) + i32::from(h) - 1 > mh
    {
        return Err("region rectangle outside world bounds".into());
    }
    if let Some(reg) = cx.vm.world.liquids.get() {
        reg.borrow_mut().clear_region(z, x, y, w, h);
    }
    ok()
}

fn clear_level(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let depth = cx.vm.world.grid.borrow().dimensions.2 as u16;
    let z = u16_arg(cx, args, 0)?;
    if z < 1 || z > depth {
        return Err("z level out of range".into());
    }
    if let Some(reg) = cx.vm.world.liquids.get() {
        reg.borrow_mut().clear_level(z);
    }
    ok()
}

fn watch_classes(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let items = api::list_items(cx, args[0])?;
    let mut roots = Vec::with_capacity(items.len());
    for item in items {
        let class_id = api::arg_class(cx, &[item], 0)?;
        roots.push(class_id);
    }
    let reg = registry(cx);
    let mut liq = reg.borrow_mut();
    std::sync::Arc::make_mut(&mut liq.watch_classes).set(roots, &cx.vm.world.class_parents);
    ok()
}

fn watch_tile(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (x, y, z, _) = turf_coords(cx, args, 0)?;
    registry(cx).borrow_mut().watch_tile(x, y, z, args[1].truthy());
    ok()
}

fn watch_region(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let (mw, mh, md) = cx.vm.world.grid.borrow().dimensions;
    let z = u16_arg(cx, args, 0)?;
    let x = u16_arg(cx, args, 1)?;
    let y = u16_arg(cx, args, 2)?;
    let w = u16_arg(cx, args, 3)?;
    let h = u16_arg(cx, args, 4)?;
    if z < 1
        || i32::from(z) > md
        || x < 1
        || y < 1
        || w < 1
        || h < 1
        || i32::from(x) + i32::from(w) - 1 > mw
        || i32::from(y) + i32::from(h) - 1 > mh
    {
        return Err("watch region outside world bounds".into());
    }
    registry(cx)
        .borrow_mut()
        .watch_region(z, x, y, w, h, args[5].truthy());
    ok()
}

fn drain_events(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let limit = match args.first() {
        Some(&v) if v.tag != 0 => {
            usize::try_from(api::arg_int(cx, args, 0)?).map_err(|_| "negative event limit")?
        }
        _ => 256,
    };
    let Some(reg) = cx.vm.world.liquids.get() else {
        return Ok(BridgeOut::Value(api::make_list(cx, &[])));
    };
    let (drained, kind_names): (Vec<_>, Vec<String>) = {
        let mut liq = reg.borrow_mut();
        let evs = liq.events.drain(limit);
        let names = liq.kinds.iter().map(|k| k.name.clone()).collect();
        (evs, names)
    };
    if drained.is_empty() {
        return Ok(BridgeOut::Value(api::make_list(cx, &[])));
    }
    let kind_val = |k: u8| -> Val {
        if k == 0 {
            Val::null()
        } else {
            kind_names
                .get(usize::from(k - 1))
                .map_or_else(Val::null, |s| api::make_text(cx, s))
        }
    };
    let mut rows = Vec::with_capacity(drained.len());
    for ev in drained {
        match ev {
            events::QueuedEvent::Band(b) => {
                let Some(turf) = cx.vm.turf_at(i32::from(b.x), i32::from(b.y), i32::from(b.z)) else {
                    continue;
                };
                rows.push(api::make_list(
                    cx,
                    &[
                        Val::num(1.0),
                        Val::object(turf),
                        kind_val(b.old_kind),
                        Val::num(f32::from(b.old_band)),
                        kind_val(b.new_kind),
                        Val::num(f32::from(b.new_band)),
                        Val::num(b.amount as f32),
                    ],
                ));
            }
            events::QueuedEvent::Mix(m) => {
                let Some(turf) = cx.vm.turf_at(i32::from(m.x), i32::from(m.y), i32::from(m.z)) else {
                    continue;
                };
                rows.push(api::make_list(
                    cx,
                    &[
                        Val::num(2.0),
                        Val::object(turf),
                        kind_val(m.winner),
                        kind_val(m.other),
                        Val::num(m.total as f32),
                    ],
                ));
            }
        }
    }
    Ok(BridgeOut::Value(api::make_list(cx, &rows)))
}

fn stats(cx: &BridgeCx<'_, '_>, _: &[Val]) -> BridgeResult {
    let Some(reg) = cx.vm.world.liquids.get() else {
        return Ok(BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("wet_tiles", Val::num(0.0)),
                ("wet_chunks", Val::num(0.0)),
                ("active_tiles", Val::num(0.0)),
                ("active_chunks", Val::num(0.0)),
                ("sea_levels", Val::num(0.0)),
                ("sources", Val::num(0.0)),
                ("sinks", Val::num(0.0)),
                ("pending_events", Val::num(0.0)),
                ("dropped_events", Val::num(0.0)),
                ("total_events_emitted", Val::num(0.0)),
                ("total_steps", Val::num(0.0)),
                ("last_step_worker_ms", Val::num(0.0)),
                ("last_step_game_ms", Val::num(0.0)),
                ("visual_updates_last_tick", Val::num(0.0)),
                ("memory_bytes", Val::num(0.0)),
            ],
        )));
    };
    let liq = reg.borrow();
    let sea_levels = liq.levels.values().filter(|l| l.sea.is_some()).count();
    let sources: usize = liq.levels.values().map(|l| l.sources.len()).sum();
    let sinks: usize = liq.levels.values().map(|l| l.sinks.len()).sum();
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("wet_tiles", Val::num(liq.total_wet_tiles() as f32)),
            ("wet_chunks", Val::num(liq.total_wet_chunks() as f32)),
            ("active_tiles", Val::num(liq.total_active_tiles() as f32)),
            ("active_chunks", Val::num(liq.total_active_chunks() as f32)),
            ("sea_levels", Val::num(sea_levels as f32)),
            ("sources", Val::num(sources as f32)),
            ("sinks", Val::num(sinks as f32)),
            ("pending_events", Val::num(liq.events.len() as f32)),
            ("dropped_events", Val::num(liq.events.dropped as f32)),
            ("total_events_emitted", Val::num(liq.events.total_emitted as f32)),
            ("total_steps", Val::num(liq.total_steps as f32)),
            ("last_step_worker_ms", Val::num(liq.last_step_worker_ms)),
            ("last_step_game_ms", Val::num(liq.last_step_game_ms)),
            ("visual_updates_last_tick", Val::num(liq.visual_updates_last_tick as f32)),
            ("memory_bytes", Val::num(liq.memory_bytes() as f32)),
        ],
    )))
}
