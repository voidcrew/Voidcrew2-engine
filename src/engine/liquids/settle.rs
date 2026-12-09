//! Off-game-thread run-to-settle job for planet generation.
//!
//! Snapshots the static geometry, sea boundaries, sources, sinks, and initial
//! liquid of the requested z-levels into a self-contained `Send + Sync` payload,
//! steps it on the engine worker pool (`Engine.jobs`), and commits the settled
//! chunks back into `WorldState.liquids` on completion.

use super::step::{StaticLookup, step_with};
use super::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeOut, BridgeResult};
use crate::engine::jobs::{GenCx, JobHandle, JobSpec};
use crate::runtime::Val;
use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

struct LevelStaticGrid {
    x0: u16,
    y0: u16,
    w: u16,
    h: u16,
    /// `(class_flags, class_elevation)` per tile in `[x0..x0+w, y0..y0+h]`.
    cells: Vec<(u8, i16)>,
}

impl LevelStaticGrid {
    #[inline]
    fn get(&self, x: u16, y: u16) -> (u8, i16) {
        if x < self.x0 || y < self.y0 {
            return (TILE_SOLID, 0);
        }
        let dx = x - self.x0;
        let dy = y - self.y0;
        if dx >= self.w || dy >= self.h {
            return (TILE_SOLID, 0);
        }
        self.cells[usize::from(dy) * usize::from(self.w) + usize::from(dx)]
    }
}

struct SnapshotLookup {
    grids: HashMap<u16, LevelStaticGrid>,
}

impl StaticLookup for SnapshotLookup {
    #[inline]
    fn class_props(&self, x: u16, y: u16, z: u16) -> (u8, i16) {
        match self.grids.get(&z) {
            Some(g) => g.get(x, y),
            None => (TILE_SOLID, 0),
        }
    }
}

struct SettleInput {
    levels_list: Vec<u16>,
    rect: Option<(u16, u16, u16, u16)>,
    max_steps: u32,
    emit_events: bool,
    sim: Liquids,
    lookup: SnapshotLookup,
    pours: Vec<(u16, u16, u16, u8, u32)>,
}

pub(super) struct SettleOutput {
    levels_list: Vec<u16>,
    rect: Option<(u16, u16, u16, u16)>,
    emit_events: bool,
    steps_run: u32,
    settled: bool,
    worker_ms: f64,
    levels: BTreeMap<u16, LevelLiquids>,
    band_notices: Vec<BandNotice>,
    mix_notices: Vec<MixNotice>,
}

fn run_settle(input: SettleInput, cx: &dyn GenCx) -> Result<SettleOutput, String> {
    let start = Instant::now();
    let SettleInput {
        levels_list,
        rect,
        max_steps,
        emit_events,
        mut sim,
        lookup,
        pours,
    } = input;

    let mut all_bands = Vec::new();
    let mut all_mixes = Vec::new();

    for (x, y, z, kind_id, amount) in pours {
        let (cf, _) = lookup.class_props(x, y, z);
        let (cc, idx) = chunk_of(x, y);
        let flags = sim
            .levels
            .get(&z)
            .and_then(|l| l.statics.get(&cc))
            .map_or(cf, |sc| sc.resolve(idx, cf, 0).0);
        let (_, b, m) = sim.add_liquid(x, y, z, kind_id, amount, flags);
        if emit_events {
            if let Some(ev) = b {
                all_bands.push(ev);
            }
            if let Some(ev) = m {
                all_mixes.push(ev);
            }
        }
    }

    // Wake sea fringes for all levels that have a sea configured.
    for &z in &levels_list {
        if sim.levels.get(&z).is_some_and(|l| l.sea.is_some()) {
            sim.wake_sea_fringe(z, &lookup);
        }
    }

    let mut steps_run = 0u32;
    let mut settled = false;
    for step in 0..max_steps {
        if step & 7 == 0 {
            if cx.cancelled() {
                return Err("cancelled".into());
            }
            if max_steps > 0 {
                cx.set_progress(((u64::from(step) * 100) / u64::from(max_steps)).min(99) as u8);
            }
        }
        let report = step_with(&mut sim, &lookup, |len, body| {
            cx.par_for(len, 1, &|_, r| body(r));
        });
        steps_run += 1;
        if emit_events {
            all_bands.extend(report.band_notices);
            all_mixes.extend(report.mix_notices);
        }
        if sim.total_active_tiles() == 0 {
            // Confirm no persistent source still wants to emit.
            let any_pending_source = sim.levels.iter().any(|(&z, l)| {
                l.sources.iter().any(|(&(x, y), src)| {
                    if src.rate == 0 {
                        return false;
                    }
                    let Some(k) = sim.kind(src.kind) else {
                        return false;
                    };
                    let (cf, ce) = lookup.class_props(x, y, z);
                    let (cc, idx) = chunk_of(x, y);
                    let (_, elev, _) = l
                        .statics
                        .get(&cc)
                        .map_or((cf, ce, 0), |sc| sc.resolve(idx, cf, ce));
                    let cap_h = src
                        .max_height
                        .unwrap_or_else(|| i32::from(elev) + k.full_amount as i32);
                    let (_, amt, _) = l.get_cell(x, y);
                    i32::from(elev) + (amt as i32) < cap_h
                })
            });
            if !any_pending_source {
                settled = true;
                break;
            }
        }
    }
    cx.set_progress(100);

    Ok(SettleOutput {
        levels_list,
        rect,
        emit_events,
        steps_run,
        settled,
        worker_ms: start.elapsed().as_secs_f64() * 1000.0,
        levels: sim.levels,
        band_notices: all_bands,
        mix_notices: all_mixes,
    })
}

pub(super) fn begin(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let vm = cx.vm;
    let (w, h, d) = vm.world.grid.borrow().dimensions;
    let dims = (w as u16, h as u16, d as u16);

    // Argument 0: single z integer or list of z integers.
    let levels_list: Vec<u16> = if args[0].tag == 0x2a {
        let z = api::arg_int(cx, args, 0)?;
        if z < 1 || z > i64::from(d) {
            return Err("z level out of range".into());
        }
        vec![z as u16]
    } else {
        let mut zs = Vec::new();
        for item in api::list_items(cx, args[0])? {
            if item.tag != 0x2a {
                return Err("levels list must contain integers".into());
            }
            let z = item.as_f32();
            if z.fract() != 0.0 || z < 1.0 || z > d as f32 {
                return Err("z level out of range".into());
            }
            let zu = z as u16;
            if !zs.contains(&zu) {
                zs.push(zu);
            }
        }
        if zs.is_empty() {
            return Err("levels list must not be empty".into());
        }
        zs
    };

    let max_steps_i = api::arg_int(cx, args, 1)?;
    if !(0..=100_000).contains(&max_steps_i) {
        return Err("max_steps must be in 0..=100000".into());
    }
    let max_steps = max_steps_i as u32;

    let mut rect: Option<(u16, u16, u16, u16)> = None;
    let mut keep_sources = true;
    let mut emit_events = false;
    let mut raw_pours: Vec<(u16, u16, u16, String, u32)> = Vec::new();

    if let Some(&opt) = args.get(2)
        && opt.tag != 0
    {
        for (key, val) in api::spec_fields(cx, opt, &["rect", "pours", "keep_sources", "emit_events"])? {
            match key.as_str() {
                "rect" if val.tag != 0 => {
                    let row = api::list_items(cx, val)?;
                    if row.len() != 4 {
                        return Err("options 'rect' must be list(x, y, w, h)".into());
                    }
                    let rx = api::arg_int(cx, &row, 0)?;
                    let ry = api::arg_int(cx, &row, 1)?;
                    let rw = api::arg_int(cx, &row, 2)?;
                    let rh = api::arg_int(cx, &row, 3)?;
                    if rx < 1
                        || ry < 1
                        || rw < 1
                        || rh < 1
                        || rx + rw - 1 > i64::from(w)
                        || ry + rh - 1 > i64::from(h)
                    {
                        return Err("options 'rect' outside world bounds".into());
                    }
                    rect = Some((rx as u16, ry as u16, rw as u16, rh as u16));
                }
                "keep_sources" => {
                    keep_sources = val.truthy();
                }
                "emit_events" => {
                    emit_events = val.truthy();
                }
                "pours" if val.tag != 0 => {
                    for entry in api::list_items(cx, val)? {
                        let row = api::list_items(cx, entry)?;
                        if row.len() != 5 {
                            return Err("each pour must be list(x, y, z, kind, amount)".into());
                        }
                        let px = api::arg_int(cx, &row, 0)?;
                        let py = api::arg_int(cx, &row, 1)?;
                        let pz = api::arg_int(cx, &row, 2)?;
                        let kind_name = api::arg_text(cx, &row, 3)?;
                        let amt = api::arg_num(cx, &row, 4)?;
                        if !amt.is_finite() || amt < 0.0 {
                            return Err("pour amount must be finite and nonnegative".into());
                        }
                        if px < 1
                            || py < 1
                            || pz < 1
                            || px > i64::from(w)
                            || py > i64::from(h)
                            || pz > i64::from(d)
                        {
                            return Err("pour coordinates outside world bounds".into());
                        }
                        raw_pours.push((
                            px as u16,
                            py as u16,
                            pz as u16,
                            kind_name,
                            (amt.round() as u32).min(MAX_AMOUNT),
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    let reg = super::bridge::registry(cx);
    let mut liq = reg.borrow_mut();

    // Ensure class sea caches are populated for selected levels if sea classes exist.
    if liq.classes.has_sea_classes() {
        for &z in &levels_list {
            super::build_class_sea_cache_for_level(vm, &mut liq, z);
        }
    }

    // Resolve pour kind names against registered kinds.
    let mut pours = Vec::with_capacity(raw_pours.len());
    for (px, py, pz, name, amt) in raw_pours {
        let kid = liq
            .kind_id(&name)
            .ok_or_else(|| format!("unknown liquid kind '{name}'"))?;
        pours.push((px, py, pz, kid, amt));
    }

    let (x0, y0, rw, rh) = rect.unwrap_or((1, 1, dims.0, dims.1));
    let mut grids = HashMap::with_capacity(levels_list.len());
    let mut bytes_hint = 0usize;
    let tiles = vm.world.tiles.as_deref();
    let heap = vm.heap();
    for &z in &levels_list {
        let count = usize::from(rw) * usize::from(rh);
        let mut cells = Vec::with_capacity(count);
        for dy in 0..rh {
            let y = y0 + dy;
            for dx in 0..rw {
                let x = x0 + dx;
                let class_id = if let Some(t) = tiles {
                    t.class_of(crate::engine::tiles::tile_id(x, y, z))
                } else {
                    vm.turf_at(i32::from(x), i32::from(y), i32::from(z))
                        .and_then(|id| heap.class_of(id))
                };
                let props = class_id.map_or((0, 0), |c| liq.classes.get(c));
                cells.push(props);
            }
        }
        bytes_hint += count * std::mem::size_of::<(u8, i16)>();
        grids.insert(z, LevelStaticGrid { x0, y0, w: rw, h: rh, cells });
    }

    let mut sim = Liquids::new(dims);
    sim.config = liq.config;
    sim.config.enabled = true;
    sim.kinds = liq.kinds.clone();
    sim.kind_by_name = liq.kind_by_name.clone();
    for &z in &levels_list {
        if let Some(src_level) = liq.levels.get(&z) {
            let mut copy = src_level.clone();
            if !keep_sources {
                copy.sources.clear();
            }
            if !emit_events {
                copy.watched.clear();
            }
            // Sever stack links pointing outside the settled level set.
            if copy.stack.below != 0 && !levels_list.contains(&copy.stack.below) {
                copy.stack.below = 0;
            }
            if copy.stack.above != 0 && !levels_list.contains(&copy.stack.above) {
                copy.stack.above = 0;
            }
            bytes_hint += copy.approx_bytes();
            sim.levels.insert(z, copy);
        }
    }
    drop(liq);

    let input = SettleInput {
        levels_list,
        rect,
        max_steps,
        emit_events,
        sim,
        lookup: SnapshotLookup { grids },
        pours,
    };

    let seed = vm.now.get() ^ (u64::from(max_steps) << 32);
    let handle = vm
        .engine
        .jobs
        .submit(
            vm.now.get(),
            JobSpec {
                system: "liquids",
                seed,
                deadline_tick: None,
                latency_ticks: None,
                bytes_hint: bytes_hint.max(4096),
                run: Box::new(move |gcx| {
                    let out = run_settle(input, gcx)?;
                    Ok(Box::new(out))
                }),
            },
        )
        .ok_or("liquid settle job queue is full")?;

    Ok(BridgeOut::Value(Val::num(handle.0 as f32)))
}

pub(super) fn commit(cx: &BridgeCx<'_, '_>, args: &[Val]) -> BridgeResult {
    let start = Instant::now();
    let handle = JobHandle(
        u32::try_from(api::arg_int(cx, args, 0)?).map_err(|_| "invalid job handle")?,
    );
    let out = *cx.vm.engine.jobs.take_output::<SettleOutput>(handle)?;
    cx.vm.engine.jobs.record_commit(cx.vm.now.get(), handle)?;

    let reg = super::bridge::registry(cx);
    let mut liq_guard = reg.borrow_mut();
    let liq = &mut *liq_guard;

    let mut wet_tiles = 0usize;
    let mut active_tiles = 0usize;
    for &z in &out.levels_list {
        if z < 1 || z > liq.dimensions.2 {
            continue;
        }
        let Some(settled_level) = out.levels.get(&z) else {
            continue;
        };
        if let Some((rx, ry, rw, rh)) = out.rect {
            let x1 = rx.saturating_add(rw - 1).min(liq.dimensions.0);
            let y1 = ry.saturating_add(rh - 1).min(liq.dimensions.1);
            let dst = liq.levels.entry(z).or_default();
            // Replace only cells inside the requested rectangle.
            for py in ry..=y1 {
                for px in rx..=x1 {
                    let (ok, _, ob) = dst.get_cell(px, py);
                    let (nk, na, nb) = settled_level.get_cell(px, py);
                    dst.set_cell(px, py, nk, na, nb);
                    if (ok, ob) != (nk, nb) {
                        liq.visual_dirty_cells.push((px, py, z));
                    }
                    let (cc, idx) = chunk_of(px, py);
                    let act = settled_level.active.get(&cc).is_some_and(|m| m.get(idx));
                    if act {
                        dst.mark_active(px, py);
                    } else if let Some(m) = dst.active.get_mut(&cc) {
                        m.set(idx, false);
                        if m.is_empty() {
                            dst.active.remove(&cc);
                        }
                    }
                }
            }
            wet_tiles += dst.wet_tiles();
            active_tiles += dst.active_tiles();
        } else {
            let dst = liq.levels.entry(z).or_default();
            // Mark any cells whose (kind, band) changed compared to before commit.
            for (&cc, old_c) in &dst.chunks {
                if !settled_level.chunks.contains_key(&cc) {
                    for idx in 0..CHUNK_CELLS {
                        if old_c.band[idx] > 0 {
                            let (px, py) = cell_xy(cc, idx);
                            liq.visual_dirty_cells.push((px, py, z));
                        }
                    }
                }
            }
            for (&cc, new_c) in &settled_level.chunks {
                let old_c = dst.chunks.get(&cc);
                for idx in 0..CHUNK_CELLS {
                    let ok = old_c.map_or(0, |c| c.kind[idx]);
                    let ob = old_c.map_or(0, |c| c.band[idx]);
                    if (ok, ob) != (new_c.kind[idx], new_c.band[idx]) {
                        let (px, py) = cell_xy(cc, idx);
                        liq.visual_dirty_cells.push((px, py, z));
                    }
                }
            }
            dst.chunks = settled_level.chunks.clone();
            dst.active = settled_level.active.clone();
            wet_tiles += dst.wet_tiles();
            active_tiles += dst.active_tiles();
        }
    }

    if out.emit_events {
        let max_ev = liq.config.max_events;
        for b in out.band_notices {
            liq.events.push_band(b, max_ev);
        }
        for m in out.mix_notices {
            liq.events.push_mix(m, max_ev);
        }
    }

    let commit_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(BridgeOut::Value(api::make_assoc(
        cx,
        &[
            ("steps", Val::num(out.steps_run as f32)),
            ("settled", Val::num(u8::from(out.settled) as f32)),
            ("wet_tiles", Val::num(wet_tiles as f32)),
            ("active_tiles", Val::num(active_tiles as f32)),
            ("worker_ms", api::make_num(out.worker_ms)),
            ("commit_ms", api::make_num(commit_ms)),
        ],
    )))
}
