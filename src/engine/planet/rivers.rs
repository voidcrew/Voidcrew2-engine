use super::super::{GenCx, check_cancelled};
use super::emit::{CARDINAL, DIAGONAL, Grid, Random};
use super::*;

const COMPASS: [(i32, i32); 8] = [
    (0, 1),
    (1, 1),
    (1, 0),
    (1, -1),
    (0, -1),
    (-1, -1),
    (-1, 0),
    (-1, 1),
];

fn heading(cell: usize, target: usize, width: usize) -> usize {
    let dx = (target % width) as i32 - (cell % width) as i32;
    let dy = (target / width) as i32 - (cell / width) as i32;
    COMPASS
        .iter()
        .position(|&d| d == (dx.signum(), dy.signum()))
        .unwrap()
}

// One eligible headwater or junction per patch of roughly one ordinary node's
// catchment. Empty patches (eg. a filtered biome) contribute no nodes.
fn wide_network(
    eligible: &[usize],
    w: usize,
    h: usize,
    count: u8,
    rng: &mut Random,
) -> Vec<(usize, usize)> {
    let spacing = (CLASSIC_SURFACE_AREA as f64 / f64::from(count)).sqrt();
    let nx = ((w as f64 / spacing).round() as usize).max(1);
    let ny = ((h as f64 / spacing).round() as usize).max(1);
    let mut patches = vec![(0u64, 0usize); nx * ny];
    for &c in eligible {
        let patch = &mut patches[(c / w * ny / h) * nx + c % w * nx / w];
        patch.0 += 1;
        if rng.below(patch.0) == 0 {
            patch.1 = c;
        }
    }
    let nodes: Vec<_> = patches
        .into_iter()
        .filter(|p| p.0 != 0)
        .map(|p| p.1)
        .collect();
    let Some(&start) = nodes.first() else {
        return Vec::new();
    };
    // Join each patch to the closest available branch (Euclidean minimum
    // spanning tree). Random long chords would multiply channel length as
    // well as node density when the planet gets wider.
    let mut nearest = vec![(u64::MAX, start); nodes.len()];
    let mut joined = vec![false; nodes.len()];
    let mut current = 0;
    let mut edges = Vec::with_capacity(nodes.len() - 1);
    loop {
        joined[current] = true;
        let from = nodes[current];
        let mut next = None;
        for (i, &to) in nodes.iter().enumerate().filter(|(i, _)| !joined[*i]) {
            let dx = (from % w).abs_diff(to % w) as u64;
            let dy = (from / w).abs_diff(to / w) as u64;
            nearest[i] = nearest[i].min((dx * dx + dy * dy, from));
            if next.is_none_or(|n: usize| nearest[i] < nearest[n]) {
                next = Some(i);
            }
        }
        let Some(i) = next else { break };
        edges.push((nearest[i].1, nodes[i]));
        current = i;
    }
    edges
}

struct River<'a> {
    spec: &'a RiverSpec,
    allowed_biomes: Vec<bool>,
    rng: Random,
}

impl River<'_> {
    fn allows(&self, grid: &Grid, c: usize) -> bool {
        !grid.ruins[c]
            && grid.flags[c] & NO_LAVA_GEN == 0
            && self.allowed_biomes[usize::from(grid.level.biome[c])]
    }

    fn paint(&self, grid: &mut Grid, c: usize, turf: TypeId) {
        grid.replace(c, turf);
        grid.river[c] = true; // includes diagonal rock opened to its own floor
    }

    fn spread(&mut self, grid: &mut Grid, cell: usize, chance: f32) {
        if chance <= 0.0 {
            return;
        }
        // Take the candidate snapshot before painting, as RANGE_TURFS does.
        // The validated recipe bounds recursion to at most four rings.
        let mut neighbors = [None; 8];
        let mut floor = None;
        for (i, d) in CARDINAL.into_iter().chain(DIAGONAL).enumerate() {
            let Some(n) = grid.step(cell, d) else {
                continue;
            };
            let class = grid.class(n);
            if !self.allows(grid, n)
                || class.indestructible_floor
                || (class.dense && grid.floor[n].is_none())
            {
                continue;
            }
            floor = floor.or(grid.floor[n]);
            neighbors[i] = Some(n);
        }
        for (i, neighbor) in neighbors.into_iter().enumerate() {
            let Some(n) = neighbor else { continue };
            if !self.allows(grid, n) {
                continue;
            }
            let same_floor = floor.is_some_and(|id| {
                grid.level.turf[n] == id || grid.class(n).ancestors.contains(&id)
            });
            let next = chance - self.spec.spread_loss;
            if i < CARDINAL.len() {
                if !same_floor {
                    self.paint(grid, n, self.spec.turf_type);
                    if self.rng.chance(chance) {
                        self.spread(grid, n, next);
                    }
                }
            } else if !same_floor && self.rng.chance(chance) {
                self.paint(grid, n, self.spec.turf_type);
                self.spread(grid, n, next);
            } else if let Some(open) = grid.floor[n] {
                self.paint(grid, n, open);
            }
        }
    }
}

pub(crate) fn carve<'a>(
    grid: &mut Grid,
    planet: impl Into<ClassicView<'a>>,
    spec: &RiverSpec,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<(), String> {
    let planet = planet.into();
    let w = usize::from(grid.level.width);
    if w < 2 || grid.level.height < 2 {
        return Ok(());
    }
    let mut river = River {
        spec,
        rng: Random::new(seed, 11),
        allowed_biomes: planet
            .biomes
            .iter()
            .map(|b| spec.biomes.as_ref().is_none_or(|ids| ids.contains(&b.key)))
            .collect(),
    };
    let mut eligible = Vec::new();
    // DM uses CORNER_BLOCK with (max - min) extents to seed the nodes.
    // The walk and its banks can still reach the last row and column.
    for y in 0..usize::from(grid.level.height) - 1 {
        check_cancelled(cx)?;
        eligible.extend((y * w..y * w + w - 1).filter(|&c| river.allows(grid, c)));
    }
    if eligible.is_empty() {
        return Ok(());
    }
    let wide = grid.level.turf.len() > CLASSIC_SURFACE_AREA;
    if wide {
        let edges = wide_network(
            &eligible,
            w,
            usize::from(grid.level.height),
            spec.node_count,
            &mut river.rng,
        );
        for (node, target) in edges {
            river.walk(grid, node, target, true, cx)?;
        }
    } else {
        // Only invalid locations are removed in DM: several nodes can coincide.
        let nodes: Vec<_> = (0..spec.node_count)
            .map(|_| eligible[river.rng.below(eligible.len() as u64) as usize])
            .collect();
        for (i, &node) in nodes.iter().enumerate() {
            let other = river.rng.below((nodes.len() - 1) as u64) as usize;
            river.walk(
                grid,
                node,
                nodes[other + usize::from(other >= i)],
                false,
                cx,
            )?;
        }
    }
    Ok(())
}

impl River<'_> {
    fn walk(
        &mut self,
        grid: &mut Grid,
        mut cell: usize,
        target: usize,
        wide: bool,
        cx: &dyn GenCx,
    ) -> Result<(), String> {
        check_cancelled(cx)?;
        if !self.allows(grid, cell) {
            return Ok(());
        }
        self.paint(grid, cell, self.spec.turf_type);
        if cell == target {
            return Ok(());
        }
        let w = usize::from(grid.level.width);
        let mut dir = heading(cell, target, w);
        let mut detour = false;
        for step in 0..grid.level.turf.len() {
            if step % 32 == 0 {
                check_cancelled(cx)?;
            }
            if cell == target {
                break;
            }
            let mut aim = heading(cell, target, w);
            // Walk the actual slope between wide junctions. Always stepping
            // diagonally until one coordinate matches produces 45-degree elbows.
            if wide && aim % 2 == 1 {
                let dx = (cell % w).abs_diff(target % w);
                let dy = (cell / w).abs_diff(target / w);
                if self.rng.below(dx.max(dy) as u64) >= dx.min(dy) as u64 {
                    let (x, y) = COMPASS[aim];
                    let cardinal = if dx > dy { (x, 0) } else { (0, y) };
                    aim = COMPASS.iter().position(|&dir| dir == cardinal).unwrap();
                }
            }
            if detour {
                if self.rng.chance(20.) {
                    detour = false;
                    dir = aim;
                }
            } else if self.rng.chance(self.spec.detour_chance) {
                detour = true;
                dir = (dir + if self.rng.chance(50.) { 1 } else { 7 }) % 8;
            } else {
                dir = aim;
            }
            cell = match grid.step(cell, COMPASS[dir]) {
                Some(next) => next,
                None => {
                    detour = false;
                    dir = aim;
                    grid.step(cell, COMPASS[aim]).unwrap() // both endpoints inside
                }
            };
            if !self.allows(grid, cell) {
                if cell == target {
                    break;
                }
                detour = false;
                dir = heading(cell, target, w);
                cell = grid.step(cell, COMPASS[dir]).unwrap();
                continue;
            }
            self.paint(grid, cell, self.spec.turf_type);
            self.spread(grid, cell, self.spec.spread_chance);
        }
        Ok(())
    }
}
