//! Offline classic-planet adapter. Painting consumes only the resolved scene below.
//! Coordinates are zero-based from the southwest corner; levels are surface first.
use super::spec::{AREA_CAVE, GenParams, OrePick, PlanetSpecV2, TypeId, emit};
use crate::engine::jobs::{GenCx, NoCx};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod decode;

#[derive(Clone, Debug, Default)]
pub(crate) struct Scene {
    pub levels: Vec<Level>,
    pub worker_hash: u64,
    pub stage_ms: BTreeMap<String, f64>,
    pub effective_seed: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Level {
    pub width: u16,
    pub height: u16,
    pub cells: Vec<Cell>,
    pub looks: Vec<Look>,
    pub ores: Vec<String>,
    pub ruins: Vec<Site>,
    pub docks: Vec<Site>,
    pub markers: Vec<Marker>,
    /// Planned shafts on this level, paired with stairs at the same x,y below.
    pub links: Vec<Link>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Cell {
    pub look: usize,
    pub cave: bool,
    pub river: bool,
    pub ore: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Look {
    pub turf: String,
    pub state: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Site {
    pub name: String,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Marker {
    pub kind: &'static str,
    pub path: String,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Link {
    pub x: u16,
    pub y: u16,
    pub path: String,
}

struct TimedContext {
    seed: u64,
    stages: Mutex<BTreeMap<String, f64>>,
}

impl GenCx for TimedContext {
    fn seed(&self) -> u64 {
        self.seed
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn set_progress(&self, _: u8) {}
    fn par_for(&self, len: usize, chunk: usize, body: &(dyn Fn(usize, Range<usize>) + Sync)) {
        NoCx(self.seed).par_for(len, chunk, body)
    }
    fn record_stage(&self, stage: &'static str, elapsed: Duration) {
        *self.stages.lock().unwrap().entry(stage.into()).or_default() +=
            elapsed.as_secs_f64() * 1000.;
    }
}

pub(crate) fn generate(
    planet: &Value,
    appearances: &Value,
    seed: u64,
    size: u16,
    band: u8,
) -> Result<Scene, String> {
    if !(1..=0xff_ffff).contains(&seed) || !(1..=510).contains(&size) || band > 2 {
        return Err("expected a seed in 1..=16777215, size in 1..=510, and band in 0..=2".into());
    }
    let start = Instant::now();
    let mut paths = decode::Paths::new(appearances);
    let mut spec = paths.decode(&planet["spec"])?;
    let levels: u8 = decode::integer(&planet["levels"], "levels")?;
    if !(1..=3).contains(&levels) {
        return Err("classic planets allow one to three levels".into());
    }
    let docks = decode::docks(&planet["docks"])?;
    spec.wide_docks = docks
        .iter()
        .map(|s| emit::Rect {
            x: s.x,
            y: s.y,
            width: s.width,
            height: s.height,
        })
        .collect();
    let mut params = GenParams {
        seed,
        width: size,
        height: size,
        band,
        levels,
    };
    let mut cx = TimedContext {
        seed,
        stages: Mutex::default(),
    };
    cx.record_stage("read_settings", start.elapsed());
    let started = Instant::now();
    // The game retries only this topology refusal for above-slot-sized stacks.
    let mut attempts = 1;
    let output = loop {
        match emit::generate(&spec, &params, &cx) {
            Ok(output) => break output,
            Err(e)
                if crate::engine::error_codes::code_of(&e)
                    == Some(crate::engine::error_codes::RUINS_ISOLATE)
                    && size > 123
                    && levels > 1
                    && attempts < 64 =>
            {
                params.seed = params.seed % 0xff_ffff + 1;
                cx.seed = params.seed;
                attempts += 1;
            }
            Err(e) => return Err(e),
        }
    };
    cx.record_stage("generation_total", started.elapsed());
    let scene_started = Instant::now();
    let mut levels = output
        .levels
        .into_iter()
        .map(|level| scene_level(level, &spec, &paths, band))
        .collect::<Result<Vec<_>, _>>()?;
    levels[0].docks = docks;
    cx.record_stage("resolve_scene", scene_started.elapsed());
    Ok(Scene {
        levels,
        worker_hash: output.hash,
        stage_ms: cx.stages.into_inner().unwrap(),
        effective_seed: params.seed,
    })
}

fn scene_level(
    generated: emit::GeneratedLevel,
    spec: &PlanetSpecV2,
    paths: &decode::Paths,
    band: u8,
) -> Result<Level, String> {
    let data = &generated.data;
    let xy = |cell: u32| {
        (
            (cell % u32::from(data.width)) as u16,
            (cell / u32::from(data.width)) as u16,
        )
    };
    let column = |name| {
        data.columns
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.bytes.as_slice())
            .ok_or_else(|| format!("missing worker column {name}"))
    };
    let minerals = column("mineralType")?;
    let rivers = column("planet_river")?;
    let plans = &generated.plans;
    let special_ores: BTreeSet<_> = spec
        .ore
        .walls
        .values()
        .flat_map(|profiles| &profiles[usize::from(band)].choices)
        .filter_map(|&(choice, _)| match choice {
            OrePick::SpecialTurf(id) => Some(id),
            _ => None,
        })
        .collect();
    let mut ore_ids = generated.mineral_types.clone();
    let mut special_indices = BTreeMap::new();
    for id in special_ores {
        special_indices.insert(id, ore_ids.len());
        ore_ids.push(id);
    }
    let cells = data
        .cells
        .iter()
        .enumerate()
        .map(|(i, cell)| {
            let mineral = u16::from_le_bytes([minerals[2 * i], minerals[2 * i + 1]]);
            let turf = data.classes[usize::from(cell.class)];
            Cell {
                look: usize::from(cell.look),
                cave: data.area_keys[usize::from(cell.area)] == AREA_CAVE,
                river: rivers[i / 8] & (1 << (i % 8)) != 0,
                ore: usize::from(mineral)
                    .checked_sub(1)
                    .or_else(|| special_indices.get(&turf).copied()),
            }
        })
        .collect();
    let flora: BTreeSet<TypeId> = spec
        .population
        .values()
        .flat_map(|p| &p.flora)
        .filter_map(|&(spawn, _)| {
            use super::spec::Spawn::*;
            match spawn {
                Type(id) | Structure(id) | Spawner(id) | Ladder(id) => Some(id),
                Megafauna => None,
            }
        })
        .collect();
    let mut markers = Vec::new();
    for (kind, entries) in [
        ("feature", &plans.objects),
        ("mob", &plans.mobs),
        ("spawner", &plans.spawners),
        ("megafauna", &plans.megafauna),
        ("anomaly", &plans.anomalies),
    ] {
        for &(cell, id) in entries {
            let (x, y) = xy(cell);
            let kind = if kind == "feature" && flora.contains(&id) {
                "flora"
            } else {
                kind
            };
            markers.push(Marker {
                kind,
                path: paths.name(id).into(),
                x,
                y,
            });
        }
    }
    Ok(Level {
        width: data.width,
        height: data.height,
        cells,
        looks: data
            .looks
            .iter()
            .zip(generated.icon_states)
            .map(|(look, state)| Look {
                turf: paths.name(look.class).into(),
                state,
            })
            .collect(),
        ores: ore_ids.iter().map(|&id| paths.name(id).into()).collect(),
        ruins: plans
            .ruins
            .iter()
            .map(|p| Site {
                name: paths.name(p.kind).into(),
                x: p.rect.x,
                y: p.rect.y,
                width: p.rect.width,
                height: p.rect.height,
            })
            .collect(),
        docks: Vec::new(),
        markers,
        links: plans
            .links
            .iter()
            .map(|&(cell, id)| {
                let (x, y) = xy(cell);
                Link {
                    x,
                    y,
                    path: id
                        .map_or("/obj/structure/stairs/stone", |i| paths.name(i))
                        .into(),
                }
            })
            .collect(),
    })
}
