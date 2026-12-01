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

pub(super) fn carve(
    grid: &mut Grid,
    planet: &PlanetSpecV2,
    spec: &RiverSpec,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<(), String> {
    let w = usize::from(grid.level.width);
    if w < 2 || grid.level.height < 2 {
        return Ok(());
    }
    let mut river = River {
        spec,
        rng: Random::new(seed, 11),
        allowed_biomes: planet
            .terrain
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
    // Only invalid locations are removed in DM: several nodes can coincide.
    let nodes: Vec<_> = (0..spec.node_count)
        .map(|_| eligible[river.rng.below(eligible.len() as u64) as usize])
        .collect();
    for (i, &node) in nodes.iter().enumerate() {
        check_cancelled(cx)?;
        let other = river.rng.below((nodes.len() - 1) as u64) as usize;
        let target = nodes[other + usize::from(other >= i)];
        let mut cell = node;
        if !river.allows(grid, cell) {
            continue;
        }
        river.paint(grid, cell, spec.turf_type);
        if cell == target {
            continue;
        }
        let mut dir = heading(cell, target, w);
        let mut detour = false;
        for step in 0..grid.level.turf.len() {
            if step % 32 == 0 {
                check_cancelled(cx)?;
            }
            if cell == target {
                break;
            }
            let aim = heading(cell, target, w);
            if detour {
                if river.rng.chance(20.) {
                    detour = false;
                    dir = aim;
                }
            } else if river.rng.chance(spec.detour_chance) {
                detour = true;
                dir = (dir + if river.rng.chance(50.) { 1 } else { 7 }) % 8;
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
            if !river.allows(grid, cell) {
                if cell == target {
                    break;
                }
                detour = false;
                dir = heading(cell, target, w);
                cell = grid.step(cell, COMPASS[dir]).unwrap();
                continue;
            }
            river.paint(grid, cell, spec.turf_type);
            river.spread(grid, cell, spec.spread_chance);
        }
    }
    Ok(())
}
