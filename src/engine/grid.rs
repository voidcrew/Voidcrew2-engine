//! Deterministic 2D grid arithmetic helpers for `/datum/worldgen_v2` planners.
//! Reproduces the game-code `f32` math, LCG RNG, majority mask smoothing,
//! Manhattan distance fields, and 4-connected flood fills bit-for-bit, either
//! synchronously (`rd_grid_run`) or off the game thread on `JobSystem` workers
//! (`rd_grid_submit` + `rd_job_wait` + `rd_grid_take`).

use super::bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::jobs::{self, GenCx, JobOutput, JobSpec, NoCx};
use super::planet::bridge as planet;
use crate::runtime::Val;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

const MAX_GRID_SIDE: usize = 4096;
const MAX_GRID_CELLS: usize = 4_000_000;
const MAX_NOISE_LATTICE: usize = 16_000_000;
const MAX_SMOOTH_PASSES: usize = 256;
const MAX_PIPELINE_STEPS: usize = 64;

/// 24-bit IEEE-754 float-safe deterministic LCG matching `/datum/wg2_rng`.
struct Wg2Rng {
    state: f32,
}

impl Wg2Rng {
    fn new(seed: f32) -> Self {
        // DM: state = (abs(round(seed)) % 32767) + 1
        // DM 1-arg round(x) is floor(x); % truncates operands to i64 first.
        let r = seed.floor().abs();
        let m = ((r as i64) % 32767) as f32;
        Self { state: m + 1.0 }
    }

    #[inline]
    fn next_float(&mut self) -> f32 {
        // DM: state = (state * 485 + 6921) % 32768; return state / 32768
        let s = self.state * 485.0 + 6921.0;
        self.state = ((s as i64) % 32768) as f32;
        self.state / 32768.0
    }
}

#[derive(Clone, Debug, PartialEq)]
enum GridData {
    /// Dense IEEE-754 `f32` values (`smooth_noise`, `warped_fbm`).
    Floats(Vec<f32>),
    /// Dense integer step distances (`distance_field`).
    Ints(Vec<i32>),
    /// Exact mask for `{null, +0.0, 1.0}`: 0 = null, 1 = 0.0, 2 = 1.0.
    TriMask(Vec<u8>),
    /// Exact mask when inputs contain numeric values outside `{+0.0, 1.0}`.
    GeneralMask(Vec<Option<f32>>),
    /// Reachability mask: 0 = null, 1 = 1.0 (`TRUE`).
    ReachMask(Vec<u8>),
    /// 1-based flat cell index list (`weighted_path`).
    Indices(Vec<u32>),
    /// Named map of sub-grids (`priority_flood`).
    Named(Vec<(String, GridData)>),
}

impl GridData {
    fn to_bool_bits(&self) -> Vec<u8> {
        match self {
            GridData::Floats(v) => v.iter().map(|&x| u8::from(!(x == 0.0))).collect(),
            GridData::Ints(v) => v.iter().map(|&x| u8::from(x != 0)).collect(),
            GridData::TriMask(v) => v.iter().map(|&b| u8::from(b == 2)).collect(),
            GridData::GeneralMask(v) => v
                .iter()
                .map(|o| u8::from(o.is_some_and(|x| !(x == 0.0))))
                .collect(),
            GridData::ReachMask(v) => v.clone(),
            GridData::Indices(v) => v.iter().map(|&n| u8::from(n != 0)).collect(),
            GridData::Named(_) => Vec::new(),
        }
    }

    fn to_costs(&self) -> Vec<f32> {
        match self {
            GridData::Floats(v) => v.iter().map(|&x| if x > 0.0 { x } else { 0.0 }).collect(),
            GridData::Ints(v) => v.iter().map(|&x| if x > 0 { x as f32 } else { 0.0 }).collect(),
            GridData::TriMask(v) => v.iter().map(|&b| if b == 2 { 1.0 } else { 0.0 }).collect(),
            GridData::GeneralMask(v) => v
                .iter()
                .map(|o| match o {
                    Some(x) if *x > 0.0 => *x,
                    _ => 0.0,
                })
                .collect(),
            GridData::ReachMask(v) => v.iter().map(|&b| if b != 0 { 1.0 } else { 0.0 }).collect(),
            GridData::Indices(v) => v.iter().map(|&n| if n != 0 { n as f32 } else { 0.0 }).collect(),
            GridData::Named(_) => Vec::new(),
        }
    }

    fn to_floats(&self) -> Vec<f32> {
        match self {
            GridData::Floats(v) => v.clone(),
            GridData::Ints(v) => v.iter().map(|&x| x as f32).collect(),
            GridData::TriMask(v) => v.iter().map(|&b| if b == 2 { 1.0 } else { 0.0 }).collect(),
            GridData::GeneralMask(v) => v.iter().map(|o| o.unwrap_or(0.0)).collect(),
            GridData::ReachMask(v) => v.iter().map(|&b| if b != 0 { 1.0 } else { 0.0 }).collect(),
            GridData::Indices(v) => v.iter().map(|&n| n as f32).collect(),
            GridData::Named(_) => Vec::new(),
        }
    }

    fn hash_bytes(&self, h: &mut impl Hasher) {
        match self {
            GridData::Floats(v) => {
                0u8.hash(h);
                v.len().hash(h);
                for &x in v {
                    x.to_bits().hash(h);
                }
            }
            GridData::Ints(v) => {
                1u8.hash(h);
                v.hash(h);
            }
            GridData::TriMask(v) => {
                2u8.hash(h);
                v.hash(h);
            }
            GridData::GeneralMask(v) => {
                3u8.hash(h);
                v.len().hash(h);
                for o in v {
                    o.map(f32::to_bits).hash(h);
                }
            }
            GridData::ReachMask(v) => {
                4u8.hash(h);
                v.hash(h);
            }
            GridData::Indices(v) => {
                5u8.hash(h);
                v.hash(h);
            }
            GridData::Named(entries) => {
                6u8.hash(h);
                entries.len().hash(h);
                for (name, data) in entries {
                    name.hash(h);
                    data.hash_bytes(h);
                }
            }
        }
    }

    fn into_dm_list(self, cx: &BridgeCx) -> Val {
        if let GridData::Named(entries) = self {
            let pairs: Vec<(String, Val)> = entries
                .into_iter()
                .map(|(name, grid)| (name, grid.into_dm_list(cx)))
                .collect();
            let list = api::make_list(cx, &[]);
            let lists = cx.frame.lists();
            for (key, val) in pairs {
                lists.set(list.data, api::make_text(cx, &key), val);
            }
            return list;
        }
        let vals: Vec<Val> = match self {
            GridData::Floats(v) => v.into_iter().map(Val::num).collect(),
            GridData::Ints(v) => v.into_iter().map(|n| Val::num(n as f32)).collect(),
            GridData::TriMask(v) => v
                .into_iter()
                .map(|b| match b {
                    0 => Val::null(),
                    1 => Val::num(0.0),
                    _ => Val::num(1.0),
                })
                .collect(),
            GridData::GeneralMask(v) => v
                .into_iter()
                .map(|o| match o {
                    None => Val::null(),
                    Some(x) => Val::num(x),
                })
                .collect(),
            GridData::ReachMask(v) => v
                .into_iter()
                .map(|b| if b != 0 { Val::num(1.0) } else { Val::null() })
                .collect(),
            GridData::Indices(v) => v.into_iter().map(|n| Val::num(n as f32)).collect(),
            GridData::Named(_) => unreachable!(),
        };
        Val {
            tag: 0x28,
            data: cx.frame.lists().create(vals, false),
        }
    }
}

enum GridOutput {
    Single { grid: GridData, hash: u64 },
    Pipeline { grids: Vec<(String, GridData)>, hash: u64 },
}

impl GridOutput {
    fn hash(&self) -> u64 {
        match self {
            GridOutput::Single { hash, .. } | GridOutput::Pipeline { hash, .. } => *hash,
        }
    }

    fn into_dm_val(self, cx: &BridgeCx) -> Val {
        match self {
            GridOutput::Single { grid, .. } => grid.into_dm_list(cx),
            GridOutput::Pipeline { grids, .. } => {
                let pairs: Vec<(String, Val)> = grids
                    .into_iter()
                    .map(|(name, grid)| (name, grid.into_dm_list(cx)))
                    .collect();
                let list = api::make_list(cx, &[]);
                let lists = cx.frame.lists();
                for (key, val) in pairs {
                    lists.set(list.data, api::make_text(cx, &key), val);
                }
                list
            }
        }
    }
}

enum MaskSource {
    Inline(GridData),
    Ref(String),
}

enum BitsSource {
    Inline(Vec<u8>),
    Ref(String),
}

enum CostsSource {
    Inline(Vec<f32>),
    Ref(String),
}

enum FloatsSource {
    Inline(Vec<f32>),
    Ref(String),
}

enum SeedSource {
    Indices(Vec<u32>),
    Mask { source: BitsSource, target: u8 },
}

enum GridOp {
    SmoothNoise {
        size: usize,
        period: f32,
        seed: f32,
    },
    WarpedFbm {
        size: usize,
        seed: f32,
        scale: f32,
        warp_amp: f32,
    },
    SmoothMask {
        size: usize,
        mask: MaskSource,
        passes: usize,
    },
    DistanceField {
        size: usize,
        mask: BitsSource,
        from_truthy: bool,
    },
    FloodReach {
        size: usize,
        walkable: BitsSource,
        seeds: SeedSource,
    },
    WeightedPath {
        size: usize,
        costs: CostsSource,
        src: usize,
        dst: usize,
        min_x: usize,
        max_x: usize,
        min_y: usize,
        max_y: usize,
    },
    OctaveFbm {
        size: usize,
        seed: f32,
        period: f32,
        octaves: usize,
        warp: f32,
        warp_period: f32,
    },
    PriorityFlood {
        size: usize,
        ground: FloatsSource,
        land: BitsSource,
        eps: f32,
    },
}

struct PipelineStep {
    name: String,
    op: GridOp,
}

enum GridRequest {
    Single(GridOp),
    Pipeline {
        inputs: HashMap<String, GridData>,
        steps: Vec<PipelineStep>,
        outputs: Vec<String>,
    },
}

impl GridOp {
    fn deps(&self) -> Vec<&str> {
        let mut out = Vec::new();
        match self {
            GridOp::SmoothNoise { .. }
            | GridOp::WarpedFbm { .. }
            | GridOp::OctaveFbm { .. } => {}
            GridOp::SmoothMask { mask: MaskSource::Ref(name), .. } => out.push(name.as_str()),
            GridOp::SmoothMask { .. } => {}
            GridOp::DistanceField { mask: BitsSource::Ref(name), .. } => out.push(name.as_str()),
            GridOp::DistanceField { .. } => {}
            GridOp::FloodReach { walkable, seeds, .. } => {
                if let BitsSource::Ref(name) = walkable {
                    out.push(name.as_str());
                }
                if let SeedSource::Mask {
                    source: BitsSource::Ref(name),
                    ..
                } = seeds
                {
                    out.push(name.as_str());
                }
            }
            GridOp::WeightedPath {
                costs: CostsSource::Ref(name),
                ..
            } => out.push(name.as_str()),
            GridOp::WeightedPath { .. } => {}
            GridOp::PriorityFlood { ground, land, .. } => {
                if let FloatsSource::Ref(name) = ground {
                    out.push(name.as_str());
                }
                if let BitsSource::Ref(name) = land {
                    out.push(name.as_str());
                }
            }
        }
        out
    }

    fn hash_into(&self, h: &mut impl Hasher) {
        match self {
            GridOp::SmoothNoise { size, period, seed } => {
                0u8.hash(h);
                size.hash(h);
                period.to_bits().hash(h);
                seed.to_bits().hash(h);
            }
            GridOp::WarpedFbm {
                size,
                seed,
                scale,
                warp_amp,
            } => {
                1u8.hash(h);
                size.hash(h);
                seed.to_bits().hash(h);
                scale.to_bits().hash(h);
                warp_amp.to_bits().hash(h);
            }
            GridOp::SmoothMask { size, mask, passes } => {
                2u8.hash(h);
                size.hash(h);
                passes.hash(h);
                match mask {
                    MaskSource::Inline(g) => g.hash_bytes(h),
                    MaskSource::Ref(name) => name.hash(h),
                }
            }
            GridOp::DistanceField {
                size,
                mask,
                from_truthy,
            } => {
                3u8.hash(h);
                size.hash(h);
                from_truthy.hash(h);
                match mask {
                    BitsSource::Inline(v) => v.hash(h),
                    BitsSource::Ref(name) => name.hash(h),
                }
            }
            GridOp::FloodReach {
                size,
                walkable,
                seeds,
            } => {
                4u8.hash(h);
                size.hash(h);
                match walkable {
                    BitsSource::Inline(v) => v.hash(h),
                    BitsSource::Ref(name) => name.hash(h),
                }
                match seeds {
                    SeedSource::Indices(idx) => {
                        0u8.hash(h);
                        idx.hash(h);
                    }
                    SeedSource::Mask { source, target } => {
                        1u8.hash(h);
                        target.hash(h);
                        match source {
                            BitsSource::Inline(v) => v.hash(h),
                            BitsSource::Ref(name) => name.hash(h),
                        }
                    }
                }
            }
            GridOp::WeightedPath {
                size,
                costs,
                src,
                dst,
                min_x,
                max_x,
                min_y,
                max_y,
            } => {
                5u8.hash(h);
                size.hash(h);
                src.hash(h);
                dst.hash(h);
                min_x.hash(h);
                max_x.hash(h);
                min_y.hash(h);
                max_y.hash(h);
                match costs {
                    CostsSource::Inline(v) => {
                        v.len().hash(h);
                        for &c in v {
                            c.to_bits().hash(h);
                        }
                    }
                    CostsSource::Ref(name) => name.hash(h),
                }
            }
            GridOp::OctaveFbm {
                size,
                seed,
                period,
                octaves,
                warp,
                warp_period,
            } => {
                6u8.hash(h);
                size.hash(h);
                seed.to_bits().hash(h);
                period.to_bits().hash(h);
                octaves.hash(h);
                warp.to_bits().hash(h);
                warp_period.to_bits().hash(h);
            }
            GridOp::PriorityFlood {
                size,
                ground,
                land,
                eps,
            } => {
                7u8.hash(h);
                size.hash(h);
                eps.to_bits().hash(h);
                match ground {
                    FloatsSource::Inline(v) => {
                        v.len().hash(h);
                        for &x in v {
                            x.to_bits().hash(h);
                        }
                    }
                    FloatsSource::Ref(name) => name.hash(h),
                }
                match land {
                    BitsSource::Inline(v) => v.hash(h),
                    BitsSource::Ref(name) => name.hash(h),
                }
            }
        }
    }
}

fn finite_num(v: Val, name: &str) -> Result<f32, String> {
    if v.tag != 0x2a || !v.as_f32().is_finite() {
        return Err(format!("{name} must be a finite number"));
    }
    Ok(v.as_f32())
}

fn validate_size(v: Val) -> Result<usize, String> {
    let n = planet::uint(v, "size", 1, MAX_GRID_SIDE as u32)? as usize;
    let cells = n.checked_mul(n).ok_or("size overflows cell count")?;
    if cells > MAX_GRID_CELLS {
        return Err(format!("grid size {n} exceeds {MAX_GRID_CELLS} cells"));
    }
    Ok(n)
}

fn validate_period(v: Val, size: usize, name: &str) -> Result<f32, String> {
    let p = finite_num(v, name)?;
    if p <= 0.0 {
        return Err(format!("{name} must be positive"));
    }
    let g_f = (size as f32 / p).floor() + 4.0;
    if !g_f.is_finite() || g_f < 4.0 || g_f > 4096.0 {
        return Err(format!("{name} {p} produces out-of-range noise lattice"));
    }
    let g = g_f as usize;
    if g.saturating_mul(g) > MAX_NOISE_LATTICE {
        return Err(format!("{name} {p} exceeds noise lattice limit"));
    }
    Ok(p)
}

fn with_positional<R>(
    cx: &BridgeCx,
    v: Val,
    what: &str,
    read: impl FnOnce(&[Val]) -> Result<R, String>,
) -> Result<R, String> {
    let lists = cx.frame.lists();
    if v.tag != 0x28 || !lists.is_live(v.data) || lists.is_alist(v.data) || lists.has_associations(v.data) {
        return Err(format!("{what} must be a positional list"));
    }
    lists.with_positions(v.data, read)
}

fn decode_mask_exact(cx: &BridgeCx, v: Val, count: usize, what: &str) -> Result<GridData, String> {
    with_positional(cx, v, what, |items| {
        if items.len() != count {
            return Err(format!("{what}: expected {count} entries, got {}", items.len()));
        }
        let one_bits = 1.0_f32.to_bits();
        let mut tri = Vec::with_capacity(count);
        for (i, item) in items.iter().enumerate() {
            match item.tag {
                0x00 => tri.push(0),
                0x2a if item.data == 0 => tri.push(1),
                0x2a if item.data == one_bits => tri.push(2),
                0x2a => {
                    // Preserve exact f32 bits (including -0.0 or non-0/1 numbers).
                    let mut general = Vec::with_capacity(count);
                    for &prev in &tri {
                        general.push(match prev {
                            0 => None,
                            1 => Some(0.0_f32),
                            _ => Some(1.0_f32),
                        });
                    }
                    for rest in &items[i..] {
                        match rest.tag {
                            0x00 => general.push(None),
                            0x2a => general.push(Some(rest.as_f32())),
                            _ => return Err(format!("{what}: elements must be numbers or null")),
                        }
                    }
                    return Ok(GridData::GeneralMask(general));
                }
                _ => return Err(format!("{what}: elements must be numbers or null")),
            }
        }
        Ok(GridData::TriMask(tri))
    })
}

fn decode_bool_bits(cx: &BridgeCx, v: Val, count: usize, what: &str) -> Result<Vec<u8>, String> {
    with_positional(cx, v, what, |items| {
        if items.len() != count {
            return Err(format!("{what}: expected {count} entries, got {}", items.len()));
        }
        Ok(items.iter().map(|item| u8::from(cx.vm.truthy(item))).collect())
    })
}

fn decode_seed_indices(cx: &BridgeCx, v: Val, count: usize, what: &str) -> Result<Vec<u32>, String> {
    with_positional(cx, v, what, |items| {
        let mut out = Vec::with_capacity(items.len());
        for (i, &item) in items.iter().enumerate() {
            let idx = planet::uint(item, what, 1, count as u32)
                .map_err(|e| format!("{what}[{}]: {e}", i + 1))?;
            out.push(idx - 1);
        }
        Ok(out)
    })
}

fn decode_costs(cx: &BridgeCx, v: Val, count: usize, what: &str) -> Result<Vec<f32>, String> {
    with_positional(cx, v, what, |items| {
        if items.len() != count {
            return Err(format!("{what}: expected {count} entries, got {}", items.len()));
        }
        let mut out = Vec::with_capacity(count);
        for &item in items {
            match item.tag {
                0x00 => out.push(0.0_f32),
                0x2a => {
                    let f = item.as_f32();
                    if !f.is_finite() {
                        return Err(format!("{what}: entries must be finite numbers or null"));
                    }
                    out.push(if f > 0.0_f32 { f } else { 0.0_f32 });
                }
                _ => return Err(format!("{what}: entries must be numbers or null")),
            }
        }
        Ok(out)
    })
}

fn decode_floats(cx: &BridgeCx, v: Val, count: usize, what: &str) -> Result<Vec<f32>, String> {
    with_positional(cx, v, what, |items| {
        if items.len() != count {
            return Err(format!("{what}: expected {count} entries, got {}", items.len()));
        }
        let mut out = Vec::with_capacity(count);
        for &item in items {
            match item.tag {
                0x00 => out.push(0.0_f32),
                0x2a => {
                    let f = item.as_f32();
                    if !f.is_finite() {
                        return Err(format!("{what}: entries must be finite numbers or null"));
                    }
                    out.push(f);
                }
                _ => return Err(format!("{what}: entries must be numbers or null")),
            }
        }
        Ok(out)
    })
}

fn decode_op(
    cx: &BridgeCx,
    fields: &mut HashMap<String, Val>,
    size: usize,
    allow_refs: bool,
    available_refs: &HashSet<String>,
) -> Result<GridOp, String> {
    let op_val = fields.remove("op").ok_or("missing key 'op'")?;
    let op_name = api::arg_text(cx, &[op_val], 0).map_err(|_| "op must be text")?;
    let count = size * size;
    let check_ref = |name: String, what: &str| -> Result<String, String> {
        if !allow_refs {
            return Err(format!("{what} must be a list"));
        }
        if !available_refs.contains(&name) {
            return Err(format!("{what} references unknown grid '{name}'"));
        }
        Ok(name)
    };
    let op = match op_name.as_str() {
        "smooth_noise" => {
            let period_val = fields.remove("period").ok_or("missing key 'period'")?;
            let seed_val = fields.remove("seed").ok_or("missing key 'seed'")?;
            let period = validate_period(period_val, size, "period")?;
            let seed = finite_num(seed_val, "seed")?;
            GridOp::SmoothNoise { size, period, seed }
        }
        "warped_fbm" => {
            let seed_val = fields.remove("seed").ok_or("missing key 'seed'")?;
            let seed = finite_num(seed_val, "seed")?;
            let scale = match fields.remove("scale") {
                None | Some(Val { tag: 0, .. }) => 24.0_f32,
                Some(v) => validate_period(v, size, "scale")?,
            };
            // Also validate the second octave period `max(4, scale * 0.48)` and warp period 32.
            let _ = validate_period(Val::num(32.0_f32), size, "warp period")?;
            let p2 = {
                let s = scale * 0.48_f32;
                if s > 4.0_f32 { s } else { 4.0_f32 }
            };
            let _ = validate_period(Val::num(p2), size, "octave2 period")?;
            let warp_amp = match fields.remove("warp_amp") {
                None | Some(Val { tag: 0, .. }) => 8.0_f32,
                Some(v) => finite_num(v, "warp_amp")?,
            };
            GridOp::WarpedFbm {
                size,
                seed,
                scale,
                warp_amp,
            }
        }
        "smooth_mask" => {
            let mask_val = fields.remove("mask").ok_or("missing key 'mask'")?;
            let passes = match fields.remove("passes") {
                None | Some(Val { tag: 0, .. }) => 2usize,
                Some(v) => planet::uint(v, "passes", 0, MAX_SMOOTH_PASSES as u32)? as usize,
            };
            let mask = if mask_val.tag == 0x06 {
                MaskSource::Ref(check_ref(cx.vm.string_of(mask_val.data), "mask")?)
            } else {
                MaskSource::Inline(decode_mask_exact(cx, mask_val, count, "mask")?)
            };
            GridOp::SmoothMask { size, mask, passes }
        }
        "distance_field" => {
            let mask_val = fields.remove("mask").ok_or("missing key 'mask'")?;
            let from_truthy = match fields.remove("from_truthy") {
                None | Some(Val { tag: 0, .. }) => true,
                Some(v) => cx.vm.truthy(&v),
            };
            let mask = if mask_val.tag == 0x06 {
                BitsSource::Ref(check_ref(cx.vm.string_of(mask_val.data), "mask")?)
            } else {
                BitsSource::Inline(decode_bool_bits(cx, mask_val, count, "mask")?)
            };
            GridOp::DistanceField {
                size,
                mask,
                from_truthy,
            }
        }
        "flood_reach" => {
            let walk_val = fields.remove("walkable").ok_or("missing key 'walkable'")?;
            let seeds_val = fields.remove("seeds").ok_or("missing key 'seeds'")?;
            let seed_truthy = match fields.remove("seed_truthy") {
                None | Some(Val { tag: 0, .. }) => None,
                Some(v) => Some(u8::from(cx.vm.truthy(&v))),
            };
            let walkable = if walk_val.tag == 0x06 {
                BitsSource::Ref(check_ref(cx.vm.string_of(walk_val.data), "walkable")?)
            } else {
                BitsSource::Inline(decode_bool_bits(cx, walk_val, count, "walkable")?)
            };
            let seeds = match seed_truthy {
                None => SeedSource::Indices(decode_seed_indices(cx, seeds_val, count, "seeds")?),
                Some(target) => {
                    let source = if seeds_val.tag == 0x06 {
                        BitsSource::Ref(check_ref(cx.vm.string_of(seeds_val.data), "seeds")?)
                    } else {
                        BitsSource::Inline(decode_bool_bits(cx, seeds_val, count, "seeds")?)
                    };
                    SeedSource::Mask { source, target }
                }
            };
            GridOp::FloodReach {
                size,
                walkable,
                seeds,
            }
        }
        "weighted_path" => {
            let costs_val = fields.remove("costs").ok_or("missing key 'costs'")?;
            let src_val = fields.remove("src").ok_or("missing key 'src'")?;
            let dst_val = fields.remove("dst").ok_or("missing key 'dst'")?;
            let src = planet::uint(src_val, "src", 1, count as u32)? as usize - 1;
            let dst = planet::uint(dst_val, "dst", 1, count as u32)? as usize - 1;
            let opt_bound = |val: Option<Val>, name: &str, default: usize| -> Result<usize, String> {
                match val {
                    None | Some(Val { tag: 0, .. }) => Ok(default),
                    Some(v) => Ok(planet::uint(v, name, 1, size as u32)? as usize - 1),
                }
            };
            let min_x = opt_bound(fields.remove("min_x"), "min_x", 0)?;
            let max_x = opt_bound(fields.remove("max_x"), "max_x", size - 1)?;
            let min_y = opt_bound(fields.remove("min_y"), "min_y", 0)?;
            let max_y = opt_bound(fields.remove("max_y"), "max_y", size - 1)?;
            if min_x > max_x || min_y > max_y {
                return Err("weighted_path bounds must satisfy min <= max".into());
            }
            let costs = if costs_val.tag == 0x06 {
                CostsSource::Ref(check_ref(cx.vm.string_of(costs_val.data), "costs")?)
            } else {
                CostsSource::Inline(decode_costs(cx, costs_val, count, "costs")?)
            };
            GridOp::WeightedPath {
                size,
                costs,
                src,
                dst,
                min_x,
                max_x,
                min_y,
                max_y,
            }
        }
        "octave_fbm" => {
            let seed_val = fields.remove("seed").ok_or("missing key 'seed'")?;
            let period_val = fields.remove("period").ok_or("missing key 'period'")?;
            let octaves_val = fields.remove("octaves").ok_or("missing key 'octaves'")?;
            let seed = finite_num(seed_val, "seed")?;
            let period = validate_period(period_val, size, "period")?;
            let octaves = planet::uint(octaves_val, "octaves", 1, 16)? as usize;
            let warp = match fields.remove("warp") {
                None | Some(Val { tag: 0, .. }) => 0.0_f32,
                Some(v) => finite_num(v, "warp")?,
            };
            let warp_period = match fields.remove("warp_period") {
                None | Some(Val { tag: 0, .. }) => 30.0_f32,
                Some(v) => validate_period(v, size, "warp_period")?,
            };
            let mut p = period;
            for _ in 0..octaves {
                let lp = if p > 3.0_f32 { p } else { 3.0_f32 };
                let _ = validate_period(Val::num(lp), size, "octave period")?;
                p /= 2.0_f32;
            }
            if warp != 0.0_f32 {
                let _ = validate_period(Val::num(warp_period), size, "warp_period")?;
            }
            GridOp::OctaveFbm {
                size,
                seed,
                period,
                octaves,
                warp,
                warp_period,
            }
        }
        "priority_flood" => {
            let ground_val = fields.remove("ground").ok_or("missing key 'ground'")?;
            let land_val = fields.remove("land").ok_or("missing key 'land'")?;
            let eps = match fields.remove("eps") {
                None | Some(Val { tag: 0, .. }) => 0.0005_f32,
                Some(v) => finite_num(v, "eps")?,
            };
            let ground = if ground_val.tag == 0x06 {
                FloatsSource::Ref(check_ref(cx.vm.string_of(ground_val.data), "ground")?)
            } else {
                FloatsSource::Inline(decode_floats(cx, ground_val, count, "ground")?)
            };
            let land = if land_val.tag == 0x06 {
                BitsSource::Ref(check_ref(cx.vm.string_of(land_val.data), "land")?)
            } else {
                BitsSource::Inline(decode_bool_bits(cx, land_val, count, "land")?)
            };
            GridOp::PriorityFlood {
                size,
                ground,
                land,
                eps,
            }
        }
        other => return Err(format!("unknown grid op '{other}'")),
    };
    if let Some(extra) = fields.keys().next() {
        return Err(format!("unknown grid spec key '{extra}'"));
    }
    Ok(op)
}

fn decode_request(cx: &BridgeCx, arg: Val) -> Result<(GridRequest, usize, u64), String> {
    let mut fields: HashMap<String, Val> = HashMap::new();
    for (k, v) in api::assoc_items(cx, arg)? {
        if k.tag != 0x06 {
            return Err("grid spec keys must be text".into());
        }
        fields.insert(cx.vm.string_of(k.data), v);
    }
    let size_val = fields.remove("size").ok_or("missing key 'size'")?;
    let size = validate_size(size_val)?;
    let count = size * size;
    let op_val = fields.get("op").copied().ok_or("missing key 'op'")?;
    let op_name = api::arg_text(cx, &[op_val], 0).map_err(|_| "op must be text")?;

    let mut fp = DefaultHasher::new();
    size.hash(&mut fp);
    op_name.hash(&mut fp);

    if op_name == "pipeline" {
        fields.remove("op");
        let steps_val = fields.remove("steps").ok_or("missing key 'steps'")?;
        let inputs_val = fields.remove("inputs");
        let outputs_val = fields.remove("outputs");
        if let Some(extra) = fields.keys().next() {
            return Err(format!("unknown pipeline key '{extra}'"));
        }

        let mut inputs: HashMap<String, GridData> = HashMap::new();
        let mut available: HashSet<String> = HashSet::new();
        if let Some(iv) = inputs_val
            && iv.tag != 0
        {
            for (k, v) in api::assoc_items(cx, iv)? {
                if k.tag != 0x06 {
                    return Err("pipeline input names must be text".into());
                }
                let name = cx.vm.string_of(k.data);
                let data = decode_mask_exact(cx, v, count, &format!("inputs.{name}"))?;
                name.hash(&mut fp);
                data.hash_bytes(&mut fp);
                available.insert(name.clone());
                inputs.insert(name, data);
            }
        }

        let step_vals = api::list_items(cx, steps_val)?;
        if step_vals.is_empty() || step_vals.len() > MAX_PIPELINE_STEPS {
            return Err(format!(
                "pipeline steps must have 1..={MAX_PIPELINE_STEPS} entries"
            ));
        }
        let mut steps = Vec::with_capacity(step_vals.len());
        let mut produced_names = Vec::with_capacity(step_vals.len());
        for (i, step_val) in step_vals.into_iter().enumerate() {
            let mut sfields: HashMap<String, Val> = HashMap::new();
            for (k, v) in api::assoc_items(cx, step_val)? {
                if k.tag != 0x06 {
                    return Err(format!("steps[{}] keys must be text", i + 1));
                }
                sfields.insert(cx.vm.string_of(k.data), v);
            }
            let name_val = sfields
                .remove("name")
                .ok_or_else(|| format!("steps[{}]: missing key 'name'", i + 1))?;
            let name = api::arg_text(cx, &[name_val], 0)
                .map_err(|_| format!("steps[{}]: name must be text", i + 1))?;
            if name.is_empty() {
                return Err(format!("steps[{}]: name must be nonempty", i + 1));
            }
            if available.contains(&name) {
                return Err(format!("steps[{}]: duplicate grid name '{name}'", i + 1));
            }
            let op = decode_op(cx, &mut sfields, size, true, &available)
                .map_err(|e| format!("steps[{}] ('{name}'): {e}", i + 1))?;
            name.hash(&mut fp);
            op.hash_into(&mut fp);
            available.insert(name.clone());
            produced_names.push(name.clone());
            steps.push(PipelineStep { name, op });
        }

        let outputs = if let Some(ov) = outputs_val
            && ov.tag != 0
        {
            let mut names = Vec::new();
            for item in api::list_items(cx, ov)? {
                let name = api::arg_text(cx, &[item], 0)
                    .map_err(|_| "pipeline outputs must be text names")?;
                if !available.contains(&name) {
                    return Err(format!("pipeline output '{name}' was not produced"));
                }
                names.push(name);
            }
            names
        } else {
            produced_names
        };

        let bytes_hint = count
            .saturating_mul(4)
            .saturating_mul(inputs.len() + steps.len());
        Ok((
            GridRequest::Pipeline {
                inputs,
                steps,
                outputs,
            },
            bytes_hint,
            fp.finish(),
        ))
    } else {
        let empty = HashSet::new();
        let op = decode_op(cx, &mut fields, size, false, &empty)?;
        op.hash_into(&mut fp);
        let bytes_hint = count.saturating_mul(4);
        Ok((GridRequest::Single(op), bytes_hint, fp.finish()))
    }
}

// =============================================================================
// Core exact arithmetic kernels
// =============================================================================

fn compute_smooth_noise(size: usize, period: f32, seed: f32) -> Vec<f32> {
    let size_f = size as f32;
    let gw = ((size_f / period).floor() as usize) + 4;
    let gh = gw;
    let mut rng = Wg2Rng::new(seed);
    let mut grid = Vec::with_capacity(gw * gh);
    for _ in 0..(gw * gh) {
        grid.push(rng.next_float());
    }

    let mut x_lut: Vec<(usize, f32)> = Vec::with_capacity(size);
    for lx in 1..=size {
        let fx = ((lx - 1) as f32) / period;
        let ix_f = fx.floor();
        let tx = fx - ix_f;
        let sx = (tx * tx) * (3.0_f32 - 2.0_f32 * tx);
        x_lut.push((ix_f as usize, sx));
    }

    let mut out = Vec::with_capacity(size * size);
    for ly in 1..=size {
        let fy = ((ly - 1) as f32) / period;
        let iy_f = fy.floor();
        let ty = fy - iy_f;
        let sy = (ty * ty) * (3.0_f32 - 2.0_f32 * ty);
        let iy = iy_f as usize;
        let row0 = iy * gw;
        let row1 = (iy + 1) * gw;
        for &(ix, sx) in &x_lut {
            let v00 = grid[row0 + ix];
            let v10 = grid[row0 + ix + 1];
            let v01 = grid[row1 + ix];
            let v11 = grid[row1 + ix + 1];
            let top_v = v00 + (v10 - v00) * sx;
            let bot_v = v01 + (v11 - v01) * sx;
            out.push(top_v + (bot_v - top_v) * sy);
        }
    }
    out
}

fn compute_warped_fbm(
    size: usize,
    seed: f32,
    scale: f32,
    warp_amp: f32,
    cx: &dyn GenCx,
) -> Result<Vec<f32>, String> {
    let p2 = {
        let s = scale * 0.48_f32;
        if s > 4.0_f32 { s } else { 4.0_f32 }
    };
    let specs: [(f32, f32); 4] = [
        (32.0_f32, seed + 101.0_f32),
        (32.0_f32, seed + 202.0_f32),
        (scale, seed + 303.0_f32),
        (p2, seed + 404.0_f32),
    ];
    let slots: [Mutex<Option<Vec<f32>>>; 4] = [
        Mutex::new(None),
        Mutex::new(None),
        Mutex::new(None),
        Mutex::new(None),
    ];
    cx.par_for(4, 1, &|_, range| {
        for i in range {
            if cx.cancelled() {
                return;
            }
            let (period, sub_seed) = specs[i];
            let field = compute_smooth_noise(size, period, sub_seed);
            *slots[i].lock().unwrap() = Some(field);
        }
    });
    if cx.cancelled() {
        return Err("grid job cancelled".into());
    }
    let [s0, s1, s2, s3] = slots;
    let wx = s0.into_inner().unwrap().ok_or("grid job cancelled")?;
    let wy = s1.into_inner().unwrap().ok_or("grid job cancelled")?;
    let b1 = s2.into_inner().unwrap().ok_or("grid job cancelled")?;
    let b2 = s3.into_inner().unwrap().ok_or("grid job cancelled")?;

    let size_f = size as f32;
    let mut out = Vec::with_capacity(size * size);
    for ly in 1..=size {
        let row_base = (ly - 1) * size;
        let ly_f = ly as f32;
        for lx in 1..=size {
            let idx = row_base + (lx - 1);
            let lx_f = lx as f32;
            let sx_f = (lx_f + ((wx[idx] - 0.5_f32) * 2.0_f32) * warp_amp)
                .floor()
                .max(1.0_f32)
                .min(size_f);
            let sy_f = (ly_f + ((wy[idx] - 0.5_f32) * 2.0_f32) * warp_amp)
                .floor()
                .max(1.0_f32)
                .min(size_f);
            let sx = sx_f as usize;
            let sy = sy_f as usize;
            let sidx = (sy - 1) * size + (sx - 1);
            let val = (0.68_f32 * b1[sidx] + 0.32_f32 * b2[sidx])
                .max(0.0_f32)
                .min(1.0_f32);
            out.push(val);
        }
    }
    Ok(out)
}

fn compute_smooth_mask(
    mask: GridData,
    size: usize,
    passes: usize,
    cx: &dyn GenCx,
) -> Result<GridData, String> {
    if passes == 0 || size <= 2 {
        return Ok(mask);
    }
    match mask {
        GridData::TriMask(mut cur) => {
            let mut nxt = cur.clone();
            for _ in 0..passes {
                if cx.cancelled() {
                    return Err("grid job cancelled".into());
                }
                nxt.copy_from_slice(&cur);
                for ly in 1..(size - 1) {
                    let row = ly * size;
                    for lx in 1..(size - 1) {
                        let idx = row + lx;
                        let nb = u8::from(cur[idx + size] == 2)
                            + u8::from(cur[idx - size] == 2)
                            + u8::from(cur[idx + 1] == 2)
                            + u8::from(cur[idx - 1] == 2);
                        if nb >= 3 {
                            nxt[idx] = 2;
                        } else if nb <= 1 {
                            nxt[idx] = 1;
                        }
                    }
                }
                std::mem::swap(&mut cur, &mut nxt);
            }
            Ok(GridData::TriMask(cur))
        }
        GridData::GeneralMask(mut cur) => {
            let mut nxt = cur.clone();
            let truthy = |o: Option<f32>| u8::from(o.is_some_and(|x| !(x == 0.0)));
            for _ in 0..passes {
                if cx.cancelled() {
                    return Err("grid job cancelled".into());
                }
                nxt.copy_from_slice(&cur);
                for ly in 1..(size - 1) {
                    let row = ly * size;
                    for lx in 1..(size - 1) {
                        let idx = row + lx;
                        let nb = truthy(cur[idx + size])
                            + truthy(cur[idx - size])
                            + truthy(cur[idx + 1])
                            + truthy(cur[idx - 1]);
                        if nb >= 3 {
                            nxt[idx] = Some(1.0_f32);
                        } else if nb <= 1 {
                            nxt[idx] = Some(0.0_f32);
                        }
                    }
                }
                std::mem::swap(&mut cur, &mut nxt);
            }
            Ok(GridData::GeneralMask(cur))
        }
        GridData::ReachMask(v) => {
            // ReachMask has 0 = null, 1 = 1.0 (TRUE) -> map to TriMask 0 / 2.
            let tri: Vec<u8> = v.into_iter().map(|b| if b != 0 { 2 } else { 0 }).collect();
            compute_smooth_mask(GridData::TriMask(tri), size, passes, cx)
        }
        GridData::Floats(v) => {
            let general: Vec<Option<f32>> = v.into_iter().map(Some).collect();
            compute_smooth_mask(GridData::GeneralMask(general), size, passes, cx)
        }
        GridData::Ints(v) => {
            let general: Vec<Option<f32>> = v.into_iter().map(|n| Some(n as f32)).collect();
            compute_smooth_mask(GridData::GeneralMask(general), size, passes, cx)
        }
        GridData::Indices(v) => {
            let general: Vec<Option<f32>> = v.into_iter().map(|n| Some(n as f32)).collect();
            compute_smooth_mask(GridData::GeneralMask(general), size, passes, cx)
        }
        GridData::Named(_) => Err("smooth_mask cannot take a named grid map".into()),
    }
}

fn compute_octave_fbm(
    size: usize,
    seed: f32,
    period: f32,
    octaves: usize,
    warp: f32,
    warp_period: f32,
    cx: &dyn GenCx,
) -> Result<Vec<f32>, String> {
    let mut specs: Vec<(f32, f32)> = Vec::with_capacity(octaves + 2);
    let mut weights: Vec<f32> = Vec::with_capacity(octaves);
    let mut total = 0.0_f32;
    let mut layer_period = period;
    let mut weight = 1.0_f32;
    for octave in 1..=octaves {
        let lp = if layer_period > 3.0_f32 {
            layer_period
        } else {
            3.0_f32
        };
        specs.push((lp, seed + 97.0_f32 * (octave as f32)));
        weights.push(weight);
        total += weight;
        layer_period /= 2.0_f32;
        weight *= 0.5_f32;
    }
    let has_warp = warp != 0.0_f32;
    if has_warp {
        specs.push((warp_period, seed + 5001.0_f32));
        specs.push((warp_period, seed + 5002.0_f32));
    }
    let slots: Vec<Mutex<Option<Vec<f32>>>> = (0..specs.len()).map(|_| Mutex::new(None)).collect();
    cx.par_for(specs.len(), 1, &|_, range| {
        for i in range {
            if cx.cancelled() {
                return;
            }
            let (p, s) = specs[i];
            let field = compute_smooth_noise(size, p, s);
            *slots[i].lock().unwrap() = Some(field);
        }
    });
    if cx.cancelled() {
        return Err("grid job cancelled".into());
    }
    let mut fields: Vec<Vec<f32>> = Vec::with_capacity(specs.len());
    for slot in slots {
        fields.push(slot.into_inner().unwrap().ok_or("grid job cancelled")?);
    }
    let (layers, warp_pair) = if has_warp {
        let wy = fields.pop().unwrap();
        let wx = fields.pop().unwrap();
        (fields, Some((wx, wy)))
    } else {
        (fields, None)
    };

    let size_f = size as f32;
    let mut out = Vec::with_capacity(size * size);
    for ly in 1..=size {
        let row = (ly - 1) * size;
        let ly_f = ly as f32;
        for lx in 1..=size {
            let idx = row + (lx - 1);
            let sidx = if let Some((ref wx, ref wy)) = warp_pair {
                let sx = ((lx as f32) + (wx[idx] - 0.5_f32) * 2.0_f32 * warp)
                    .floor()
                    .max(1.0_f32)
                    .min(size_f) as usize;
                let sy = (ly_f + (wy[idx] - 0.5_f32) * 2.0_f32 * warp)
                    .floor()
                    .max(1.0_f32)
                    .min(size_f) as usize;
                (sy - 1) * size + (sx - 1)
            } else {
                idx
            };
            let mut value = 0.0_f32;
            for o in 0..octaves {
                value += layers[o][sidx] * weights[o];
            }
            out.push(value / total);
        }
    }
    Ok(out)
}

/// Exact 8-connected priority flood from sea boundaries matching a 1-based DM
/// binary min-heap with `(level, idx)` tie-breaking bit-for-bit.
fn compute_priority_flood(
    ground: &[f32],
    land: &[u8],
    size: usize,
    eps: f32,
    cx: &dyn GenCx,
) -> Result<(Vec<Option<f32>>, Vec<Option<f32>>, Vec<u32>), String> {
    let count = size * size;
    let mut filled: Vec<Option<f32>> = vec![None; count];
    let mut down: Vec<Option<f32>> = vec![None; count];
    let mut order: Vec<u32> = Vec::with_capacity(count / 2);
    let mut heap_k: Vec<f32> = Vec::with_capacity(size * 4);
    let mut heap_v: Vec<u32> = Vec::with_capacity(size * 4);

    #[inline]
    fn push(keys: &mut Vec<f32>, vals: &mut Vec<u32>, k: f32, v: u32) {
        keys.push(k);
        vals.push(v);
        let mut child = keys.len();
        while child > 1 {
            let parent = child / 2;
            let pk = keys[parent - 1];
            let ck = keys[child - 1];
            if pk < ck || (pk == ck && vals[parent - 1] <= vals[child - 1]) {
                break;
            }
            keys.swap(parent - 1, child - 1);
            vals.swap(parent - 1, child - 1);
            child = parent;
        }
    }

    #[inline]
    fn pop(keys: &mut Vec<f32>, vals: &mut Vec<u32>) -> (f32, u32) {
        let top_k = keys[0];
        let top_v = vals[0];
        let last = keys.len();
        keys[0] = keys[last - 1];
        vals[0] = vals[last - 1];
        keys.pop();
        vals.pop();
        let n = last - 1;
        let mut parent = 1usize;
        loop {
            let mut smallest = parent;
            for child in [parent * 2, parent * 2 + 1] {
                if child <= n {
                    let ck = keys[child - 1];
                    let sk = keys[smallest - 1];
                    if ck < sk || (ck == sk && vals[child - 1] < vals[smallest - 1]) {
                        smallest = child;
                    }
                }
            }
            if smallest == parent {
                break;
            }
            keys.swap(parent - 1, smallest - 1);
            vals.swap(parent - 1, smallest - 1);
            parent = smallest;
        }
        (top_k, top_v)
    }

    #[inline]
    fn for_n8(idx: usize, size: usize, mut f: impl FnMut(usize)) {
        let lx = (idx % size) as isize;
        let ly = (idx / size) as isize;
        let s = size as isize;
        for dy in -1..=1 {
            let ny = ly + dy;
            if ny < 0 || ny >= s {
                continue;
            }
            let row = (ny as usize) * size;
            for dx in -1..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = lx + dx;
                if nx >= 0 && nx < s {
                    f(row + (nx as usize));
                }
            }
        }
    }

    for idx in 0..count {
        if land[idx] != 0 {
            continue;
        }
        let idx1 = (idx + 1) as u32;
        for_n8(idx, size, |nidx| {
            if land[nidx] != 0 && filled[nidx].is_none() {
                let g = ground[nidx];
                filled[nidx] = Some(g);
                down[nidx] = Some(idx1 as f32);
                push(&mut heap_k, &mut heap_v, g, (nidx + 1) as u32);
            }
        });
    }

    let mut popped = 0usize;
    while !heap_k.is_empty() {
        let (level, idx1) = pop(&mut heap_k, &mut heap_v);
        let idx = (idx1 - 1) as usize;
        if let Some(cur) = filled[idx]
            && level > cur
        {
            continue;
        }
        order.push(idx1);
        popped += 1;
        if (popped & 1023) == 0 && cx.cancelled() {
            return Err("grid job cancelled".into());
        }
        let raised = level + eps;
        for_n8(idx, size, |nidx| {
            if land[nidx] != 0 && filled[nidx].is_none() {
                let g = ground[nidx];
                let next_v = if g > raised { g } else { raised };
                filled[nidx] = Some(next_v);
                down[nidx] = Some(idx1 as f32);
                push(&mut heap_k, &mut heap_v, next_v, (nidx + 1) as u32);
            }
        });
    }

    Ok((filled, down, order))
}

/// Exact 4-connected Manhattan distance field (two-pass L1 DP).
/// Equivalent to multi-source 4-neighbor BFS; unreached cells get `size`.
fn compute_distance_field(bits: &[u8], size: usize, from_truthy: bool) -> Vec<i32> {
    let count = size * size;
    let target = u8::from(from_truthy);
    let inf = (2 * size + 1) as i32;
    let mut dist = vec![inf; count];
    let mut any_seed = false;
    for (d, &b) in dist.iter_mut().zip(bits.iter()) {
        if b != target {
            *d = 0;
            any_seed = true;
        }
    }
    if !any_seed {
        dist.fill(size as i32);
        return dist;
    }
    for y in 0..size {
        let row = y * size;
        for x in 0..size {
            let idx = row + x;
            let mut d = dist[idx];
            if x > 0 {
                let left = dist[idx - 1] + 1;
                if left < d {
                    d = left;
                }
            }
            if y > 0 {
                let down = dist[idx - size] + 1;
                if down < d {
                    d = down;
                }
            }
            dist[idx] = d;
        }
    }
    for y in (0..size).rev() {
        let row = y * size;
        for x in (0..size).rev() {
            let idx = row + x;
            let mut d = dist[idx];
            if x + 1 < size {
                let right = dist[idx + 1] + 1;
                if right < d {
                    d = right;
                }
            }
            if y + 1 < size {
                let up = dist[idx + size] + 1;
                if up < d {
                    d = up;
                }
            }
            dist[idx] = d;
        }
    }
    dist
}

fn compute_flood_reach(
    walkable: &[u8],
    seeds: &SeedSource,
    size: usize,
    env: Option<&HashMap<String, GridData>>,
) -> Result<Vec<u8>, String> {
    let count = size * size;
    let mut reached = vec![0u8; count];
    let mut queue: VecDeque<u32> = VecDeque::new();
    match seeds {
        SeedSource::Indices(indices) => {
            queue.reserve(indices.len());
            for &idx in indices {
                let i = idx as usize;
                if i < count && reached[i] == 0 {
                    reached[i] = 1;
                    queue.push_back(idx);
                }
            }
        }
        SeedSource::Mask { source, target } => {
            let bits_owned;
            let bits: &[u8] = match source {
                BitsSource::Inline(v) => v,
                BitsSource::Ref(name) => {
                    let g = env
                        .and_then(|m| m.get(name))
                        .ok_or_else(|| format!("missing grid '{name}'"))?;
                    bits_owned = g.to_bool_bits();
                    &bits_owned
                }
            };
            for (i, &b) in bits.iter().enumerate() {
                if b == *target {
                    reached[i] = 1;
                    queue.push_back(i as u32);
                }
            }
        }
    }
    while let Some(idx_u32) = queue.pop_front() {
        let idx = idx_u32 as usize;
        let lx = idx % size;
        let ly = idx / size;
        if lx + 1 < size && reached[idx + 1] == 0 && walkable[idx + 1] != 0 {
            reached[idx + 1] = 1;
            queue.push_back((idx + 1) as u32);
        }
        if lx > 0 && reached[idx - 1] == 0 && walkable[idx - 1] != 0 {
            reached[idx - 1] = 1;
            queue.push_back((idx - 1) as u32);
        }
        if ly + 1 < size && reached[idx + size] == 0 && walkable[idx + size] != 0 {
            reached[idx + size] = 1;
            queue.push_back((idx + size) as u32);
        }
        if ly > 0 && reached[idx - size] == 0 && walkable[idx - size] != 0 {
            reached[idx - size] = 1;
            queue.push_back((idx - size) as u32);
        }
    }
    Ok(reached)
}

/// Exact 4-connected weighted Dijkstra shortest path matching the DM 1-based binary
/// min-heap and neighbor order (`+x, -x, +y, -y`) bit-for-bit.
/// Returns 1-based indices from `dst` back to `src`, or an empty vector if unreachable.
#[allow(clippy::too_many_arguments)]
fn compute_weighted_path(
    costs: &[f32],
    size: usize,
    src: usize,
    dst: usize,
    min_x: usize,
    max_x: usize,
    min_y: usize,
    max_y: usize,
    cx: &dyn GenCx,
) -> Result<Vec<u32>, String> {
    let total = size * size;
    let mut dist_map = vec![0.0_f32; total];
    let mut has_dist = vec![false; total];
    let mut prev_map = vec![u32::MAX; total];
    let mut heap_k: Vec<f32> = Vec::with_capacity(256);
    let mut heap_v: Vec<u32> = Vec::with_capacity(256);
    heap_k.push(0.0_f32);
    heap_v.push(src as u32);
    has_dist[src] = true;
    let mut found = false;
    let mut steps = 0usize;

    while !heap_k.is_empty() {
        let cur_d = heap_k[0];
        let cur_idx = heap_v[0] as usize;
        let last = heap_k.len();
        if last == 1 {
            heap_k.clear();
            heap_v.clear();
        } else {
            heap_k[0] = heap_k[last - 1];
            heap_v[0] = heap_v[last - 1];
            heap_k.pop();
            heap_v.pop();
            let n = last - 1;
            let mut p = 1usize;
            loop {
                let l = p * 2;
                let r = l + 1;
                let mut sm = p;
                if l <= n && heap_k[l - 1] < heap_k[sm - 1] {
                    sm = l;
                }
                if r <= n && heap_k[r - 1] < heap_k[sm - 1] {
                    sm = r;
                }
                if sm == p {
                    break;
                }
                heap_k.swap(p - 1, sm - 1);
                heap_v.swap(p - 1, sm - 1);
                p = sm;
            }
        }

        if has_dist[cur_idx] && cur_d > dist_map[cur_idx] {
            continue;
        }
        if cur_idx == dst {
            found = true;
            break;
        }

        let cx_pos = cur_idx % size;
        let cy_pos = cur_idx / size;
        const DIRS: [(isize, isize); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];
        for (dx, dy) in DIRS {
            let nx = cx_pos as isize + dx;
            let ny = cy_pos as isize + dy;
            if nx < min_x as isize
                || nx > max_x as isize
                || ny < min_y as isize
                || ny > max_y as isize
            {
                continue;
            }
            let nidx = (ny as usize) * size + (nx as usize);
            let step_cost = costs[nidx];
            if !(step_cost > 0.0_f32) {
                continue;
            }
            let nd = cur_d + step_cost;
            if !has_dist[nidx] || nd < dist_map[nidx] {
                has_dist[nidx] = true;
                dist_map[nidx] = nd;
                prev_map[nidx] = cur_idx as u32;
                heap_k.push(nd);
                heap_v.push(nidx as u32);
                let mut c = heap_k.len();
                while c > 1 {
                    let par = c / 2;
                    if heap_k[par - 1] <= heap_k[c - 1] {
                        break;
                    }
                    heap_k.swap(par - 1, c - 1);
                    heap_v.swap(par - 1, c - 1);
                    c = par;
                }
            }
        }
        steps += 1;
        if (steps & 255) == 0 && cx.cancelled() {
            return Err("grid job cancelled".into());
        }
    }

    if !found {
        return Ok(Vec::new());
    }
    let mut path = Vec::new();
    let mut cur = dst as u32;
    while cur != u32::MAX {
        path.push(cur + 1);
        cur = prev_map[cur as usize];
    }
    Ok(path)
}

fn execute_op(
    op: &GridOp,
    env: Option<&HashMap<String, GridData>>,
    cx: &dyn GenCx,
) -> Result<GridData, String> {
    if cx.cancelled() {
        return Err("grid job cancelled".into());
    }
    match op {
        GridOp::SmoothNoise { size, period, seed } => {
            Ok(GridData::Floats(compute_smooth_noise(*size, *period, *seed)))
        }
        GridOp::WarpedFbm {
            size,
            seed,
            scale,
            warp_amp,
        } => Ok(GridData::Floats(compute_warped_fbm(
            *size, *seed, *scale, *warp_amp, cx,
        )?)),
        GridOp::SmoothMask { size, mask, passes } => {
            let input = match mask {
                MaskSource::Inline(g) => g.clone(),
                MaskSource::Ref(name) => env
                    .and_then(|m| m.get(name))
                    .ok_or_else(|| format!("missing grid '{name}'"))?
                    .clone(),
            };
            compute_smooth_mask(input, *size, *passes, cx)
        }
        GridOp::DistanceField {
            size,
            mask,
            from_truthy,
        } => {
            let bits_owned;
            let bits: &[u8] = match mask {
                BitsSource::Inline(v) => v,
                BitsSource::Ref(name) => {
                    let g = env
                        .and_then(|m| m.get(name))
                        .ok_or_else(|| format!("missing grid '{name}'"))?;
                    bits_owned = g.to_bool_bits();
                    &bits_owned
                }
            };
            Ok(GridData::Ints(compute_distance_field(
                bits,
                *size,
                *from_truthy,
            )))
        }
        GridOp::FloodReach {
            size,
            walkable,
            seeds,
        } => {
            let bits_owned;
            let bits: &[u8] = match walkable {
                BitsSource::Inline(v) => v,
                BitsSource::Ref(name) => {
                    let g = env
                        .and_then(|m| m.get(name))
                        .ok_or_else(|| format!("missing grid '{name}'"))?;
                    bits_owned = g.to_bool_bits();
                    &bits_owned
                }
            };
            Ok(GridData::ReachMask(compute_flood_reach(
                bits, seeds, *size, env,
            )?))
        }
        GridOp::WeightedPath {
            size,
            costs,
            src,
            dst,
            min_x,
            max_x,
            min_y,
            max_y,
        } => {
            let owned;
            let slice: &[f32] = match costs {
                CostsSource::Inline(v) => v,
                CostsSource::Ref(name) => {
                    let g = env
                        .and_then(|m| m.get(name))
                        .ok_or_else(|| format!("missing grid '{name}'"))?;
                    owned = g.to_costs();
                    &owned
                }
            };
            Ok(GridData::Indices(compute_weighted_path(
                slice, *size, *src, *dst, *min_x, *max_x, *min_y, *max_y, cx,
            )?))
        }
        GridOp::OctaveFbm {
            size,
            seed,
            period,
            octaves,
            warp,
            warp_period,
        } => Ok(GridData::Floats(compute_octave_fbm(
            *size,
            *seed,
            *period,
            *octaves,
            *warp,
            *warp_period,
            cx,
        )?)),
        GridOp::PriorityFlood {
            size,
            ground,
            land,
            eps,
        } => {
            let g_owned;
            let g_slice: &[f32] = match ground {
                FloatsSource::Inline(v) => v,
                FloatsSource::Ref(name) => {
                    let g = env
                        .and_then(|m| m.get(name))
                        .ok_or_else(|| format!("missing grid '{name}'"))?;
                    g_owned = g.to_floats();
                    &g_owned
                }
            };
            let l_owned;
            let l_slice: &[u8] = match land {
                BitsSource::Inline(v) => v,
                BitsSource::Ref(name) => {
                    let g = env
                        .and_then(|m| m.get(name))
                        .ok_or_else(|| format!("missing grid '{name}'"))?;
                    l_owned = g.to_bool_bits();
                    &l_owned
                }
            };
            let (filled, down, order) =
                compute_priority_flood(g_slice, l_slice, *size, *eps, cx)?;
            Ok(GridData::Named(vec![
                ("filled".into(), GridData::GeneralMask(filled)),
                ("down".into(), GridData::GeneralMask(down)),
                ("order".into(), GridData::Indices(order)),
            ]))
        }
    }
}

fn execute_request(req: GridRequest, cx: &dyn GenCx) -> Result<GridOutput, String> {
    match req {
        GridRequest::Single(op) => {
            let grid = execute_op(&op, None, cx)?;
            let mut h = DefaultHasher::new();
            grid.hash_bytes(&mut h);
            Ok(GridOutput::Single {
                grid,
                hash: h.finish(),
            })
        }
        GridRequest::Pipeline {
            mut inputs,
            steps,
            outputs,
        } => {
            let mut pos = 0usize;
            while pos < steps.len() {
                if cx.cancelled() {
                    return Err("grid job cancelled".into());
                }
                // Group consecutive steps whose dependencies are all already present in `inputs`.
                let mut end = pos + 1;
                while end < steps.len() {
                    let deps = steps[end].op.deps();
                    if deps.iter().all(|d| inputs.contains_key(*d)) {
                        end += 1;
                    } else {
                        break;
                    }
                }
                let wave = &steps[pos..end];
                if wave.len() == 1 {
                    let res = execute_op(&wave[0].op, Some(&inputs), cx)?;
                    inputs.insert(wave[0].name.clone(), res);
                } else {
                    let results: Vec<Mutex<Option<Result<GridData, String>>>> =
                        (0..wave.len()).map(|_| Mutex::new(None)).collect();
                    cx.par_for(wave.len(), 1, &|_, range| {
                        for i in range {
                            if cx.cancelled() {
                                return;
                            }
                            let r = execute_op(&wave[i].op, Some(&inputs), cx);
                            *results[i].lock().unwrap() = Some(r);
                        }
                    });
                    if cx.cancelled() {
                        return Err("grid job cancelled".into());
                    }
                    for (step, slot) in wave.iter().zip(results) {
                        let grid = slot
                            .into_inner()
                            .unwrap()
                            .ok_or("grid job cancelled")??;
                        inputs.insert(step.name.clone(), grid);
                    }
                }
                pos = end;
            }
            let mut out_grids = Vec::with_capacity(outputs.len());
            let mut h = DefaultHasher::new();
            for name in outputs {
                let grid = inputs
                    .remove(&name)
                    .ok_or_else(|| format!("missing pipeline output '{name}'"))?;
                name.hash(&mut h);
                grid.hash_bytes(&mut h);
                out_grids.push((name, grid));
            }
            Ok(GridOutput::Pipeline {
                grids: out_grids,
                hash: h.finish(),
            })
        }
    }
}

// =============================================================================
// Bridge entry points
// =============================================================================

fn run_sync(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let (req, _, fp) = decode_request(cx, args[0])?;
    let out = execute_request(req, &NoCx(fp))?;
    Ok(BridgeOut::Value(out.into_dm_val(cx)))
}

fn submit(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let (req, bytes_hint, fingerprint) = decode_request(cx, args[0])?;
    let now = cx.vm.now.get();
    let spec = JobSpec {
        system: "grid",
        seed: fingerprint,
        deadline_tick: None,
        latency_ticks: None,
        bytes_hint,
        run: Box::new(move |gen_cx| {
            let out = execute_request(req, gen_cx)?;
            Ok(Box::new(out) as JobOutput)
        }),
    };
    let handle = cx.vm.engine.jobs.submit_traced(now, spec, fingerprint, |a| {
        a.downcast_ref::<GridOutput>().map(GridOutput::hash)
    });
    Ok(BridgeOut::Value(Val::num(handle.map_or(0, |h| h.0) as f32)))
}

fn take(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let h = jobs::handle(cx, args)?;
    let out = *cx.vm.engine.jobs.take_output::<GridOutput>(h)?;
    Ok(BridgeOut::Value(out.into_dm_val(cx)))
}

/// Select the 1-based `rank`-th numeric element (ascending or descending) from a
/// positional DM list starting at 1-based `start` (default 1) in O(N) time.
/// Args: `(list, rank[, descending[, start]])`
fn nth_element(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let rank_i = api::arg_int(cx, args, 1)?;
    let descending = args.get(2).is_some_and(|v| cx.vm.truthy(v));
    let start_i = if let Some(&v) = args.get(3)
        && v.tag != 0
    {
        api::arg_int(cx, args, 3)?
    } else {
        1
    };
    if rank_i < 1 || start_i < 1 {
        return Err("rank and start must be >= 1".into());
    }
    let rank = (rank_i - 1) as usize;
    let start = (start_i - 1) as usize;
    let mut vals = with_positional(cx, args[0], "values", |items| {
        if start >= items.len() {
            return Err("start exceeds list length".into());
        }
        let slice = &items[start..];
        if rank >= slice.len() {
            return Err("rank exceeds slice length".into());
        }
        let mut out = Vec::with_capacity(slice.len());
        for &item in slice {
            if item.tag != 0x2a {
                return Err("values must be numeric".into());
            }
            let f = item.as_f32();
            if !f.is_finite() {
                return Err("values must be finite numbers".into());
            }
            out.push(f);
        }
        Ok(out)
    })?;
    let (_, nth, _) = vals.select_nth_unstable_by(rank, |a, b| {
        if descending {
            b.total_cmp(a)
        } else {
            a.total_cmp(b)
        }
    });
    Ok(BridgeOut::Value(Val::num(*nth)))
}

pub(crate) fn bridge_entries() -> &'static [BridgeEntry] {
    static ENTRIES: &[BridgeEntry] = &[
        BridgeEntry {
            name: "rd_grid_run",
            system: "grid",
            min_args: 1,
            max_args: 1,
            call: run_sync,
        },
        BridgeEntry {
            name: "rd_grid_submit",
            system: "grid",
            min_args: 1,
            max_args: 1,
            call: submit,
        },
        BridgeEntry {
            name: "rd_grid_take",
            system: "grid",
            min_args: 1,
            max_args: 1,
            call: take,
        },
        BridgeEntry {
            name: "rd_grid_nth",
            system: "grid",
            min_args: 2,
            max_args: 4,
            call: nth_element,
        },
    ];
    ENTRIES
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Range;

    struct TestParCx;

    impl GenCx for TestParCx {
        fn cancelled(&self) -> bool {
            false
        }
        fn set_progress(&self, _percent: u8) {}
        fn seed(&self) -> u64 {
            1
        }
        fn par_for(
            &self,
            len: usize,
            chunk: usize,
            body: &(dyn Fn(usize, Range<usize>) + Sync),
        ) {
            let step = chunk.max(1);
            std::thread::scope(|s| {
                let mut start = 0;
                let mut wid = 0;
                while start < len {
                    let end = (start + step).min(len);
                    let id = wid;
                    s.spawn(move || body(id, start..end));
                    start = end;
                    wid += 1;
                }
            });
        }
    }

    fn naive_smooth_noise(size: usize, period: f32, seed: f32) -> Vec<f32> {
        let mut rng = Wg2Rng::new(seed);
        let gw = ((size as f32 / period).floor() as usize) + 4;
        let gh = gw;
        let mut grid = vec![0.0_f32; gw * gh];
        for slot in &mut grid {
            *slot = rng.next_float();
        }
        let mut out = vec![0.0_f32; size * size];
        for ly in 1..=size {
            let fy = ((ly - 1) as f32) / period;
            let iy = fy.floor();
            let ty = fy - iy;
            let sy = ty * ty * (3.0_f32 - 2.0_f32 * ty);
            let row0 = (iy as usize) * gw;
            let row1 = (iy as usize + 1) * gw;
            let out_row = (ly - 1) * size;
            for lx in 1..=size {
                let fx = ((lx - 1) as f32) / period;
                let ix = fx.floor();
                let tx = fx - ix;
                let sx = tx * tx * (3.0_f32 - 2.0_f32 * tx);
                let ix_u = ix as usize;
                let v00 = grid[row0 + ix_u];
                let v10 = grid[row0 + ix_u + 1];
                let v01 = grid[row1 + ix_u];
                let v11 = grid[row1 + ix_u + 1];
                let top_v = v00 + (v10 - v00) * sx;
                let bot_v = v01 + (v11 - v01) * sx;
                out[out_row + (lx - 1)] = top_v + (bot_v - top_v) * sy;
            }
        }
        out
    }

    fn naive_distance_field_bfs(bits: &[u8], size: usize, from_truthy: bool) -> Vec<i32> {
        let count = size * size;
        let target = u8::from(from_truthy);
        let mut dist = vec![-1i32; count];
        let mut queue = VecDeque::new();
        for idx in 0..count {
            if bits[idx] != target {
                dist[idx] = 0;
                queue.push_back(idx);
            }
        }
        while let Some(idx) = queue.pop_front() {
            let lx = idx % size;
            let ly = idx / size;
            let next_dist = dist[idx] + 1;
            if lx + 1 < size && dist[idx + 1] == -1 {
                dist[idx + 1] = next_dist;
                queue.push_back(idx + 1);
            }
            if lx > 0 && dist[idx - 1] == -1 {
                dist[idx - 1] = next_dist;
                queue.push_back(idx - 1);
            }
            if ly + 1 < size && dist[idx + size] == -1 {
                dist[idx + size] = next_dist;
                queue.push_back(idx + size);
            }
            if ly > 0 && dist[idx - size] == -1 {
                dist[idx - size] = next_dist;
                queue.push_back(idx - size);
            }
        }
        for d in &mut dist {
            if *d == -1 {
                *d = size as i32;
            }
        }
        dist
    }

    #[test]
    fn wg2_rng_matches_dm_formula_on_edge_seeds() {
        for seed in [0.0_f32, 1.0, -5.0, -5.3, 42010.0, 42101.0, 999999.0] {
            let mut rng = Wg2Rng::new(seed);
            let mut dm_state = (((seed.floor().abs() as i64) % 32767) as f32) + 1.0;
            for _ in 0..200 {
                dm_state = (((dm_state * 485.0 + 6921.0) as i64) % 32768) as f32;
                let expected = dm_state / 32768.0;
                assert_eq!(rng.next_float().to_bits(), expected.to_bits());
            }
        }
    }

    #[test]
    fn smooth_noise_matches_naive_dm_loop_bit_for_bit() {
        for &(size, period, seed) in &[
            (16, 4.0_f32, 1.0_f32),
            (64, 11.52_f32, 42010.0_f32),
            (123, 24.0_f32, 42101.0_f32),
            (123, 11.52_f32, 42505.0_f32),
            (255, 40.8_f32, 7731.0_f32),
        ] {
            let fast = compute_smooth_noise(size, period, seed);
            let naive = naive_smooth_noise(size, period, seed);
            assert_eq!(fast.len(), naive.len());
            for (i, (&a, &b)) in fast.iter().zip(&naive).enumerate() {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "diff at size={size} period={period} seed={seed} idx={i}"
                );
            }
        }
    }

    #[test]
    fn warped_fbm_parallel_worker_matches_serial_bit_for_bit() {
        for &(size, seed, scale, warp) in &[
            (64, 42010.0_f32, 24.0_f32, 8.0_f32),
            (123, 42101.0_f32, 20.0_f32, 7.5_f32),
        ] {
            let serial = compute_warped_fbm(size, seed, scale, warp, &NoCx(0)).unwrap();
            let parallel = compute_warped_fbm(size, seed, scale, warp, &TestParCx).unwrap();
            for (i, (&a, &b)) in serial.iter().zip(&parallel).enumerate() {
                assert_eq!(a.to_bits(), b.to_bits(), "fbm mismatch at idx={i}");
            }
        }
    }

    #[test]
    fn smooth_mask_preserves_null_zero_one_and_arbitrary_values() {
        // 5x5 grid with border nulls and interior nb==2 preserving original value.
        let mut tri = vec![0u8; 25];
        // Cross of 1s centered at (2, 2): (2,1), (2,2), (2,3), (1,2), (3,2)
        for &(x, y) in &[(2, 1), (2, 2), (2, 3), (1, 2), (3, 2)] {
            tri[y * 5 + x] = 2;
        }
        // Cell (1, 1) starts null (0) and has 2 truthy neighbors ((2,1) and (1,2)) -> stays null (0).
        // Cell (3, 3) starts false (1) and has 2 truthy neighbors ((2,3) and (3,2)) -> stays false (1).
        tri[3 * 5 + 3] = 1;
        let out = compute_smooth_mask(GridData::TriMask(tri), 5, 1, &NoCx(0)).unwrap();
        let GridData::TriMask(v) = out else { panic!("expected TriMask") };
        assert_eq!(v[0], 0, "border null preserved");
        assert_eq!(v[1 * 5 + 1], 0, "nb==2 null preserved");
        assert_eq!(v[3 * 5 + 3], 1, "nb==2 false preserved");
        assert_eq!(v[2 * 5 + 2], 2, "nb==4 becomes true");
        assert_eq!(v[2 * 5 + 1], 1, "nb==1 becomes false");

        // General mask with arbitrary number 5.0 at (1, 1) with nb==2.
        // Because (1, 1) is truthy, (2, 1) also sees nb==2 and stays Some(1.0),
        // while (2, 3) has only (2, 2) as truthy neighbor (nb==1) and becomes Some(0.0).
        let mut general = vec![None; 25];
        for &(x, y) in &[(2, 1), (2, 2), (2, 3), (1, 2), (3, 2)] {
            general[y * 5 + x] = Some(1.0);
        }
        general[1 * 5 + 1] = Some(5.0);
        let out = compute_smooth_mask(GridData::GeneralMask(general), 5, 1, &NoCx(0)).unwrap();
        let GridData::GeneralMask(g) = out else { panic!("expected GeneralMask") };
        assert_eq!(g[1 * 5 + 1], Some(5.0));
        assert_eq!(g[2 * 5 + 2], Some(1.0));
        assert_eq!(g[2 * 5 + 1], Some(1.0));
        assert_eq!(g[3 * 5 + 2], Some(0.0));
    }

    #[test]
    fn distance_field_two_pass_matches_naive_bfs_all_cases() {
        for size in [1, 2, 7, 32, 64] {
            let count = size * size;
            // All-true and all-false edge cases.
            for fill in [0u8, 1u8] {
                let bits = vec![fill; count];
                for from_truthy in [true, false] {
                    assert_eq!(
                        compute_distance_field(&bits, size, from_truthy),
                        naive_distance_field_bfs(&bits, size, from_truthy)
                    );
                }
            }
            // Single corner seed where max distance is 2*(size-1) > size.
            for corner in [0, size - 1, count - size, count - 1] {
                let mut bits = vec![1u8; count];
                bits[corner] = 0;
                assert_eq!(
                    compute_distance_field(&bits, size, true),
                    naive_distance_field_bfs(&bits, size, true)
                );
            }
            // Pseudo-random mask.
            let mut rng = Wg2Rng::new(size as f32 * 37.0 + 13.0);
            let bits: Vec<u8> = (0..count).map(|_| u8::from(rng.next_float() > 0.52)).collect();
            for from_truthy in [true, false] {
                assert_eq!(
                    compute_distance_field(&bits, size, from_truthy),
                    naive_distance_field_bfs(&bits, size, from_truthy)
                );
            }
        }
    }

    #[test]
    fn flood_reach_mask_and_index_seeds_are_exact() {
        // 5x5 grid: sea along y=0, cave tunnel up x=2, isolated pocket at (4,4).
        let size = 5;
        let mut land = vec![1u8; 25];
        for x in 0..5 {
            land[x] = 0; // y=0 is sea
        }
        let mut cave = vec![0u8; 25];
        for y in 1..4 {
            cave[y * 5 + 2] = 1;
        }
        cave[4 * 5 + 4] = 1; // isolated

        let reached = compute_flood_reach(
            &cave,
            &SeedSource::Mask {
                source: BitsSource::Inline(land),
                target: 0,
            },
            size,
            None,
        )
        .unwrap();
        for x in 0..5 {
            assert_eq!(reached[x], 1);
        }
        for y in 1..4 {
            assert_eq!(reached[y * 5 + 2], 1);
        }
        assert_eq!(reached[4 * 5 + 4], 0);
        assert_eq!(reached[1 * 5 + 1], 0);

        // Index seed at isolated pocket reaches only that pocket.
        let pocket = compute_flood_reach(&cave, &SeedSource::Indices(vec![24]), size, None).unwrap();
        assert_eq!(pocket[24], 1);
        assert_eq!(pocket.iter().filter(|&&b| b != 0).count(), 1);
    }

    #[test]
    fn pipeline_parallel_waves_match_sequential_and_worker_pool() {
        let size = 48;
        let mut rng = Wg2Rng::new(42010.0);
        let land_in: Vec<u8> = (0..size * size)
            .map(|_| if rng.next_float() > 0.45 { 2 } else { 1 })
            .collect();

        let make_req = || GridRequest::Pipeline {
            inputs: [("raw_land".to_string(), GridData::TriMask(land_in.clone()))].into(),
            steps: vec![
                PipelineStep {
                    name: "noise_a".into(),
                    op: GridOp::SmoothNoise {
                        size,
                        period: 16.0,
                        seed: 707.0,
                    },
                },
                PipelineStep {
                    name: "fbm_b".into(),
                    op: GridOp::WarpedFbm {
                        size,
                        seed: 1301.0,
                        scale: 12.0,
                        warp_amp: 5.0,
                    },
                },
                PipelineStep {
                    name: "land".into(),
                    op: GridOp::SmoothMask {
                        size,
                        mask: MaskSource::Ref("raw_land".into()),
                        passes: 3,
                    },
                },
                PipelineStep {
                    name: "land_depth".into(),
                    op: GridOp::DistanceField {
                        size,
                        mask: BitsSource::Ref("land".into()),
                        from_truthy: true,
                    },
                },
                PipelineStep {
                    name: "sea_depth".into(),
                    op: GridOp::DistanceField {
                        size,
                        mask: BitsSource::Ref("land".into()),
                        from_truthy: false,
                    },
                },
            ],
            outputs: vec![
                "noise_a".into(),
                "fbm_b".into(),
                "land".into(),
                "land_depth".into(),
                "sea_depth".into(),
            ],
        };

        let seq = execute_request(make_req(), &NoCx(0)).unwrap();
        let par = execute_request(make_req(), &TestParCx).unwrap();
        assert_eq!(seq.hash(), par.hash());
        let (GridOutput::Pipeline { grids: sg, .. }, GridOutput::Pipeline { grids: pg, .. }) =
            (seq, par)
        else {
            panic!("expected pipeline outputs");
        };
        assert_eq!(sg, pg);
    }

    #[test]
    fn weighted_path_handles_weights_bounds_and_unreachable() {
        // 7x7 grid with a wall across x=3 except at y=5, plus uniform tie costs and noise costs.
        let size = 7;
        let mut costs = vec![1.0_f32; size * size];
        for y in 0..size {
            if y != 5 {
                costs[y * size + 3] = 0.0; // blocked
            }
        }
        // Start (1,1) -> 1*7+1=8 (0-based), dst (5,1) -> 1*7+5=12 (0-based), bounds 1..=5.
        let path = compute_weighted_path(&costs, size, 8, 12, 1, 5, 1, 5, &NoCx(0)).unwrap();
        assert_eq!(path.first(), Some(&13)); // 1-based dst
        assert_eq!(path.last(), Some(&9)); // 1-based src
        assert!(path.contains(&(5 * 7 + 3 + 1))); // must cross through gate (3,5)

        // Close the gate -> unreachable -> empty path.
        costs[5 * size + 3] = 0.0;
        let blocked = compute_weighted_path(&costs, size, 8, 12, 1, 5, 1, 5, &NoCx(0)).unwrap();
        assert!(blocked.is_empty());

        // src == dst -> single-element path [src + 1].
        let trivial = compute_weighted_path(&costs, size, 8, 8, 1, 5, 1, 5, &NoCx(0)).unwrap();
        assert_eq!(trivial, vec![9]);
    }

    #[test]
    fn octave_fbm_matches_naive_dm_loop_bit_for_bit() {
        for &(size, seed, period, octaves, warp) in &[
            (25usize, 42011.0_f32, 28.0_f32, 3usize, 7.0_f32),
            (25, 42023.0, 18.0, 2, 0.0),
            (31, 42041.0, 7.0, 2, 0.0),
            (27, 43301.0, 24.0, 2, 11.0),
        ] {
            let mut layers = Vec::new();
            let mut weights = Vec::new();
            let mut total = 0.0_f32;
            let mut lp = period;
            let mut w = 1.0_f32;
            for o in 1..=octaves {
                layers.push(naive_smooth_noise(size, lp.max(3.0_f32), seed + 97.0_f32 * o as f32));
                weights.push(w);
                total += w;
                lp /= 2.0_f32;
                w *= 0.5_f32;
            }
            let (wx, wy) = if warp != 0.0_f32 {
                (
                    Some(naive_smooth_noise(size, 30.0_f32, seed + 5001.0_f32)),
                    Some(naive_smooth_noise(size, 30.0_f32, seed + 5002.0_f32)),
                )
            } else {
                (None, None)
            };
            let mut naive = Vec::with_capacity(size * size);
            for ly in 1..=size {
                for lx in 1..=size {
                    let idx = (ly - 1) * size + (lx - 1);
                    let sidx = if let (Some(wx), Some(wy)) = (&wx, &wy) {
                        let sx = ((lx as f32) + (wx[idx] - 0.5_f32) * 2.0_f32 * warp)
                            .floor()
                            .clamp(1.0_f32, size as f32) as usize;
                        let sy = ((ly as f32) + (wy[idx] - 0.5_f32) * 2.0_f32 * warp)
                            .floor()
                            .clamp(1.0_f32, size as f32) as usize;
                        (sy - 1) * size + (sx - 1)
                    } else {
                        idx
                    };
                    let mut v = 0.0_f32;
                    for o in 0..octaves {
                        v += layers[o][sidx] * weights[o];
                    }
                    naive.push(v / total);
                }
            }
            let fast_seq = compute_octave_fbm(size, seed, period, octaves, warp, 30.0_f32, &NoCx(0)).unwrap();
            let fast_par = compute_octave_fbm(size, seed, period, octaves, warp, 30.0_f32, &TestParCx).unwrap();
            let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
            assert_eq!(bits(&fast_seq), bits(&naive));
            assert_eq!(bits(&fast_par), bits(&naive));
        }
    }

    #[test]
    fn priority_flood_matches_dm_heap_and_fills_hollows() {
        let size = 9usize;
        let count = size * size;
        let mut land = vec![0u8; count];
        let mut ground = vec![0.0_f32; count];
        // Island in interior (x=2..=6, y=2..=6) with a central hollow at (4,4) = 0.05 surrounded by rim = 0.40.
        for y in 2..=6 {
            for x in 2..=6 {
                let idx = y * size + x;
                land[idx] = 1;
                ground[idx] = if x == 4 && y == 4 { 0.05 } else { 0.40 + 0.01 * (x as f32) };
            }
        }
        let (filled, down, order) = compute_priority_flood(&ground, &land, size, 0.0005_f32, &NoCx(0)).unwrap();
        assert_eq!(order.len(), 25);
        // Sea cells remain None; land cells are all filled and have a valid 1-based downstream target.
        for i in 0..count {
            if land[i] == 0 {
                assert!(filled[i].is_none());
                assert!(down[i].is_none());
            } else {
                assert!(filled[i].is_some());
                assert!(down[i].is_some());
            }
        }
        // Hollow at (4,4) must be raised above its raw ground (0.05) to rim + eps (>= 0.4205).
        let center = 4 * size + 4;
        assert!(filled[center].unwrap() > ground[center] + 0.35);
    }
}
