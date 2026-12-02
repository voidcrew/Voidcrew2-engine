//! Single-level seedRuins. Coordinates are local to the tenant footprint.
use super::bridge::{class, record, uint};
use super::spec::{
    NO_RUINS, TypeId,
    emit::{Grid, Random, Rect},
};
use crate::engine::bridge::{self as api, BridgeCx};
use crate::engine::jobs::GenCx;
use crate::runtime::Val;
use std::collections::{BTreeSet, VecDeque};

#[derive(Default)]
pub(crate) struct Pool {
    budget: f32,
    minerals: f32,
    entries: Vec<Candidate>,
}

struct Candidate {
    kind: TypeId,
    group: String,
    width: u16,
    height: u16,
    cost: f32,
    minerals: f32,
    weight: f32,
    duplicates: bool,
    forced: bool,
    unpickable: bool,
    exclude: Vec<TypeId>,
    linked: Vec<TypeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub kind: TypeId,
    pub rect: Rect,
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
    let mut seen = BTreeSet::new();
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
        if !seen.insert(kind) {
            return Err("duplicate ruin template type".into());
        }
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
    if entries
        .iter()
        .flat_map(|c| &c.linked)
        .any(|t| !seen.contains(t))
    {
        return Err("linked template missing from the single-level pool".into());
    }
    Ok(Pool {
        budget: number(budget)?,
        minerals: number(minerals)?,
        entries,
    })
}

// One summed-area table per changed mask. A rejected 70x50 sample costs four reads.
fn prefix(grid: &Grid) -> Vec<u32> {
    let width = usize::from(grid.level.width);
    let stride = width + 1;
    let mut counts = vec![0; stride * (usize::from(grid.level.height) + 1)];
    for (y, row) in grid.flags.chunks_exact(width).enumerate() {
        let mut occupied = 0;
        for (x, flags) in row.iter().enumerate() {
            occupied += u32::from(flags & NO_RUINS != 0);
            let i = (y + 1) * stride + x + 1;
            counts[i] = counts[i - stride] + occupied;
        }
    }
    counts
}

fn sample(candidate: &Candidate, w: u16, h: u16, counts: &[u32], rng: &mut Random) -> Option<Rect> {
    // DM round(n/2) floors. The upper bound on the sampled centre is inclusive.
    let span = |size: u16, extent: u16| {
        u32::from(size)
            .checked_sub(44 + 2 * u32::from(extent / 2))
            .filter(|&n| n > 0)
    };
    let nx = span(w, candidate.width)?;
    let ny = span(h, candidate.height)?;
    let stride = usize::from(w) + 1;
    for _ in 0..10_000 {
        let x = 22 + rng.below(u64::from(nx)) as u16;
        let y = 22 + rng.below(u64::from(ny)) as u16;
        let a = usize::from(y) * stride + usize::from(x);
        let b = a + usize::from(candidate.width);
        let c = a + usize::from(candidate.height) * stride;
        if counts[c + usize::from(candidate.width)] - counts[c] == counts[b] - counts[a] {
            return Some(Rect {
                x,
                y,
                width: candidate.width,
                height: candidate.height,
            });
        }
    }
    None
}

pub(super) fn plan(
    pool: &Pool,
    grid: &mut Grid,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<Vec<Placement>, String> {
    let mut placed = Vec::new();
    if pool.entries.is_empty() {
        return Ok(placed);
    }
    let mut budget = pool.budget;
    let mut minerals = pool.minerals;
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
    let mut counts = prefix(grid);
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
        counts = prefix(grid);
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
