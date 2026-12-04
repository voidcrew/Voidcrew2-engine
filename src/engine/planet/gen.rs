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

pub(crate) struct ClimateJitter {
    jitter_x: u64,
    jitter_y: u64,
}

impl ClimateJitter {
    pub(crate) fn new(seed: u64) -> Self {
        Self {
            jitter_x: noise::stream(seed, 5),
            jitter_y: noise::stream(seed, 6),
        }
    }

    pub(crate) fn sample_cell(
        &self,
        x: i32,
        y: i32,
        sample: &impl Fn(Field, i32, i32) -> f32,
    ) -> [f32; 3] {
        let cell = noise::coordinate(x, y);
        let drift = |seed| noise::draw(seed, cell, (2 * DRIFT + 1) as u64) as i32 - DRIFT;
        let dx = x + drift(self.jitter_x);
        let dy = y + drift(self.jitter_y);
        [
            sample(Field::Heat, dx, dy),
            sample(Field::Humidity, dx, dy),
            sample(Field::Height, x, y),
        ]
    }
}

pub(crate) fn sample_climate(
    width: u16,
    height: u16,
    zoom: f32,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<(Vec<f32>, Vec<f32>, Vec<f32>), String> {
    check_cancelled(cx)?;
    let wide = usize::from(width) * usize::from(height) > CLASSIC_SURFACE_AREA;
    let lattice = Lattice::build(width, height, zoom, seed, wide, cx)?;
    let w = usize::from(width);
    let len = w * usize::from(height);
    let mut heat = filled(len, 0.0f32)?;
    let mut humidity = filled(len, 0.0f32)?;
    let mut height_out = filled(len, 0.0f32)?;
    let jitter = ClimateJitter::new(seed);
    const CHUNK: usize = 1024;
    let chunks: Vec<_> = heat
        .chunks_mut(CHUNK)
        .zip(humidity.chunks_mut(CHUNK))
        .zip(height_out.chunks_mut(CHUNK))
        .map(|((he, hu), hi)| Mutex::new((he, hu, hi)))
        .collect();
    let sample = |field, x, y| lattice.sample(field, x, y);
    cx.par_for(len, CHUNK, &|chunk, range| {
        if cx.cancelled() {
            return;
        }
        let mut output = chunks[chunk].lock().unwrap();
        let (he, hu, hi) = &mut *output;
        for (offset, i) in range.enumerate() {
            let [t, m, h] = jitter.sample_cell((i % w) as i32, (i / w) as i32, &sample);
            he[offset] = t;
            hu[offset] = m;
            hi[offset] = h;
        }
    });
    check_cancelled(cx)?;
    Ok((heat, humidity, height_out))
}

pub(crate) fn fill_cells(
    biomes: &[BiomeSpec],
    width: u16,
    height: u16,
    seed: u64,
    cx: &dyn GenCx,
    classify: impl Fn(usize, i32, i32) -> (u8, u16, bool) + Sync,
) -> Result<LevelResult, String> {
    check_cancelled(cx)?;
    let w = usize::from(width);
    let len = w * usize::from(height);
    let mut level = LevelResult {
        width,
        height,
        turf: filled(len, 0)?,
        area: filled(len, 0)?,
        biome: filled(len, 0)?,
    };
    let picks: Vec<_> = biomes
        .iter()
        .map(|b| {
            (
                WeightedTurfs::new(&b.open),
                (!b.closed.is_empty()).then(|| WeightedTurfs::new(&b.closed)),
            )
        })
        .collect();
    let turf_seed = noise::stream(seed, 7);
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
        let (turfs, areas, biomes_out) = &mut *output;
        for (offset, i) in range.enumerate() {
            let x = (i % w) as i32;
            let y = (i / w) as i32;
            let cell = noise::coordinate(x, y);
            let (area, biome, use_wall) = classify(i, x, y);
            let (open, closed) = &picks[usize::from(biome)];
            let table = if use_wall {
                closed.as_ref().unwrap_or(open)
            } else {
                open
            };
            turfs[offset] = table.pick(turf_seed, cell);
            areas[offset] = area;
            biomes_out[offset] = biome;
        }
    });
    check_cancelled(cx)?;
    Ok(level)
}

fn fill_level(
    spec: &PlanetSpec,
    params: &GenParams,
    cx: &dyn GenCx,
    caves: Option<&CaveMask>,
    sample: impl Fn(Field, i32, i32) -> f32 + Sync,
) -> Result<LevelResult, String> {
    let heat = Bands::new(&spec.heat_shares);
    let cave_heat = Bands::new(&spec.cave_heat_shares);
    let humidity = Bands::new(&spec.humidity_shares);
    let jitter = ClimateJitter::new(params.seed);
    fill_cells(
        &spec.biomes,
        params.width,
        params.height,
        params.seed,
        cx,
        |_, x, y| {
            let [temp, hum, height] = jitter.sample_cell(x, y, &sample);
            let moist = humidity.index(hum);
            let high = height > spec.mountain_height;
            if let Some(mask) = caves.filter(|_| high || spec.overworld.is_empty()) {
                (
                    AREA_CAVE,
                    spec.caves[cave_heat.index(temp)][moist],
                    mask.closed(x as usize, y as usize),
                )
            } else {
                (AREA_SURFACE, spec.overworld[heat.index(temp)][moist], false)
            }
        },
    )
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
