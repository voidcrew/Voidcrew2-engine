use super::super::{GenCx, check_cancelled};
use super::emit::{CARDINAL, Grid, Random};
use super::*;

pub(super) fn place(
    grid: &mut Grid,
    ore: &OreSpec,
    params: &GenParams,
    cx: &dyn GenCx,
) -> Result<(), String> {
    let mut rolls = Random::new(params.seed, 8);
    let mut amounts = Random::new(params.seed, 9);
    let mut spread = Random::new(params.seed, 10);
    let mut sources = Vec::new();
    for cell in 0..grid.level.turf.len() {
        if cell % 1024 == 0 {
            check_cancelled(cx)?;
        }
        let Some(profiles) = ore.walls.get(&grid.level.turf[cell]) else {
            continue;
        };
        let profile = &profiles[usize::from(params.band)];
        if !rolls.chance(f32::from(profile.chance)) {
            continue;
        }
        match rolls.pick(&profile.choices).unwrap() {
            OrePick::SpecialTurf(id) => {
                let mined_floor = grid.floor[cell];
                grid.replace(cell, id);
                if mined_floor.is_some() {
                    grid.floor[cell] = mined_floor;
                }
            }
            OrePick::Mineral(id) => {
                grid.mineral[cell] = Some(id);
                grid.amount[cell] = 1 + amounts.below(3) as u8;
                if ore.minerals[&id].spread_chance != 0 {
                    sources.push((cell, id));
                }
            }
        }
    }
    // Seed rolls win. Only original veins spread, one cardinal hop. In a
    // collision the first row-major source wins; no later roll overwrites it.
    for (i, (cell, id)) in sources.into_iter().enumerate() {
        if i % 256 == 0 {
            check_cancelled(cx)?;
        }
        for d in CARDINAL {
            let Some(n) = grid.step(cell, d) else {
                continue;
            };
            if grid.mineral[n].is_none()
                && ore.walls.contains_key(&grid.level.turf[n])
                && spread.chance(f32::from(ore.minerals[&id].spread_chance))
            {
                grid.mineral[n] = Some(id);
                grid.amount[n] = 1 + amounts.below(3) as u8;
            }
        }
    }
    Ok(())
}
