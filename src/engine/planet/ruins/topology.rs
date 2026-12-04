//! Validate the two routing domains before carving rivers or selecting link sites.
use super::*;
use crate::engine::planet::{check_cancelled, spec::emit::CARDINAL};

struct Pocket {
    first: usize,
    size: usize,
    missing: usize,
    boundary: Vec<bool>,
}

fn flood(
    grid: &Grid,
    seen: &mut [bool],
    queue: &mut Vec<usize>,
    pass: impl Fn(usize) -> bool,
    cx: &dyn GenCx,
) -> Result<(), String> {
    let mut head = 0;
    while head < queue.len() {
        if head % 1024 == 0 {
            check_cancelled(cx)?;
        }
        let c = queue[head];
        head += 1;
        for next in CARDINAL.into_iter().filter_map(|dir| grid.step(c, dir)) {
            if !seen[next] && pass(next) {
                seen[next] = true;
                queue.push(next);
            }
        }
    }
    Ok(())
}

fn pocket(grid: &Grid, open: &[bool], cx: &dyn GenCx) -> Result<Option<Pocket>, String> {
    let n = open.len();
    let mut seen = vec![false; n];
    let mut queue = Vec::new();
    if let Some(root) = grid.ruins.iter().position(|&b| !b) {
        seen[root] = true;
        queue.push(root);
        flood(grid, &mut seen, &mut queue, |c| !grid.ruins[c], cx)?;
    }
    // All exterior cells are potential river and landing sites. Only after
    // the exterior is connected may paths enter protected open terrain.
    let exterior_gap = (0..n).any(|c| !seen[c] && !grid.ruins[c]);
    if !exterior_gap {
        flood(grid, &mut seen, &mut queue, |c| open[c], cx)?;
    }
    let missing = |c: usize| {
        !seen[c]
            && if exterior_gap {
                !grid.ruins[c]
            } else {
                open[c]
            }
    };
    let Some(first) = (0..n).find(|&c| missing(c)) else {
        return Ok(None);
    };
    let count = (0..n).filter(|&c| missing(c)).count();
    let mut boundary = vec![false; n];
    queue.clear();
    queue.push(first);
    boundary[first] = true;
    flood(grid, &mut boundary, &mut queue, missing, cx)?;
    for &c in &queue {
        for next in CARDINAL.into_iter().filter_map(|dir| grid.step(c, dir)) {
            boundary[next] = true;
        }
    }
    Ok(Some(Pocket {
        first,
        size: queue.len(),
        // Removing an exterior partition precedes repairing enclosed dry rooms.
        missing: count + if exterior_gap { n } else { 0 },
        boundary,
    }))
}

fn cells(rect: Rect, w: usize) -> impl Iterator<Item = usize> {
    (rect.y..rect.y + rect.height).flat_map(move |y| {
        let start = usize::from(y) * w + usize::from(rect.x);
        start..start + usize::from(rect.width)
    })
}

fn unreserve(grid: &mut Grid, rect: Rect, base: &[u32]) {
    for c in cells(rect, usize::from(grid.level.width)) {
        grid.ruins[c] = false;
        grid.flags[c] = base[c];
    }
}

// A large implicated footprint can have no other vacant origin once the
// smaller templates have filled around it. Re-seat the same draws, largest
// first, keeping each old origin when it remains legal. The plan vector never
// changes order. Validate each accepted prefix before adding more obstacles.
fn repack(
    grid: &mut Grid,
    base: &[u32],
    open: &[bool],
    placed: &mut [Placement],
    rng: &mut Random,
    cx: &dyn GenCx,
    trials: &mut usize,
) -> Result<bool, String> {
    let w = usize::from(grid.level.width);
    let mut order: Vec<_> = (0..placed.len()).collect();
    order.sort_by_key(|&i| {
        let r = placed[i].rect;
        std::cmp::Reverse(u32::from(r.width) * u32::from(r.height))
    });
    let original: Vec<_> = placed.iter().map(|p| p.rect).collect();
    for &r in &original {
        unreserve(grid, r, base);
    }
    let mut accepted = Vec::new();
    for _ in 0..3 {
        for r in accepted.drain(..) {
            unreserve(grid, r, base);
        }
        for &i in &order {
            check_cancelled(cx)?;
            let old = original[i];
            let nx = origin_span(grid.level.width, old.width).unwrap();
            let ny = origin_span(grid.level.height, old.height).unwrap();
            let counts = prefix(w, &grid.flags);
            let mut origins: Vec<_> = (0..nx * ny).collect();
            let mut candidate = old;
            let prefix_len = accepted.len();
            loop {
                if vacant(candidate, w + 1, &counts) {
                    *trials += 1;
                    grid.reserve(0, &[candidate])?;
                    if pocket(grid, open, cx)?.is_none() {
                        accepted.push(candidate);
                        break;
                    }
                    unreserve(grid, candidate, base);
                }
                if origins.is_empty() || *trials >= 2048 {
                    break;
                }
                check_cancelled(cx)?;
                let k = rng.take(&mut origins);
                candidate = Rect {
                    x: 22 + (k % nx) as u16,
                    y: 22 + (k / nx) as u16,
                    ..old
                };
            }
            if accepted.len() == order.len() {
                for (&i, &r) in order.iter().zip(&accepted) {
                    placed[i].rect = r;
                }
                return Ok(true);
            }
            if *trials >= 2048 {
                return Ok(false);
            }
            if accepted.len() == prefix_len {
                break;
            }
        }
    }
    Ok(false)
}

pub(crate) fn repair(
    grid: &mut Grid,
    base: &[u32],
    fixed: &[Rect],
    placed: &mut [Placement],
    seed: u64,
    cx: &dyn GenCx,
) -> Result<(), String> {
    if fixed.is_empty() && placed.is_empty() {
        return Ok(());
    }
    let w = usize::from(grid.level.width);
    let open: Vec<_> = (0..grid.ruins.len())
        .map(|c| !grid.class(c).dense)
        .collect();
    if grid.ruins.iter().all(|&b| b) {
        return Err(format!(
            "no level link site: seed={seed} depth=0 first=(0,0) component={} fixed={fixed:?} worker={placed:?} candidates=0",
            open.len()
        ));
    }
    let Some(mut failed) = pocket(grid, &open, cx)? else {
        return Ok(());
    };
    let mut rng = Random::new(seed, 0x5245_5041);
    const MAX_TRIALS: usize = 256;
    let mut trials = 0;
    'repair: loop {
        let touches = |r: Rect| cells(r, w).any(|c| failed.boundary[c]);
        let workers: Vec<_> = (0..placed.len())
            .filter(|&i| touches(placed[i].rect))
            .collect();
        let fixed: Vec<_> = fixed.iter().filter(|r| touches(**r)).collect();
        for &i in &workers {
            let old = placed[i].rect;
            unreserve(grid, old, base);
            let counts = prefix(w, &grid.flags);
            let nx = origin_span(grid.level.width, old.width).unwrap();
            let ny = origin_span(grid.level.height, old.height).unwrap();
            let mut origins: Vec<_> = (0..nx * ny).collect();
            while !origins.is_empty() && trials < MAX_TRIALS {
                check_cancelled(cx)?;
                let k = rng.take(&mut origins);
                let rect = Rect {
                    x: 22 + (k % nx) as u16,
                    y: 22 + (k / nx) as u16,
                    ..old
                };
                if rect == old || !vacant(rect, w + 1, &counts) {
                    continue;
                }
                trials += 1;
                grid.reserve(0, &[rect])?;
                match pocket(grid, &open, cx)? {
                    None => {
                        placed[i].rect = rect;
                        return Ok(());
                    }
                    Some(next) if next.missing < failed.missing => {
                        placed[i].rect = rect;
                        failed = next;
                        continue 'repair;
                    }
                    _ => unreserve(grid, rect, base),
                }
            }
            grid.reserve(0, &[old])?;
        }
        let worker_rects: Vec<_> = workers.iter().map(|&i| (i, placed[i])).collect();
        if !workers.is_empty() && repack(grid, base, &open, placed, &mut rng, cx, &mut trials)? {
            return Ok(());
        }
        return Err(crate::engine::error_codes::tagged(
            crate::engine::error_codes::RUINS_ISOLATE,
            format!(
                "reserved ruins isolate open space from level links: seed={seed} depth=0 first=({},{}) component={} fixed={fixed:?} worker={worker_rects:?} candidates={trials} repack_limit=2048",
                failed.first % w,
                failed.first / w,
                failed.size
            ),
        ));
    }
}
