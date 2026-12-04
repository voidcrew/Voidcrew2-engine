use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Instant;

use super::caves::CaveMask;
use super::noise::{self, DRIFT, Field, Lattice};
use super::spec::*;
use super::{GenCx, check_cancelled, filled};

pub(crate) fn validate(spec: &PlanetSpec) -> Result<(), String> {
    if spec.v != 1 {
        return Err(format!("unsupported planet spec version {}", spec.v));
    }
    if !spec.mountain_height.is_finite() {
        return Err("mountain_height must be finite".into());
    }
    if !spec.perlin_zoom.is_finite() || spec.perlin_zoom <= 0.0 {
        return Err("perlin_zoom must be finite and positive".into());
    }
    if spec.ca.initial_closed_chance > 100 {
        return Err("ca.initial_closed_chance must be a percentage in 0..=100".into());
    }
    for (name, shares, count) in [
        ("heat_shares", &spec.heat_shares, 6),
        ("cave_heat_shares", &spec.cave_heat_shares, 4),
        ("humidity_shares", &spec.humidity_shares, 5),
    ] {
        if shares.len() != count || !shares.iter().all(|s| s.is_finite()) {
            return Err(format!("{name} must have {count} finite shares"));
        }
    }
    if spec.overworld.is_empty() && spec.caves.is_empty() {
        return Err("at least one of overworld and caves must have biome rows".into());
    }
    if spec.biomes.len() > usize::from(u16::MAX) + 1 {
        return Err("biomes exceed the u16 index range".into());
    }
    let mut keys = BTreeSet::new();
    for (i, biome) in spec.biomes.iter().enumerate() {
        if !keys.insert(biome.key) {
            return Err(format!("duplicate biome key {} at biomes[{i}]", biome.key));
        }
        if biome.open.is_empty() {
            return Err(format!("biomes[{i}].open is empty"));
        }
        for (name, entries) in [("open", &biome.open), ("closed", &biome.closed)] {
            if entries.iter().any(|&(_, weight)| weight == 0) {
                return Err(format!("biomes[{i}].{name} has a zero turf weight"));
            }
        }
    }
    for (name, matrix, rows) in [("overworld", &spec.overworld, 6), ("caves", &spec.caves, 4)] {
        if matrix.is_empty() {
            continue;
        }
        if matrix.len() != rows {
            return Err(format!("{name} must have {rows} rows"));
        }
        for (y, row) in matrix.iter().enumerate() {
            if row.len() != 5 {
                return Err(format!("{name}[{y}] must have 5 humidity columns"));
            }
            for (x, &i) in row.iter().enumerate() {
                let Some(biome) = spec.biomes.get(usize::from(i)) else {
                    return Err(format!("{name}[{y}][{x}] refers to missing biome {i}"));
                };
                if name == "caves" && biome.closed.is_empty() {
                    return Err(format!(
                        "{name}[{y}][{x}] uses biomes[{i}] with an empty closed turf list"
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(crate) struct Bands {
    count: usize,
    // Empty when DM's equal-width fallback applies.
    cutoffs: Vec<f32>,
}

impl Bands {
    pub(crate) fn new(shares: &[f32]) -> Self {
        let weights = || shares.iter().map(|s| f64::from(s.max(0.0)));
        let total: f64 = weights().sum();
        let mut cutoffs = Vec::new();
        if total > 0.0 {
            let mut sum = 0.0;
            for weight in weights().take(shares.len() - 1) {
                sum += weight;
                cutoffs.push((sum / total) as f32);
            }
        }
        Self {
            count: shares.len(),
            cutoffs,
        }
    }

    pub(crate) fn index(&self, value: f32) -> usize {
        if self.cutoffs.is_empty() {
            return ((value * self.count as f32) as usize).min(self.count - 1);
        }
        // DM assigns equality to the band ending at the cut point.
        self.cutoffs.partition_point(|&cut| cut < value)
    }
}

pub(crate) struct WeightedTurfs(Vec<(u64, TypeId)>);

impl WeightedTurfs {
    pub(crate) fn new(entries: &[(TypeId, u32)]) -> Self {
        let mut sum = 0u64;
        Self(
            entries
                .iter()
                .map(|&(id, weight)| {
                    sum += u64::from(weight);
                    (sum, id)
                })
                .collect(),
        )
    }

    pub(crate) fn pick(&self, seed: u64, cell: u64) -> TypeId {
        let ticket = noise::draw(seed, cell, self.0.last().unwrap().0);
        self.0[self.0.partition_point(|&(end, _)| end <= ticket)].1
    }
}

pub(crate) fn generate(
    spec: &PlanetSpec,
    params: &GenParams,
    cx: &dyn GenCx,
) -> Result<PlanetResult, String> {
    let start = Instant::now();
    check_cancelled(cx)?;
    validate(spec)?;
    if params.levels != 1 {
        return Err("stage-one terrain requires one level".into());
    }
    if params.width == 0 || params.height == 0 {
        return Err("width and height must be positive".into());
    }
    if params.band > 2 {
        return Err("band must be in 0..=2".into());
    }
    cx.set_progress(0);
    let lattice = Lattice::build(
        params.width,
        params.height,
        spec.perlin_zoom,
        params.seed,
        usize::from(params.width) * usize::from(params.height) > CLASSIC_SURFACE_AREA,
        cx,
    )?;
    cx.set_progress(15);
    check_cancelled(cx)?;
    let mask = if spec.caves.is_empty() {
        None
    } else {
        Some(CaveMask::build(
            params.width,
            params.height,
            &spec.ca,
            params.seed,
            cx,
        )?)
    };
    cx.set_progress(55);
    let level = fill_level(spec, params, cx, mask.as_ref(), |field, x, y| {
        lattice.sample(field, x, y)
    })?;
    cx.set_progress(95);
    check_cancelled(cx)?;
    let hash = hash_level(&level);
    check_cancelled(cx)?;
    cx.set_progress(100);
    Ok(PlanetResult {
        levels: vec![level],
        hash,
        gen_micros: start.elapsed().as_micros() as u64,
    })
}

fn fill_level(
    spec: &PlanetSpec,
    params: &GenParams,
    cx: &dyn GenCx,
    caves: Option<&CaveMask>,
    sample: impl Fn(Field, i32, i32) -> f32 + Sync,
) -> Result<LevelResult, String> {
    check_cancelled(cx)?;
    let width = usize::from(params.width);
    let len = width * usize::from(params.height);
    let mut level = LevelResult {
        width: params.width,
        height: params.height,
        turf: filled(len, 0)?,
        area: filled(len, 0)?,
        biome: filled(len, 0)?,
    };
    let heat = Bands::new(&spec.heat_shares);
    let cave_heat = Bands::new(&spec.cave_heat_shares);
    let humidity = Bands::new(&spec.humidity_shares);
    let picks: Vec<_> = spec
        .biomes
        .iter()
        .map(|b| (WeightedTurfs::new(&b.open), WeightedTurfs::new(&b.closed)))
        .collect();
    let jitter_x = noise::stream(params.seed, 5);
    let jitter_y = noise::stream(params.seed, 6);
    let turf_seed = noise::stream(params.seed, 7);
    const CHUNK: usize = 1024;
    // Each chunk owns disjoint output slices. The per-chunk lock lends those
    // slices to the runner's shared Fn callback once, in any scheduling order.
    let chunks: Vec<_> = level
        .turf
        .chunks_mut(CHUNK)
        .zip(level.area.chunks_mut(CHUNK))
        .zip(level.biome.chunks_mut(CHUNK))
        .map(|((t, a), b)| Mutex::new((t, a, b)))
        .collect();
    cx.par_for(len, CHUNK, &|chunk, range| {
        if cx.cancelled() {
            return;
        }
        let mut output = chunks[chunk].lock().unwrap();
        let (turfs, areas, biomes) = &mut *output;
        for (offset, i) in range.enumerate() {
            let x = (i % width) as i32;
            let y = (i / width) as i32;
            let cell = noise::coordinate(x, y);
            let drift = |seed| noise::draw(seed, cell, (2 * DRIFT + 1) as u64) as i32 - DRIFT;
            let dx = x + drift(jitter_x);
            let dy = y + drift(jitter_y);
            let temp = sample(Field::Heat, dx, dy);
            let moist = humidity.index(sample(Field::Humidity, dx, dy));
            let high = sample(Field::Height, x, y) > spec.mountain_height;
            let (area, biome, use_wall) =
                if let Some(mask) = caves.filter(|_| high || spec.overworld.is_empty()) {
                    (
                        AREA_CAVE,
                        spec.caves[cave_heat.index(temp)][moist],
                        mask.closed(x as usize, y as usize),
                    )
                } else {
                    (AREA_SURFACE, spec.overworld[heat.index(temp)][moist], false)
                };
            let (open, closed) = &picks[usize::from(biome)];
            turfs[offset] = if use_wall { closed } else { open }.pick(turf_seed, cell);
            areas[offset] = area;
            biomes[offset] = biome;
        }
    });
    check_cancelled(cx)?;
    Ok(level)
}

/// FNV-1a-64 over width, height, then the turf, area and biome columns in
/// row-major order. Integers use their declared widths and little-endian bytes.
pub(crate) fn hash_level(level: &LevelResult) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut feed = |byte| hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    for value in [level.width, level.height] {
        value.to_le_bytes().into_iter().for_each(&mut feed);
    }
    for value in &level.turf {
        value.to_le_bytes().into_iter().for_each(&mut feed);
    }
    level.area.iter().copied().for_each(&mut feed);
    for value in &level.biome {
        value.to_le_bytes().into_iter().for_each(&mut feed);
    }
    hash
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
