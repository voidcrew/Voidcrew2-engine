//! VM-facing planet definitions. Workers receive only owned data and class ids.
use super::r#gen;
use super::spec::*;
use crate::engine::bridge::{self as api, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use crate::engine::jobs::{JobHandle, JobSpec, JobStatus};
use crate::runtime::Val;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[path = "bridge_v2.rs"]
pub(crate) mod v2;
pub(crate) use v2::WORKER_ROWS;

#[derive(Default)]
pub(crate) struct Registry(RefCell<Vec<(Recipe, u64)>>);

#[derive(Clone)]
enum Recipe {
    Terrain(Arc<Definition>),
    Full(Arc<PlanetSpecV2>),
}

pub(super) struct Definition {
    pub spec: PlanetSpec,
}

pub(super) struct Output {
    pub definition: Arc<Definition>,
    pub planet: PlanetResult,
    pub counts: BTreeMap<TypeId, usize>,
    pub biomes: BTreeSet<TypeId>,
    cave_tiles: usize,
}

// Every field in the v1 records is required, including an explicitly null deadline.
pub(crate) fn record<const N: usize>(
    cx: &BridgeCx,
    value: Val,
    keys: [&str; N],
) -> Result<[Val; N], String> {
    Ok(record_with_options(cx, value, keys, &[])?.0)
}

type Fields = BTreeMap<String, Val>;

pub(crate) fn record_with_options<const N: usize>(
    cx: &BridgeCx,
    value: Val,
    keys: [&str; N],
    optional: &[&str],
) -> Result<([Val; N], Fields), String> {
    let allowed = [&keys[..], optional].concat();
    let mut fields: Fields = api::spec_fields(cx, value, &allowed)?.into_iter().collect();
    let mut values = [Val::null(); N];
    for (i, name) in keys.iter().enumerate() {
        values[i] = fields
            .remove(*name)
            .ok_or_else(|| format!("missing key '{name}'"))?;
    }
    Ok((values, fields))
}

fn number(value: Val, name: &str) -> Result<f32, String> {
    if value.tag != 0x2a || !value.as_f32().is_finite() {
        return Err(format!("{name} must be a finite number"));
    }
    Ok(value.as_f32())
}

pub(crate) fn uint(value: Val, name: &str, min: u32, max: u32) -> Result<u32, String> {
    let n = f64::from(number(value, name)?);
    if n.fract() != 0.0 || !(f64::from(min)..=f64::from(max)).contains(&n) {
        return Err(format!("{name} must be an integer in {min}..={max}"));
    }
    Ok(n as u32)
}

pub(crate) fn class(cx: &BridgeCx, value: Val, tag: u8, name: &str) -> Result<TypeId, String> {
    if value.tag == tag && cx.frame.world.class_tags.get(value.data as usize) == Some(&tag) {
        Ok(value.data)
    } else {
        Err(format!("expected {name} type path"))
    }
}

fn weights(cx: &BridgeCx, list: Val) -> Result<Vec<(TypeId, u32)>, String> {
    api::assoc_items(cx, list)?
        .into_iter()
        .map(|(k, v)| {
            Ok((
                class(cx, k, 0x0a, "turf")?,
                uint(v, "turf weight", 1, u32::MAX)?,
            ))
        })
        .collect()
}

fn decode_spec(cx: &BridgeCx, value: Val) -> Result<(Recipe, u64), String> {
    let (
        [
            v,
            name,
            mountain,
            zoom,
            heat,
            cave_heat,
            humidity,
            ca,
            biome_list,
            surface,
            caves,
        ],
        extra,
    ) = record_with_options(
        cx,
        value,
        [
            "v",
            "name",
            "mountain_height",
            "perlin_zoom",
            "heat_shares",
            "cave_heat_shares",
            "humidity_shares",
            "ca",
            "biomes",
            "overworld",
            "caves",
        ],
        v2::OPTIONS,
    )?;
    let v = uint(v, "planet spec version", 1, 2)?;
    if v == 1
        && let Some(name) = extra.keys().next()
    {
        return Err(format!("unknown spec key '{name}' for version 1"));
    }
    let name = api::arg_text(cx, &[name], 0).map_err(|_| "name must be text")?;
    let shares = |list, name| -> Result<Vec<f32>, String> {
        api::list_items(cx, list)?
            .into_iter()
            .map(|n| number(n, name))
            .collect()
    };
    let ca: [Val; 4] = api::list_items(cx, ca)?
        .try_into()
        .map_err(|_| "ca must have four entries")?;
    let component = |i: usize| uint(ca[i], "ca parameter", 0, 255).map(|n| n as u8);
    let ca = CaParams {
        initial_closed_chance: component(0)?,
        iterations: component(1)?,
        birth_limit: component(2)?,
        death_limit: component(3)?,
    };
    let mut biomes = Vec::new();
    let mut indices = HashMap::new();
    let mut populations = BTreeMap::new();
    let mut parents = BTreeMap::new();
    for entry in api::list_items(cx, biome_list)? {
        let keys = if v == 2 { v2::BIOME_OPTIONS } else { &[] };
        let ([key, open, closed], options) =
            record_with_options(cx, entry, ["key", "open", "closed"], keys)?;
        let key = class(cx, key, 0x20, "biome")?;
        let i = u16::try_from(biomes.len()).map_err(|_| "too many biomes")?;
        if indices.insert(key, i).is_some() {
            return Err(format!(
                "duplicate biome {}",
                cx.vm.class_paths[key as usize]
            ));
        }
        biomes.push(BiomeSpec {
            key,
            open: weights(cx, open)?,
            closed: weights(cx, closed)?,
        });
        if !options.is_empty() {
            populations.insert(key, v2::population(cx, options, &mut parents)?);
        }
    }
    let matrix = |list, name| -> Result<Vec<Vec<u16>>, String> {
        api::list_items(cx, list)?
            .into_iter()
            .map(|row| {
                api::list_items(cx, row)?
                    .into_iter()
                    .map(|key| {
                        let id = class(cx, key, 0x20, "biome")?;
                        indices.get(&id).copied().ok_or_else(|| {
                            format!(
                                "{name} refers to missing biome {}",
                                cx.vm.class_paths[id as usize]
                            )
                        })
                    })
                    .collect()
            })
            .collect()
    };
    let spec = PlanetSpec {
        v,
        name,
        mountain_height: number(mountain, "mountain_height")?,
        perlin_zoom: number(zoom, "perlin_zoom")?,
        heat_shares: shares(heat, "heat_shares")?,
        cave_heat_shares: shares(cave_heat, "cave_heat_shares")?,
        humidity_shares: shares(humidity, "humidity_shares")?,
        ca,
        overworld: matrix(surface, "overworld")?,
        caves: matrix(caves, "caves")?,
        biomes,
    };
    let (recipe, fingerprint) = if v == 2 {
        let full = v2::parse(cx, spec, extra, populations, parents)?;
        (Recipe::Full(Arc::new(full)), v2::fingerprint(cx, value)?)
    } else {
        r#gen::validate(&spec)?;
        let fingerprint = terrain_fingerprint(&spec);
        (Recipe::Terrain(Arc::new(Definition { spec })), fingerprint)
    };
    Ok((recipe, fingerprint))
}

#[cfg(test)]
pub(crate) fn parse_v2(cx: &BridgeCx, value: Val) -> Result<Arc<PlanetSpecV2>, String> {
    match decode_spec(cx, value)? {
        (Recipe::Full(spec), _) => Ok(spec),
        (Recipe::Terrain(_), _) => Err("expected version 2 planet spec".into()),
    }
}

fn define(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let (recipe, fingerprint) = decode_spec(cx, args[0])?;
    let mut registry = cx.vm.engine.planet.0.borrow_mut();
    if registry.len() >= 0xffffff {
        return Err("planet type handles exhausted".into());
    }
    registry.push((recipe, fingerprint));
    Ok(BridgeOut::Value(Val::num(registry.len() as f32)))
}

fn terrain_fingerprint(spec: &PlanetSpec) -> u64 {
    let mut hash = DefaultHasher::new();
    (
        spec.v,
        &spec.name,
        spec.mountain_height.to_bits(),
        spec.perlin_zoom.to_bits(),
    )
        .hash(&mut hash);
    for row in [
        &spec.heat_shares,
        &spec.cave_heat_shares,
        &spec.humidity_shares,
    ] {
        for n in row {
            n.to_bits().hash(&mut hash);
        }
    }
    (
        &spec.overworld,
        &spec.caves,
        [
            spec.ca.initial_closed_chance,
            spec.ca.iterations,
            spec.ca.birth_limit,
            spec.ca.death_limit,
        ],
    )
        .hash(&mut hash);
    for b in &spec.biomes {
        (b.key, &b.open, &b.closed).hash(&mut hash);
    }
    hash.finish()
}

fn submit(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let id = uint(args[0], "planet type handle", 1, 0xffffff)?;
    let (recipe, fingerprint) = cx
        .vm
        .engine
        .planet
        .0
        .borrow()
        .get(id as usize - 1)
        .cloned()
        .ok_or_else(|| format!("unknown planet type handle {id}"))?;
    let full = matches!(recipe, Recipe::Full(_));
    let optional = if full { &["levels"][..] } else { &[] };
    let ([seed, w, h, band, deadline], extra) = record_with_options(
        cx,
        args[1],
        ["seed", "width", "height", "band", "deadline"],
        optional,
    )?;
    let p = GenParams {
        levels: extra
            .get("levels")
            .map_or(Ok(1), |&v| uint(v, "levels", 1, 3))? as u8,
        seed: u64::from(uint(seed, "seed", 1, 0xffffff)?),
        width: uint(w, "width", 1, 65535)? as u16,
        height: uint(h, "height", 1, 65535)? as u16,
        band: uint(band, "band", 0, 2)? as u8,
    };
    let now = cx.vm.now.get();
    let deadline_tick = if deadline.tag == 0 {
        None
    } else {
        let remaining = f64::from(number(deadline, "deadline")?) - cx.vm.world.time.get();
        Some(now.saturating_add((remaining / f64::from(cx.vm.world.tick_lag.get())).ceil() as u64))
    };
    let mut input = DefaultHasher::new();
    (fingerprint, p.seed, p.width, p.height, p.band).hash(&mut input);
    if p.levels > 1 {
        p.levels.hash(&mut input);
    }
    let spec = JobSpec {
        system: "planet",
        seed: p.seed,
        deadline_tick,
        latency_ticks: None,
        bytes_hint: usize::from(p.width)
            .saturating_mul(usize::from(p.height))
            .saturating_mul(if full { 112 } else { 7 })
            .saturating_mul(usize::from(p.levels)),
        run: Box::new(move |cx| {
            let definition = match recipe {
                Recipe::Full(spec) => return v2::generate(&spec, &p, cx),
                Recipe::Terrain(definition) => definition,
            };
            let planet = r#gen::generate(&definition.spec, &p, cx)?;
            let level = &planet.levels[0];
            let mut counts = BTreeMap::new();
            for &t in &level.turf {
                *counts.entry(t).or_default() += 1;
            }
            let biomes = level
                .biome
                .iter()
                .map(|&i| definition.spec.biomes[usize::from(i)].key)
                .collect();
            let cave_tiles = level.area.iter().filter(|&&a| a == AREA_CAVE).count();
            Ok(Box::new(Output {
                definition,
                planet,
                counts,
                biomes,
                cave_tiles,
            }))
        }),
    };
    let handle = cx
        .vm
        .engine
        .jobs
        .submit_traced(now, spec, input.finish(), |any| {
            any.downcast_ref::<Output>()
                .map(|out| out.planet.hash)
                .or_else(|| any.downcast_ref::<v2::Output>().map(|out| out.hash))
        });
    Ok(BridgeOut::Value(Val::num(handle.map_or(0, |h| h.0) as f32)))
}

pub(crate) fn job(cx: &BridgeCx, value: Val) -> Result<JobHandle, String> {
    let h = JobHandle(uint(value, "job handle", 1, 0xffffff)?);
    if cx.vm.engine.jobs.status(h)? != JobStatus::Done {
        return Err("planet job must be DONE".into());
    }
    Ok(h)
}

fn info(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let h = job(cx, args[0])?;
    if let Ok(value) = cx
        .vm
        .engine
        .jobs
        .with_output(h, |out: &v2::Output| out.info(cx))
    {
        return Ok(value);
    }
    cx.vm.engine.jobs.with_output(h, |out: &Output| {
        let level = &out.planet.levels[0];
        let turfs: Vec<_> = out
            .counts
            .keys()
            .map(|&data| Val { tag: 0x0a, data })
            .collect();
        let biomes: Vec<_> = out
            .biomes
            .iter()
            .map(|&data| Val { tag: 0x20, data })
            .collect();
        BridgeOut::Value(api::make_assoc(
            cx,
            &[
                ("width", Val::num(f32::from(level.width))),
                ("height", Val::num(f32::from(level.height))),
                ("levels", Val::num(1.)),
                ("tiles", Val::num(level.turf.len() as f32)),
                ("cave_tiles", Val::num(out.cave_tiles as f32)),
                ("turf_types", api::make_list(cx, &turfs)),
                ("biomes", api::make_list(cx, &biomes)),
                (
                    "hash",
                    api::make_text(cx, &format!("{:016x}", out.planet.hash)),
                ),
                (
                    "gen_ms",
                    api::make_num(out.planet.gen_micros as f64 / 1000.),
                ),
            ],
        ))
    })
}

fn dump(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let h = job(cx, args[0])?;
    if let Ok(value) = cx
        .vm
        .engine
        .jobs
        .with_output(h, |out: &v2::Output| out.dump(cx))
    {
        return Ok(value);
    }
    cx.vm.engine.jobs.with_output(h, |out: &Output| {
        let mut rows: Vec<_> = out
            .counts
            .iter()
            .map(|(&id, n)| (&cx.vm.class_paths[id as usize], n))
            .collect();
        rows.sort_unstable();
        let text = rows
            .into_iter()
            .map(|(path, n)| format!("{path}\t{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        BridgeOut::Value(api::make_text(cx, &text))
    })
}

const fn entry(name: &'static str, args: u8, call: api::BridgeFn) -> BridgeEntry {
    BridgeEntry {
        name,
        system: "planet",
        min_args: args,
        max_args: args,
        call,
    }
}
pub(crate) fn bridge_entries() -> &'static [BridgeEntry] {
    const ENTRIES: &[BridgeEntry] = &[
        entry("rd_planet_define", 1, define),
        entry("rd_planet_submit", 2, submit),
        entry("rd_planet_image_current", 3, v2::image_current),
        entry("rd_planet_eager_vertical", 3, v2::eager_vertical),
        entry("rd_planet_info", 1, info),
        entry("rd_planet_apply", 7, super::apply::apply),
        entry("rd_planet_dump", 1, dump),
        entry("rd_planet_take", 3, v2::take),
    ];
    ENTRIES
}
