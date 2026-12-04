//! Single-level seedRuins. Coordinates are local to the tenant footprint.
use super::bridge::{class, record, uint};
use super::spec::{
    CLASSIC_SURFACE_AREA, NO_RUINS, TypeId,
    emit::{Grid, Random, Rect},
};
use crate::engine::bridge::{self as api, BridgeCx};
use crate::engine::jobs::GenCx;
use crate::runtime::Val;
use std::collections::{BTreeSet, VecDeque};
use std::time::Instant;

pub(crate) mod topology;

#[derive(Clone, Default)]
pub(crate) struct Pool {
    pub(crate) budget: f32,
    pub(crate) minerals: f32,
    pub(crate) entries: Vec<Candidate>,
}

#[derive(Clone)]
pub(crate) struct Candidate {
    pub(crate) kind: TypeId,
    pub(crate) group: String,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) cost: f32,
    pub(crate) minerals: f32,
    pub(crate) weight: f32,
    pub(crate) duplicates: bool,
    pub(crate) forced: bool,
    pub(crate) unpickable: bool,
    pub(crate) exclude: Vec<TypeId>,
    pub(crate) linked: Vec<TypeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub kind: TypeId,
    pub rect: Rect,
}

pub(crate) fn validate_entries(entries: &[Candidate]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for c in entries {
        if !seen.insert(c.kind) {
            return Err("duplicate ruin template type".into());
        }
        if c.width == 0 {
            return Err("ruin width must be an integer in 1..=65535".into());
        }
        if c.height == 0 {
            return Err("ruin height must be an integer in 1..=65535".into());
        }
        if !(c.cost >= 0. && c.cost.is_finite()
            && c.minerals >= 0. && c.minerals.is_finite()
            && c.weight >= 0. && c.weight.is_finite())
        {
            return Err("negative or nonfinite ruin parameter".into());
        }
    }
    if entries
        .iter()
        .flat_map(|c| &c.linked)
        .any(|t| !seen.contains(t))
    {
        return Err("linked template missing from the single-level pool".into());
    }
    Ok(())
}

pub(crate) fn validate_pool(pool: &Pool) -> Result<(), String> {
    if !(pool.budget >= 0. && pool.budget.is_finite()
        && pool.minerals >= 0. && pool.minerals.is_finite())
    {
        return Err("negative or nonfinite ruin parameter".into());
    }
    validate_entries(&pool.entries)
}

pub(super) fn decode(cx: &BridgeCx, value: Val) -> Result<Pool, String> {
    let [budget, minerals, rows] = record(cx, value, ["budget", "mineral_budget", "templates"])?;
    let number = |v: Val| {
        let n = api::arg_num(cx, &[v], 0)?;
        if n >= 0. && n.is_finite() {
            Ok(n)
        } else {
            Err("negative or nonfinite ruin parameter".to_string())
        }
    };
    let types = |v| {
        api::list_items(cx, v)?
            .into_iter()
            .map(|v| class(cx, v, 0x20, "ruin"))
            .collect::<Result<Vec<_>, String>>()
    };
    let mut entries = Vec::new();
    for row in api::list_items(cx, rows)? {
        let [
            kind,
            group,
            w,
            h,
            cost,
            mineral,
            weight,
            duplicates,
            forced,
            unpickable,
            exclusions,
            links,
        ] = record(
            cx,
            row,
            [
                "type",
                "id",
                "width",
                "height",
                "cost",
                "mineral_cost",
                "weight",
                "duplicates",
                "forced",
                "unpickable",
                "exclude",
                "linked",
            ],
        )?;
        let kind = class(cx, kind, 0x20, "ruin")?;
        entries.push(Candidate {
            kind,
            group: api::arg_text(cx, &[group], 0)?,
            width: uint(w, "ruin width", 1, 65535)? as u16,
            height: uint(h, "ruin height", 1, 65535)? as u16,
            cost: number(cost)?,
            minerals: number(mineral)?,
            weight: number(weight)?,
            duplicates: uint(duplicates, "duplicates", 0, 1)? != 0,
            forced: uint(forced, "forced", 0, 1)? != 0,
            unpickable: uint(unpickable, "unpickable", 0, 1)? != 0,
            exclude: types(exclusions)?,
            linked: types(links)?,
        });
    }
    let pool = Pool {
        budget: number(budget)?,
        minerals: number(minerals)?,
        entries,
    };
    validate_pool(&pool)?;
    Ok(pool)
}

// One summed-area table per changed mask. A rejected 70x50 sample costs four reads.
fn prefix(width: usize, flags: &[u32]) -> Vec<u32> {
    let stride = width + 1;
    let mut counts = vec![0; stride * (flags.len() / width + 1)];
    for (y, row) in flags.chunks_exact(width).enumerate() {
        let mut occupied = 0;
        for (x, flags) in row.iter().enumerate() {
            occupied += u32::from(flags & NO_RUINS != 0);
            let i = (y + 1) * stride + x + 1;
            counts[i] = counts[i - stride] + occupied;
        }
    }
    counts
}

fn origin_span(size: u16, extent: u16) -> Option<u32> {
    u32::from(size)
        .checked_sub(44 + 2 * u32::from(extent / 2))
        .filter(|&n| n > 0)
}

fn vacant(rect: Rect, stride: usize, counts: &[u32]) -> bool {
    let a = usize::from(rect.y) * stride + usize::from(rect.x);
    let b = a + usize::from(rect.width);
    let c = a + usize::from(rect.height) * stride;
    counts[c + usize::from(rect.width)] - counts[c] == counts[b] - counts[a]
}

fn sample(candidate: &Candidate, w: u16, h: u16, counts: &[u32], rng: &mut Random) -> Option<Rect> {
    // DM round(n/2) floors. The upper bound on the sampled centre is inclusive.
    let nx = origin_span(w, candidate.width)?;
    let ny = origin_span(h, candidate.height)?;
    let stride = usize::from(w) + 1;
    for _ in 0..10_000 {
        let x = 22 + rng.below(u64::from(nx)) as u16;
        let y = 22 + rng.below(u64::from(ny)) as u16;
        let rect = Rect {
            x,
            y,
            width: candidate.width,
            height: candidate.height,
        };
        if vacant(rect, stride, counts) {
            return Some(rect);
        }
    }
    None
}

pub(crate) fn plan(
    pool: &Pool,
    grid: &mut Grid,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<Vec<Placement>, String> {
    let mut placed = Vec::new();
    if pool.entries.is_empty() {
        return Ok(placed);
    }
    let area_scale = (grid.level.turf.len() as f32 / CLASSIC_SURFACE_AREA as f32).max(1.);
    let mut budget = pool.budget * area_scale;
    let mut minerals = pool.minerals * area_scale;
    let mut available = Vec::new();
    let mut forced = VecDeque::new();
    for (i, c) in pool
        .entries
        .iter()
        .enumerate()
        .filter(|(_, c)| c.cost <= budget && c.minerals <= minerals)
    {
        if c.forced {
            forced.push_back(i);
        }
        if !c.unpickable {
            available.push(i);
        }
    }
    let mut rng = Random::new(seed, 0x5255_494e);
    let width = usize::from(grid.level.width);
    let mut counts = prefix(width, &grid.flags);
    loop {
        super::check_cancelled(cx)?;
        let i = if let Some(i) = forced.pop_front() {
            i
        } else {
            if budget <= 0. && minerals <= 0. {
                break;
            }
            let total: f32 = available.iter().map(|&i| pool.entries[i].weight).sum();
            // pick_weight uses rand(1,total), including when authored weights are fractional.
            let draw = rng.below(1 << 24) as f32 / 16_777_216.;
            let mut ticket = 1. + (draw * total).trunc();
            let Some(&i) = available.iter().find(|&&i| {
                let weight = pool.entries[i].weight;
                ticket -= weight;
                weight > 0. && ticket <= 0.
            }) else {
                break;
            };
            i
        };
        let c = &pool.entries[i];
        let Some(rect) = sample(c, grid.level.width, grid.level.height, &counts, &mut rng) else {
            available.retain(|&j| pool.entries[j].group != c.group);
            continue;
        };
        grid.reserve(0, &[rect])?;
        counts = prefix(width, &grid.flags);
        placed.push(Placement { kind: c.kind, rect });
        budget -= c.cost;
        minerals -= c.minerals;
        available.retain(|&j| {
            let next = &pool.entries[j];
            (c.duplicates || next.group != c.group)
                && !c.exclude.contains(&next.kind)
                && next.cost <= budget
                && next.minerals <= minerals
        });
        for kind in &c.linked {
            let j = pool
                .entries
                .iter()
                .position(|c| c.kind == *kind)
                .expect("validated link");
            if !forced.contains(&j) {
                forced.push_back(j);
            }
        }
    }
    Ok(placed)
}

pub(crate) fn plan_with_repair(
    pool: &Pool,
    grid: &mut Grid,
    fixed: &[Rect],
    seed: u64,
    repair: bool,
    cx: &dyn GenCx,
) -> Result<(Vec<Placement>, u64), String> {
    let start = Instant::now();
    let original_flags = repair.then(|| grid.flags.clone());
    let mut placements = plan(pool, grid, seed, cx)?;
    if let Some(flags) = original_flags {
        topology::repair(grid, &flags, fixed, &mut placements, seed, cx)?;
    }
    Ok((placements, start.elapsed().as_micros() as u64))
}

#[cfg(test)]
pub(super) fn test_pool(width: u16, height: u16) -> Pool {
    Pool {
        budget: 1.,
        minerals: 0.,
        entries: vec![Candidate {
            kind: 1,
            group: "test".into(),
            width,
            height,
            cost: 1.,
            minerals: 0.,
            weight: 1.,
            duplicates: false,
            forced: true,
            unpickable: false,
            exclude: vec![],
            linked: vec![],
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footprint_checks_the_whole_rectangle_and_excludes_its_neighbor_ring() {
        let pool = test_pool(3, 4);
        let c = &pool.entries[0];
        // With these dimensions exactly one lower-left corner is legal.
        let mut flags = vec![0; 47 * 49];
        let sample_grid =
            |flags: &[u32]| sample(c, 47, 49, &prefix(47, flags), &mut Random::new(123, 4));
        let expected = Some(Rect {
            x: 22,
            y: 22,
            width: 3,
            height: 4,
        });
        for (x, y) in [(21, 22), (25, 25), (22, 21), (24, 26)] {
            flags[y * 47 + x] = NO_RUINS;
        }
        assert_eq!(sample_grid(&flags), expected);
        for (x, y) in [(22, 22), (24, 22), (22, 25), (24, 25), (23, 24)] {
            flags[y * 47 + x] = NO_RUINS;
            assert_eq!(sample_grid(&flags), None);
            flags[y * 47 + x] = 0;
        }
    }
}
