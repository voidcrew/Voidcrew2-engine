use super::super::{GenCx, check_cancelled};
use super::emit::{Grid, Plans, Random};
use super::*;

fn spaced(cell: usize, taken: &[(u32, TypeId)], w: usize, minimum: usize) -> bool {
    taken.iter().all(|&(other, _)| {
        let other = other as usize;
        (cell % w)
            .abs_diff(other % w)
            .max((cell / w).abs_diff(other / w))
            >= minimum
    })
}

struct Population<'a> {
    grid: &'a Grid,
    spec: ClassicView<'a>,
    band: &'a ZoneBand,
    structures: Vec<Option<TypeId>>,
    living: Vec<bool>,
    plans: Plans,
    rolls: Random,
    sites: Random,
}

impl Population<'_> {
    fn open(&self, c: usize) -> bool {
        let g = self.grid;
        !g.ruins[c]
            && !g.river[c]
            && self.spec.biomes[usize::from(g.level.biome[c])]
                .open
                .iter()
                .any(|x| x.0 == g.level.turf[c])
    }

    fn nearby_structure(&self, c: usize, id: TypeId) -> bool {
        let w = usize::from(self.grid.level.width);
        let h = usize::from(self.grid.level.height);
        let (x, y) = (c % w, c / w);
        for yy in y.saturating_sub(7)..=(y + 7).min(h - 1) {
            let row = &self.structures[yy * w + x.saturating_sub(7)..=yy * w + (x + 7).min(w - 1)];
            if row.iter().flatten().any(|s| {
                *s == id
                    || self
                        .spec
                        .structure_parents
                        .get(s)
                        .is_some_and(|parents| parents.contains(&id))
            }) {
                return true;
            }
        }
        false
    }

    fn object(&mut self, c: usize, spawn: Spawn) {
        let id = match spawn {
            Spawn::Structure(id) | Spawn::Spawner(id) | Spawn::Ladder(id) => {
                self.structures[c] = Some(id);
                id
            }
            Spawn::Type(id) => id,
            Spawn::Megafauna => unreachable!("validated object list"),
        };
        self.plans.objects.push((c as u32, id));
    }

    fn area(&mut self, cells: &[usize], cx: &dyn GenCx) -> Result<(), String> {
        let w = usize::from(self.grid.level.width);
        let mut spawners = Vec::new();
        let mut bosses = Vec::new();
        for (i, &c) in cells.iter().enumerate() {
            if i % 512 == 0 {
                check_cancelled(cx)?;
            }
            if !self.open(c) {
                continue;
            }
            let key = self.spec.biomes[usize::from(self.grid.level.biome[c])].key;
            let Some(pop) = self.spec.population.get(&key) else {
                continue;
            };
            let flags = self.grid.flags[c];
            let reserved = flags & NO_RUINS != 0;
            if flags & BLOCK_FLORA_FEATURES == 0 {
                if !pop.flora.is_empty() && self.rolls.chance(pop.flora_chance) {
                    let flora = self.rolls.pick(&pop.flora).unwrap();
                    self.object(c, flora);
                    continue;
                }
                if !pop.features.is_empty() && self.rolls.chance(pop.feature_chance) {
                    let feature = self.rolls.pick(&pop.features).unwrap();
                    match feature {
                        Spawn::Ladder(_) => (),
                        Spawn::Structure(id) | Spawn::Spawner(id)
                            if self.nearby_structure(c, id) =>
                        {
                            ()
                        }
                        Spawn::Spawner(id) => {
                            if !reserved {
                                spawners.push((c, id));
                            }
                            continue;
                        }
                        _ => {
                            self.object(c, feature);
                            continue;
                        }
                    }
                }
            }
            if pop.mobs.is_empty()
                || !self
                    .rolls
                    .chance(pop.mob_chance * self.band.mob_chance_mult)
            {
                continue;
            }
            let mut mob = self.rolls.pick(&pop.mobs).unwrap();
            if mob == Spawn::Megafauna {
                if self.band.megafauna_allowed
                    && !reserved
                    && let Some(id) = self.rolls.pick(&pop.megafauna)
                {
                    bosses.push((c, id));
                    continue;
                }
                for _ in 0..10 {
                    mob = self.rolls.pick(&pop.mobs).unwrap();
                    if mob != Spawn::Megafauna {
                        break;
                    }
                }
                if mob == Spawn::Megafauna {
                    continue;
                }
            }
            if !pop.dangerous.is_empty() && self.rolls.chance(self.band.mob_upgrade_prob) {
                mob = self.rolls.pick(&pop.dangerous).unwrap();
            }
            match mob {
                Spawn::Spawner(id) => {
                    if !reserved {
                        spawners.push((c, id));
                    }
                }
                Spawn::Type(id) | Spawn::Structure(id) => self.plans.mobs.push((c as u32, id)),
                Spawn::Megafauna | Spawn::Ladder(_) => (),
            }
        }
        // Quotas are per area. Check physical separation across the whole level,
        // including the boundary with another area which already spent its quota.
        let mut remaining = self.band.spawner_budget;
        while remaining > 0 && !spawners.is_empty() {
            check_cancelled(cx)?;
            let (c, id) = self.sites.take(&mut spawners);
            if !self.grid.class(c).dense && spaced(c, &self.plans.spawners, w, 24) {
                self.plans.spawners.push((c as u32, id));
                self.structures[c] = Some(id);
                remaining -= 1;
            }
        }
        while !bosses.is_empty() {
            check_cancelled(cx)?;
            let (c, id) = self.sites.take(&mut bosses);
            if !self.grid.class(c).dense {
                self.plans.megafauna.push((c as u32, id));
                self.living[c] = true;
                break;
            }
        }
        if cells.is_empty() || self.band.anomalies.is_empty() {
            return Ok(());
        }
        let mut remaining = self.band.anomaly_budget;
        for attempt in 0..400 + cells.len() {
            if remaining == 0 {
                break;
            }
            if attempt % 256 == 0 {
                check_cancelled(cx)?;
            }
            let c = if attempt < 400 {
                cells[self.sites.below(cells.len() as u64) as usize]
            } else {
                cells[attempt - 400]
            };
            if !self.open(c)
                || self.grid.class(c).dense
                || self.grid.flags[c] & NO_RUINS != 0
                || self.structures[c].is_some()
                || self.living[c]
                || !spaced(c, &self.plans.anomalies, w, 20)
            {
                continue;
            }
            self.plans
                .anomalies
                .push((c as u32, self.sites.pick(&self.band.anomalies).unwrap()));
            remaining -= 1;
        }
        Ok(())
    }
}

pub(crate) fn plan<'a>(
    grid: &Grid,
    spec: impl Into<ClassicView<'a>>,
    params: &GenParams,
    cx: &dyn GenCx,
) -> Result<Plans, String> {
    let spec = spec.into();
    let n = grid.level.turf.len();
    let band = &spec.bands[usize::from(params.band)];
    if spec.population.is_empty() && band.anomalies.is_empty() {
        return Ok(Plans::default());
    }
    let mut area_cells = [vec![], vec![]];
    for (c, &area) in grid.level.area.iter().enumerate() {
        if c % 1024 == 0 {
            check_cancelled(cx)?;
        }
        if !grid.ruins[c] && grid.landings.get(c) != Some(&true) && grid.berth.get(c) != Some(&true) {
            area_cells[usize::from(area)].push(c);
        }
    }
    let mut pop = Population {
        grid,
        spec,
        band,
        structures: vec![None; n],
        living: vec![false; n],
        plans: Plans::default(),
        rolls: Random::new(params.seed, 12),
        sites: Random::new(params.seed, 13),
    };
    for cells in &area_cells {
        pop.area(cells, cx)?;
    }
    // Large surfaces keep a geographically mixed set of spawn sites. The game
    // wakes a separate, much smaller number of mobs from these candidates.
    const LARGE_PLANET_SITES: usize = 256;
    let mobs = &mut pop.plans.mobs;
    if n > 255 * 255 && mobs.len() > LARGE_PLANET_SITES {
        let mut sample = Random::new(params.seed, 14);
        let mut selected: Vec<_> = (0..LARGE_PLANET_SITES).map(|_| sample.take(mobs)).collect();
        selected.sort_unstable_by_key(|&(cell, _)| cell);
        *mobs = selected;
    }
    Ok(pop.plans)
}
