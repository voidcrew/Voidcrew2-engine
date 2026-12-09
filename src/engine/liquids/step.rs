//! Two-phase chunk-parallel deterministic liquid simulation step.
//!
//! Phase 1 (parallel over active chunks):
//!   Reads frozen `Liquids` + `StaticLookup`, computes outgoing flow packets
//!   (fall down, cardinal outflows, sea inflow, source inflow, sink drain) for
//!   each active cell into per-chunk private buffers.
//!
//! Phase 2 (parallel over affected destination chunks):
//!   Gathers remaining liquid + incoming packets in fixed canonical order
//!   (`[Above, North, South, East, West, Sea, Source]`), combines mixed kinds
//!   deterministically (largest total amount wins, tie -> lowest kind id),
//!   updates chunk state, computes next-step active cells, and records band/mix
//!   transitions in canonical cell order.
//!
//! Merge (serial, O(affected chunks)):
//!   Installs updated chunks (dropping dry chunks), installs next-step active
//!   chunk masks, and appends events/visual changes in canonical `(z, cy, cx, idx)`
//!   order. Output is identical for 1 or N worker threads.

use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::OnceLock;

/// Read-only static terrain & occupancy view used by worker threads during a step.
pub(crate) trait StaticLookup {
    /// Returns `(class_flags, class_elevation)` for the tile at `(x, y, z)`.
    fn class_props(&self, x: u16, y: u16, z: u16) -> (u8, i16);
    /// Whether `(x, y, z)` currently holds a movable matching the game's watched classes.
    fn has_watched_occupant(&self, _x: u16, _y: u16, _z: u16) -> bool {
        false
    }
}

/// Pure static lookup for standalone tests (all terrain properties live in `StaticChunk`).
#[cfg(test)]
pub(crate) struct EmptyLookup;
#[cfg(test)]
impl StaticLookup for EmptyLookup {
    #[inline]
    fn class_props(&self, _x: u16, _y: u16, _z: u16) -> (u8, i16) {
        (0, 0)
    }
}

/// Outgoing & local flows computed for one active cell in Phase 1.
#[derive(Clone, Copy, Default)]
struct CellFlows {
    kind: u8,
    fall_down: u32,
    out: [u32; 4], // N, S, E, W
    sea_in_kind: u8,
    sea_in: u32,
    source_in_kind: u8,
    source_in: u32,
    sink_out: u32,
    entombed_clear: bool,
}

impl CellFlows {
    #[inline]
    fn total_out(self) -> u32 {
        self.fall_down
            + self.out[0]
            + self.out[1]
            + self.out[2]
            + self.out[3]
            + self.sink_out
    }
}

struct ActiveChunkFlows {
    key: (u16, ChunkCoord),
    mask: Mask,
    flows: Box<[CellFlows; CHUNK_CELLS]>,
    // Border flags for quick destination chunk discovery.
    spills_n: bool,
    spills_s: bool,
    spills_e: bool,
    spills_w: bool,
    spills_down: bool,
}

struct ChunkUpdate {
    key: (u16, ChunkCoord),
    chunk: Option<LiquidChunk>,
    next_active_here: Mask,
    next_active_n: Mask,
    next_active_s: Mask,
    next_active_e: Mask,
    next_active_w: Mask,
    next_active_down: Mask,
    next_active_up: Mask,
    band_notices: Vec<BandNotice>,
    mix_notices: Vec<MixNotice>,
    visual_dirty: Vec<(u16, u16, u16)>,
}

#[derive(Default)]
pub(crate) struct StepReport {
    pub active_cells: usize,
    pub band_notices: Vec<BandNotice>,
    pub mix_notices: Vec<MixNotice>,
    pub visual_dirty: Vec<(u16, u16, u16)>,
}

struct ChunkView<'a> {
    liquids: &'a Liquids,
    lookup: &'a dyn StaticLookup,
    z: u16,
    cc: ChunkCoord,
    level: &'a LevelLiquids,
    below_z: u16,
    below_level: Option<&'a LevelLiquids>,
    own_liq: Option<&'a LiquidChunk>,
    n_liq: Option<&'a LiquidChunk>,
    s_liq: Option<&'a LiquidChunk>,
    e_liq: Option<&'a LiquidChunk>,
    w_liq: Option<&'a LiquidChunk>,
    below_liq: Option<&'a LiquidChunk>,
    own_stat: Option<&'a StaticChunk>,
    n_stat: Option<&'a StaticChunk>,
    s_stat: Option<&'a StaticChunk>,
    e_stat: Option<&'a StaticChunk>,
    w_stat: Option<&'a StaticChunk>,
    below_stat: Option<&'a StaticChunk>,
    has_sources: bool,
    has_sinks: bool,
    below_has_sinks: bool,
}

impl<'a> ChunkView<'a> {
    fn new(
        liquids: &'a Liquids,
        lookup: &'a dyn StaticLookup,
        z: u16,
        cc: ChunkCoord,
    ) -> Option<Self> {
        let (w, h, d) = liquids.dimensions;
        let max_cx = w.saturating_sub(1) / CHUNK_SIDE;
        let max_cy = h.saturating_sub(1) / CHUNK_SIDE;
        let level = liquids.levels.get(&z)?;
        let (cx, cy) = cc;
        let below_z = level.stack.below;
        let below_level = (below_z >= 1 && below_z <= d && below_z != z)
            .then(|| liquids.levels.get(&below_z))
            .flatten();
        Some(Self {
            liquids,
            lookup,
            z,
            cc,
            level,
            below_z,
            below_level,
            own_liq: level.chunks.get(&cc),
            n_liq: (cy < max_cy).then(|| level.chunks.get(&(cx, cy + 1))).flatten(),
            s_liq: (cy > 0).then(|| level.chunks.get(&(cx, cy - 1))).flatten(),
            e_liq: (cx < max_cx).then(|| level.chunks.get(&(cx + 1, cy))).flatten(),
            w_liq: (cx > 0).then(|| level.chunks.get(&(cx - 1, cy))).flatten(),
            below_liq: below_level.and_then(|bl| bl.chunks.get(&cc)),
            own_stat: level.statics.get(&cc),
            n_stat: (cy < max_cy).then(|| level.statics.get(&(cx, cy + 1))).flatten(),
            s_stat: (cy > 0).then(|| level.statics.get(&(cx, cy - 1))).flatten(),
            e_stat: (cx < max_cx).then(|| level.statics.get(&(cx + 1, cy))).flatten(),
            w_stat: (cx > 0).then(|| level.statics.get(&(cx - 1, cy))).flatten(),
            below_stat: below_level.and_then(|bl| bl.statics.get(&cc)),
            has_sources: !level.sources.is_empty(),
            has_sinks: !level.sinks.is_empty(),
            below_has_sinks: below_level.is_some_and(|bl| !bl.sinks.is_empty()),
        })
    }

    #[inline(always)]
    fn static_in(&self, sc: Option<&StaticChunk>, idx: usize, x: u16, y: u16, z: u16) -> (u8, i16, u8) {
        let (cf, ce) = self.lookup.class_props(x, y, z);
        match sc {
            Some(s) => s.resolve(idx, cf, ce),
            None => (cf, ce, 0),
        }
    }

    #[inline(always)]
    fn liq_in(lc: Option<&LiquidChunk>, idx: usize) -> (u8, u32) {
        match lc {
            Some(c) => (c.kind[idx], c.amount[idx]),
            None => (0, 0),
        }
    }

    #[inline(always)]
    fn neighbor_slot(&self, lx: usize, ly: usize, dir: usize) -> (Option<&LiquidChunk>, Option<&StaticChunk>, usize) {
        const SIDE: usize = CHUNK_SIDE as usize;
        match dir {
            0 => {
                if ly + 1 < SIDE {
                    (self.own_liq, self.own_stat, (ly + 1) * SIDE + lx)
                } else {
                    (self.n_liq, self.n_stat, lx)
                }
            }
            1 => {
                if ly > 0 {
                    (self.own_liq, self.own_stat, (ly - 1) * SIDE + lx)
                } else {
                    (self.s_liq, self.s_stat, (SIDE - 1) * SIDE + lx)
                }
            }
            2 => {
                if lx + 1 < SIDE {
                    (self.own_liq, self.own_stat, ly * SIDE + lx + 1)
                } else {
                    (self.e_liq, self.e_stat, ly * SIDE)
                }
            }
            _ => {
                if lx > 0 {
                    (self.own_liq, self.own_stat, ly * SIDE + lx - 1)
                } else {
                    (self.w_liq, self.w_stat, ly * SIDE + SIDE - 1)
                }
            }
        }
    }
}

fn compute_cell_flows(view: &ChunkView<'_>, idx: usize) -> CellFlows {
    let (x, y) = cell_xy(view.cc, idx);
    let (w, h, d) = view.liquids.dimensions;
    if x > w || y > h {
        return CellFlows::default();
    }
    let lx = idx % usize::from(CHUNK_SIDE);
    let ly = idx / usize::from(CHUNK_SIDE);
    let (flags_a, elev_a, block_a) = view.static_in(view.own_stat, idx, x, y, view.z);
    if (flags_a & TILE_SEA) != 0 {
        // Sea tiles are Dirichlet boundaries, never simulated as flow sources.
        return CellFlows::default();
    }
    let (kind_a, amt_a) = ChunkView::liq_in(view.own_liq, idx);
    let mut cf = CellFlows {
        kind: kind_a,
        ..Default::default()
    };

    // Resolve the 4 cardinal neighbors once (hoisted chunk slices -> zero BTreeMap lookups).
    let mut n_static: [Option<(u8, i16, u8)>; 4] = [None; 4];
    let mut n_liq_amt: [u32; 4] = [0; 4];
    for dir in 0..4 {
        let (dx, dy) = CARDINAL_DELTAS[dir];
        let nx = i32::from(x) + dx;
        let ny = i32::from(y) + dy;
        if nx < 1 || ny < 1 || nx > i32::from(w) || ny > i32::from(h) {
            continue;
        }
        let (nlc, nsc, nidx) = view.neighbor_slot(lx, ly, dir);
        let st = view.static_in(nsc, nidx, nx as u16, ny as u16, view.z);
        n_static[dir] = Some(st);
        n_liq_amt[dir] = ChunkView::liq_in(nlc, nidx).1;
    }

    // Case 1: Tile became SOLID while still holding liquid — displace out to open neighbors.
    if (flags_a & TILE_SOLID) != 0 {
        if amt_a == 0 {
            return cf;
        }
        let mut open_dirs = [false; 4];
        let mut open_count = 0u32;
        for dir in 0..4 {
            let Some((nf, _, nb)) = n_static[dir] else {
                continue;
            };
            if (nf & TILE_SOLID) != 0 {
                continue;
            }
            if (block_a & CARDINAL_BITS[dir]) != 0 || (nb & CARDINAL_OPP_BITS[dir]) != 0 {
                continue;
            }
            open_dirs[dir] = true;
            open_count += 1;
        }
        if open_count > 0 {
            let base = amt_a / open_count;
            let mut rem = amt_a % open_count;
            for dir in 0..4 {
                if open_dirs[dir] {
                    cf.out[dir] = base + u32::from(rem > 0);
                    rem = rem.saturating_sub(1);
                }
            }
        } else {
            cf.entombed_clear = true;
        }
        return cf;
    }

    // Active sinks drain directly from amt_a.
    let mut rem_a = amt_a;
    if view.has_sinks && rem_a > 0 {
        let sink_rate = view.level.sinks.get(&(x, y)).copied().unwrap_or(0);
        if sink_rate > 0 {
            let drain = rem_a.min(sink_rate);
            cf.sink_out = drain;
            rem_a -= drain;
        }
    }

    // Active persistent sources feed into this cell up to max_height.
    if view.has_sources
        && let Some(&src) = view.level.sources.get(&(x, y))
        && src.rate > 0
        && let Some(src_kind) = view.liquids.kind(src.kind)
    {
        let cap_h = src
            .max_height
            .unwrap_or_else(|| i32::from(elev_a) + src_kind.full_amount as i32);
        let cur_h = i32::from(elev_a) + amt_a as i32;
        if cur_h < cap_h {
            let deficit = (cap_h - cur_h) as u32;
            let room = MAX_AMOUNT.saturating_sub(amt_a);
            let add = src.rate.min(deficit).min(room);
            if add > 0 {
                cf.source_in_kind = src.kind;
                cf.source_in = add;
            }
        }
    }

    // Sea inflow (if any unblocked cardinal neighbor is a SEA tile and sea is enabled on z).
    if let Some(sea) = view.level.sea
        && let Some(sea_kind) = view.liquids.kind(sea.kind)
    {
        let mut sea_edges = 0u32;
        for dir in 0..4 {
            let Some((nf, _, nb)) = n_static[dir] else {
                continue;
            };
            if (nf & TILE_SEA) == 0 || (nf & TILE_SOLID) != 0 {
                continue;
            }
            if (block_a & CARDINAL_BITS[dir]) != 0 || (nb & CARDINAL_OPP_BITS[dir]) != 0 {
                continue;
            }
            sea_edges += 1;
        }
        if sea_edges > 0 {
            let target = (i64::from(sea.height) - i64::from(elev_a)).max(0) as u32;
            let target = target.min(MAX_AMOUNT);
            if amt_a < target {
                let deficit = u64::from(target - amt_a);
                let mut inflow =
                    (deficit * u64::from(sea_kind.flow_rate) * u64::from(sea_edges)) / 5000;
                if inflow == 0 && deficit >= 1 {
                    inflow = 1;
                }
                inflow = inflow.min(deficit);
                cf.sea_in_kind = sea.kind;
                cf.sea_in = inflow as u32;
            }
        }
    }

    if rem_a == 0 || kind_a == 0 {
        return cf;
    }
    let Some(kind_cfg) = view.liquids.kind(kind_a) else {
        return cf;
    };

    // Priority 1: Fall through open floor to below_z.
    let below_z = view.below_z;
    if (flags_a & TILE_OPEN_BELOW) != 0
        && below_z >= 1
        && below_z <= d
        && below_z != view.z
        && (block_a & DIR_DOWN) == 0
    {
        let (bf, _, bb) = view.static_in(view.below_stat, idx, x, y, below_z);
        if (bf & TILE_SOLID) == 0 && (bb & DIR_UP) == 0 {
            let room = if (bf & TILE_SEA) != 0
                || (view.below_has_sinks
                    && view.below_level.is_some_and(|bl| bl.sinks.contains_key(&(x, y))))
            {
                kind_cfg.fall_rate
            } else {
                let (_, amt_b) = ChunkView::liq_in(view.below_liq, idx);
                let cap = if (bf & TILE_OPEN_BELOW) != 0 {
                    kind_cfg.full_amount.saturating_mul(2)
                } else {
                    kind_cfg.full_amount
                };
                cap.saturating_sub(amt_b)
            };
            let fall = rem_a.min(kind_cfg.fall_rate).min(room);
            if fall > 0 {
                cf.fall_down = fall;
                rem_a -= fall;
            }
        }
    }

    if rem_a == 0 {
        return cf;
    }

    // Priority 2: Horizontal spread toward equal surface height = elevation + amount.
    let h_a = i64::from(elev_a) + i64::from(rem_a);
    let can_spread_normal = rem_a >= kind_cfg.spread_min;
    let mut diff = [0u64; 4];
    let mut is_sea_out = [false; 4];
    let mut count = 0u64;
    let mut sum_diff = 0u64;
    for dir in 0..4 {
        let Some((nf, ne, nb)) = n_static[dir] else {
            continue;
        };
        if (nf & TILE_SOLID) != 0 {
            continue;
        }
        if (block_a & CARDINAL_BITS[dir]) != 0 || (nb & CARDINAL_OPP_BITS[dir]) != 0 {
            continue;
        }
        if (nf & TILE_SEA) != 0 {
            if let Some(sea) = view.level.sea {
                let h_sea = i64::from(sea.height);
                if h_a > h_sea {
                    let d_val = (h_a - h_sea) as u64;
                    diff[dir] = d_val;
                    is_sea_out[dir] = true;
                    count += 1;
                    sum_diff += d_val;
                }
            }
        } else if can_spread_normal {
            let h_b = i64::from(ne) + i64::from(n_liq_amt[dir]);
            if h_a > h_b {
                let d_val = (h_a - h_b) as u64;
                diff[dir] = d_val;
                count += 1;
                sum_diff += d_val;
            }
        }
    }

    if count == 0 {
        return cf;
    }

    let mut out = [0u32; 4];
    let mut total = 0u64;
    for dir in 0..4 {
        if diff[dir] > 0 {
            let mut f = (diff[dir] * u64::from(kind_cfg.flow_rate)) / 5000;
            if f == 0 && (diff[dir] >= 2 || is_sea_out[dir]) {
                f = 1;
            }
            out[dir] = f as u32;
            total += f;
        }
    }
    if total == 0 {
        return cf;
    }

    // Cap outflow so A never drops below the mean of A and its lower neighbors
    // (or rem_a), guaranteeing monotonic convergence with zero oscillation.
    let any_sea = is_sea_out.iter().any(|&s| s);
    let mean_cap = if any_sea && sum_diff == 1 {
        1u64
    } else {
        let base = sum_diff / (count + 1);
        if any_sea && base == 0 { 1 } else { base }
    };
    let cap = u64::from(rem_a).min(mean_cap);
    if total > cap {
        if cap == 0 {
            out = [0; 4];
        } else {
            let mut order = [0usize, 1, 2, 3];
            order.sort_by(|&a, &b| diff[b].cmp(&diff[a]).then_with(|| a.cmp(&b)));
            let mut scaled_out = [0u32; 4];
            let mut used = 0u64;
            for &dir in &order {
                if out[dir] > 0 {
                    let s = (u64::from(out[dir]) * cap) / total;
                    scaled_out[dir] = s as u32;
                    used += s;
                }
            }
            let mut rem = cap - used;
            for &dir in &order {
                if rem == 0 {
                    break;
                }
                if out[dir] > scaled_out[dir] {
                    scaled_out[dir] += 1;
                    rem -= 1;
                }
            }
            out = scaled_out;
        }
    }

    cf.out = out;
    cf
}

/// Deterministic fixed-capacity kind accumulator (at most 8 packets per cell).
struct KindMixer {
    entries: [(u8, u32); 8],
    len: usize,
}

impl KindMixer {
    #[inline]
    fn new() -> Self {
        Self {
            entries: [(0, 0); 8],
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, kind: u8, amount: u32) {
        if kind == 0 || amount == 0 {
            return;
        }
        for i in 0..self.len {
            if self.entries[i].0 == kind {
                self.entries[i].1 = self.entries[i].1.saturating_add(amount);
                return;
            }
        }
        debug_assert!(self.len < self.entries.len());
        self.entries[self.len] = (kind, amount);
        self.len += 1;
    }

    /// Returns `(winner_kind, total_amount, optional_runner_up_kind)`.
    #[inline]
    fn finish(self) -> (u8, u32, Option<u8>) {
        if self.len == 0 {
            return (0, 0, None);
        }
        if self.len == 1 {
            return (
                self.entries[0].0,
                self.entries[0].1.min(MAX_AMOUNT),
                None,
            );
        }
        let mut total = 0u32;
        let mut best_k = 0u8;
        let mut best_a = 0u32;
        for i in 0..self.len {
            let (k, a) = self.entries[i];
            total = total.saturating_add(a);
            if a > best_a || (a == best_a && k < best_k) {
                best_k = k;
                best_a = a;
            }
        }
        // Pick the largest non-winning kind (tie -> lowest id) for the mix notice.
        let mut other_k = 0u8;
        let mut other_a = 0u32;
        for i in 0..self.len {
            let (k, a) = self.entries[i];
            if k == best_k {
                continue;
            }
            if a > other_a || (a == other_a && k < other_k) {
                other_k = k;
                other_a = a;
            }
        }
        (best_k, total.min(MAX_AMOUNT), (other_k != 0).then_some(other_k))
    }
}

/// Run one deterministic step using the caller-provided parallel-for runner.
/// `par_for(len, body)` invokes `body(range)` across 1..N worker threads.
pub(crate) fn step_with<P>(
    liquids: &mut Liquids,
    lookup: &(dyn StaticLookup + Sync),
    par_for: P,
) -> StepReport
where
    P: Fn(usize, &(dyn Fn(Range<usize>) + Sync)),
{
    if !liquids.config.enabled {
        return StepReport::default();
    }

    // Ensure every source and sink tile is in the active set so persistent
    // sources/sinks never go stale.
    for level in liquids.levels.values_mut() {
        let mut wake = Vec::new();
        for &(x, y) in level.sources.keys() {
            wake.push((x, y));
        }
        for &(x, y) in level.sinks.keys() {
            let (_, amt, _) = level.get_cell(x, y);
            if amt > 0 {
                wake.push((x, y));
            }
        }
        for (x, y) in wake {
            level.mark_active(x, y);
        }
    }

    // Collect canonical sorted list of active chunks.
    let active_list: Vec<(u16, ChunkCoord, Mask)> = liquids
        .levels
        .iter()
        .flat_map(|(&z, l)| {
            l.active
                .iter()
                .filter(|(_, m)| !m.is_empty())
                .map(move |(&cc, &m)| (z, cc, m))
        })
        .collect();

    if active_list.is_empty() {
        liquids.total_steps += 1;
        return StepReport::default();
    }

    let active_cells: usize = active_list.iter().map(|(_, _, m)| m.count()).sum();

    // ---------------- Phase 1: Compute outgoing flows per active chunk ----------------
    let phase1_slots: Vec<OnceLock<ActiveChunkFlows>> =
        (0..active_list.len()).map(|_| OnceLock::new()).collect();
    {
        let frozen: &Liquids = &*liquids;
        par_for(active_list.len(), &|range| {
            for i in range {
                let (z, cc, mask) = active_list[i];
                let mut flows = Box::new([CellFlows::default(); CHUNK_CELLS]);
                let mut spills_n = false;
                let mut spills_s = false;
                let mut spills_e = false;
                let mut spills_w = false;
                let mut spills_down = false;
                if let Some(view) = ChunkView::new(frozen, lookup, z, cc) {
                    for idx in mask.indices() {
                        let cf = compute_cell_flows(&view, idx);
                        let lx = idx % usize::from(CHUNK_SIDE);
                        let ly = idx / usize::from(CHUNK_SIDE);
                        if ly == usize::from(CHUNK_SIDE) - 1 && cf.out[0] > 0 {
                            spills_n = true;
                        }
                        if ly == 0 && cf.out[1] > 0 {
                            spills_s = true;
                        }
                        if lx == usize::from(CHUNK_SIDE) - 1 && cf.out[2] > 0 {
                            spills_e = true;
                        }
                        if lx == 0 && cf.out[3] > 0 {
                            spills_w = true;
                        }
                        if cf.fall_down > 0 {
                            spills_down = true;
                        }
                        flows[idx] = cf;
                    }
                }
                let _ = phase1_slots[i].set(ActiveChunkFlows {
                    key: (z, cc),
                    mask,
                    flows,
                    spills_n,
                    spills_s,
                    spills_e,
                    spills_w,
                    spills_down,
                });
            }
        });
    }

    let flow_chunks: Vec<ActiveChunkFlows> = phase1_slots
        .into_iter()
        .map(|s| s.into_inner().unwrap())
        .collect();
    let flow_index: BTreeMap<(u16, ChunkCoord), usize> = flow_chunks
        .iter()
        .enumerate()
        .map(|(i, fc)| (fc.key, i))
        .collect();

    // Determine exact sorted set of destination chunks affected in Phase 2.
    let (w, h, d) = liquids.dimensions;
    let max_cx = w.saturating_sub(1) / CHUNK_SIDE;
    let max_cy = h.saturating_sub(1) / CHUNK_SIDE;
    let mut affected_set: BTreeSet<(u16, ChunkCoord)> = BTreeSet::new();
    for fc in &flow_chunks {
        let (z, (cx, cy)) = fc.key;
        affected_set.insert((z, (cx, cy)));
        if fc.spills_n && cy < max_cy {
            affected_set.insert((z, (cx, cy + 1)));
        }
        if fc.spills_s && cy > 0 {
            affected_set.insert((z, (cx, cy - 1)));
        }
        if fc.spills_e && cx < max_cx {
            affected_set.insert((z, (cx + 1, cy)));
        }
        if fc.spills_w && cx > 0 {
            affected_set.insert((z, (cx - 1, cy)));
        }
        if fc.spills_down
            && let Some(below_z) = liquids
                .levels
                .get(&z)
                .map(|l| l.stack.below)
                .filter(|&bz| bz >= 1 && bz <= d && bz != z)
        {
            affected_set.insert((below_z, (cx, cy)));
        }
    }
    let affected: Vec<(u16, ChunkCoord)> = affected_set.into_iter().collect();

    // ---------------- Phase 2: Apply incoming flows per affected chunk ----------------
    let phase2_slots: Vec<OnceLock<ChunkUpdate>> =
        (0..affected.len()).map(|_| OnceLock::new()).collect();
    {
        let frozen: &Liquids = &*liquids;
        let flow_chunks_ref = &flow_chunks;
        let flow_index_ref = &flow_index;
        let mix_events = frozen.config.mix_events;

        par_for(affected.len(), &|range| {
            let get_flows = |z: u16, cc: ChunkCoord| -> Option<&ActiveChunkFlows> {
                flow_index_ref.get(&(z, cc)).map(|&i| &flow_chunks_ref[i])
            };

            for i in range {
                let (z, cc) = affected[i];
                let (cx, cy) = cc;
                let level = frozen.levels.get(&z);
                let above_z = level.map_or(0, |l| l.stack.above);
                let below_z = level.map_or(0, |l| l.stack.below);

                let own_flows = get_flows(z, cc);
                let above_flows = (above_z >= 1 && above_z <= d && above_z != z)
                    .then(|| get_flows(above_z, cc))
                    .flatten();
                let n_flows = (cy < max_cy).then(|| get_flows(z, (cx, cy + 1))).flatten();
                let s_flows = (cy > 0).then(|| get_flows(z, (cx, cy - 1))).flatten();
                let e_flows = (cx < max_cx).then(|| get_flows(z, (cx + 1, cy))).flatten();
                let w_flows = (cx > 0).then(|| get_flows(z, (cx - 1, cy))).flatten();

                let mut next_chunk = level
                    .and_then(|l| l.chunks.get(&cc))
                    .cloned()
                    .unwrap_or_default();
                let own_stat = level.and_then(|l| l.statics.get(&cc));
                let watched_mask = level
                    .and_then(|l| l.watched.get(&cc))
                    .copied()
                    .unwrap_or(Mask::EMPTY);

                let mut changed_mask = Mask::EMPTY;
                let mut band_notices = Vec::new();
                let mut mix_notices = Vec::new();
                let mut visual_dirty = Vec::new();

                for idx in 0..CHUNK_CELLS {
                    let (x, y) = cell_xy(cc, idx);
                    if x > w || y > h {
                        continue;
                    }
                    let lx = idx % usize::from(CHUNK_SIDE);
                    let ly = idx / usize::from(CHUNK_SIDE);

                    let own_cf = own_flows.and_then(|f| f.mask.get(idx).then_some(f.flows[idx]));

                    // Gather incoming packets in canonical order:
                    // [Above(fall), North(out_s), South(out_n), East(out_w), West(out_e)]
                    let in_above = above_flows
                        .filter(|f| f.mask.get(idx))
                        .map(|f| (f.flows[idx].kind, f.flows[idx].fall_down))
                        .unwrap_or((0, 0));

                    let in_north = if ly + 1 < usize::from(CHUNK_SIDE) {
                        let nidx = idx + usize::from(CHUNK_SIDE);
                        own_flows
                            .filter(|f| f.mask.get(nidx))
                            .map(|f| (f.flows[nidx].kind, f.flows[nidx].out[1]))
                            .unwrap_or((0, 0))
                    } else {
                        let nidx = lx; // ly = 0 in (cx, cy+1)
                        n_flows
                            .filter(|f| f.mask.get(nidx))
                            .map(|f| (f.flows[nidx].kind, f.flows[nidx].out[1]))
                            .unwrap_or((0, 0))
                    };

                    let in_south = if ly > 0 {
                        let sidx = idx - usize::from(CHUNK_SIDE);
                        own_flows
                            .filter(|f| f.mask.get(sidx))
                            .map(|f| (f.flows[sidx].kind, f.flows[sidx].out[0]))
                            .unwrap_or((0, 0))
                    } else {
                        let sidx = (usize::from(CHUNK_SIDE) - 1) * usize::from(CHUNK_SIDE) + lx;
                        s_flows
                            .filter(|f| f.mask.get(sidx))
                            .map(|f| (f.flows[sidx].kind, f.flows[sidx].out[0]))
                            .unwrap_or((0, 0))
                    };

                    let in_east = if lx + 1 < usize::from(CHUNK_SIDE) {
                        let eidx = idx + 1;
                        own_flows
                            .filter(|f| f.mask.get(eidx))
                            .map(|f| (f.flows[eidx].kind, f.flows[eidx].out[3]))
                            .unwrap_or((0, 0))
                    } else {
                        let eidx = ly * usize::from(CHUNK_SIDE); // lx = 0 in (cx+1, cy)
                        e_flows
                            .filter(|f| f.mask.get(eidx))
                            .map(|f| (f.flows[eidx].kind, f.flows[eidx].out[3]))
                            .unwrap_or((0, 0))
                    };

                    let in_west = if lx > 0 {
                        let widx = idx - 1;
                        own_flows
                            .filter(|f| f.mask.get(widx))
                            .map(|f| (f.flows[widx].kind, f.flows[widx].out[2]))
                            .unwrap_or((0, 0))
                    } else {
                        let widx = ly * usize::from(CHUNK_SIDE) + (usize::from(CHUNK_SIDE) - 1);
                        w_flows
                            .filter(|f| f.mask.get(widx))
                            .map(|f| (f.flows[widx].kind, f.flows[widx].out[2]))
                            .unwrap_or((0, 0))
                    };

                    let has_incoming = in_above.1 > 0
                        || in_north.1 > 0
                        || in_south.1 > 0
                        || in_east.1 > 0
                        || in_west.1 > 0;
                    let has_local = own_cf.is_some_and(|c| {
                        c.total_out() > 0 || c.sea_in > 0 || c.source_in > 0 || c.entombed_clear
                    });
                    if !has_incoming && !has_local {
                        continue;
                    }

                    // Sea tiles absorb any incoming flow as an infinite sink without storing liquid.
                    let (cf, ce) = lookup.class_props(x, y, z);
                    let (flags_here, _, _) = match own_stat {
                        Some(sc) => sc.resolve(idx, cf, ce),
                        None => (cf, ce, 0),
                    };
                    if (flags_here & TILE_SEA) != 0 {
                        continue;
                    }

                    // Any non-sea cell that experienced flow (including steady-state
                    // pass-through where inflow == outflow) keeps its neighborhood awake
                    // until flow actually ceases.
                    changed_mask.set(idx, true);

                    let old_kind = next_chunk.kind[idx];
                    let old_amt = next_chunk.amount[idx];
                    let old_band = next_chunk.band[idx];

                    let rem = match own_cf {
                        Some(c) if c.entombed_clear => 0,
                        Some(c) => old_amt.saturating_sub(c.total_out()),
                        None => old_amt,
                    };

                    let mut mixer = KindMixer::new();
                    mixer.push(old_kind, rem);
                    mixer.push(in_above.0, in_above.1);
                    mixer.push(in_north.0, in_north.1);
                    mixer.push(in_south.0, in_south.1);
                    mixer.push(in_east.0, in_east.1);
                    mixer.push(in_west.0, in_west.1);
                    if let Some(c) = own_cf {
                        mixer.push(c.sea_in_kind, c.sea_in);
                        mixer.push(c.source_in_kind, c.source_in);
                    }
                    let (new_kind, new_amt, mixed_other) = mixer.finish();

                    if (new_kind, new_amt) == (old_kind, old_amt) {
                        continue;
                    }

                    let new_band = if new_amt > 0 {
                        frozen.kind(new_kind).map_or(0, |k| k.band_of(new_amt))
                    } else {
                        0
                    };
                    next_chunk.set_cell(idx, new_kind, new_amt, new_band);

                    if mix_events && let Some(other) = mixed_other {
                        mix_notices.push(MixNotice {
                            x,
                            y,
                            z,
                            winner: new_kind,
                            other,
                            total: new_amt,
                        });
                    }
                    if (old_kind, old_band) != (new_kind, new_band) {
                        if (flags_here & TILE_NO_OVERLAY) == 0 {
                            visual_dirty.push((x, y, z));
                        }
                        if watched_mask.get(idx) || lookup.has_watched_occupant(x, y, z) {
                            band_notices.push(BandNotice {
                                x,
                                y,
                                z,
                                old_kind,
                                old_band,
                                new_kind,
                                new_band,
                                amount: new_amt,
                            });
                        }
                    }
                }

                // Changed cells stay active and wake their 6 neighbors.
                let (dilated, spill_n, spill_s, spill_e, spill_w) = changed_mask.dilate4();
                let mut next_active_here = changed_mask;
                next_active_here.union(dilated);
                let next_active_down = if below_z >= 1 && below_z <= d && below_z != z {
                    changed_mask
                } else {
                    Mask::EMPTY
                };
                let next_active_up = if above_z >= 1 && above_z <= d && above_z != z {
                    changed_mask
                } else {
                    Mask::EMPTY
                };

                let _ = phase2_slots[i].set(ChunkUpdate {
                    key: (z, cc),
                    chunk: (next_chunk.non_empty > 0).then_some(next_chunk),
                    next_active_here,
                    next_active_n: spill_n,
                    next_active_s: spill_s,
                    next_active_e: spill_e,
                    next_active_w: spill_w,
                    next_active_down,
                    next_active_up,
                    band_notices,
                    mix_notices,
                    visual_dirty,
                });
            }
        });
    }

    // ---------------- Merge: commit updated chunks and next-step active set ----------------
    for level in liquids.levels.values_mut() {
        level.active.clear();
    }

    let mut report = StepReport {
        active_cells,
        ..Default::default()
    };

    for slot in phase2_slots {
        let upd = slot.into_inner().unwrap();
        let (z, (cx, cy)) = upd.key;
        let (below_z, above_z) = liquids
            .levels
            .get(&z)
            .map(|l| (l.stack.below, l.stack.above))
            .unwrap_or((0, 0));

        {
            let level = liquids.levels.entry(z).or_default();
            match upd.chunk {
                Some(c) => {
                    level.chunks.insert((cx, cy), c);
                }
                None => {
                    level.chunks.remove(&(cx, cy));
                }
            }
            if !upd.next_active_here.is_empty() {
                level.active.entry((cx, cy)).or_default().union(upd.next_active_here);
            }
            if !upd.next_active_n.is_empty() && cy < max_cy {
                level.active.entry((cx, cy + 1)).or_default().union(upd.next_active_n);
            }
            if !upd.next_active_s.is_empty() && cy > 0 {
                level.active.entry((cx, cy - 1)).or_default().union(upd.next_active_s);
            }
            if !upd.next_active_e.is_empty() && cx < max_cx {
                level.active.entry((cx + 1, cy)).or_default().union(upd.next_active_e);
            }
            if !upd.next_active_w.is_empty() && cx > 0 {
                level.active.entry((cx - 1, cy)).or_default().union(upd.next_active_w);
            }
        }
        if !upd.next_active_down.is_empty() && below_z >= 1 && below_z <= d && below_z != z {
            liquids
                .levels
                .entry(below_z)
                .or_default()
                .active
                .entry((cx, cy))
                .or_default()
                .union(upd.next_active_down);
        }
        if !upd.next_active_up.is_empty() && above_z >= 1 && above_z <= d && above_z != z {
            liquids
                .levels
                .entry(above_z)
                .or_default()
                .active
                .entry((cx, cy))
                .or_default()
                .union(upd.next_active_up);
        }

        report.band_notices.extend(upd.band_notices);
        report.mix_notices.extend(upd.mix_notices);
        report.visual_dirty.extend(upd.visual_dirty);
    }

    liquids.total_steps += 1;
    report
}

/// Serial helper for single-threaded tests and small runs.
#[cfg(test)]
pub(crate) fn step_serial(liquids: &mut Liquids, lookup: &(dyn StaticLookup + Sync)) -> StepReport {
    step_with(liquids, lookup, |len, body| {
        if len > 0 {
            body(0..len);
        }
    })
}
