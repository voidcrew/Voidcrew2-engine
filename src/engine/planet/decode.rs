//! Shared structural decoders for planet v2 specs, offline preview JSON, and classic recipe stages.
use super::super::ruins::{self, Candidate, Pool};
use super::{
    BiomePopulation, CaParams, Mineral, OrePick, OreProfile, OreSpec, RiverSpec, Spawn, TypeId,
    Weighted, ZoneBand, emit::Rect, levels::LevelSpec,
};
use std::collections::BTreeMap;

pub(crate) const BIOME_POP_KEYS: &[&str] = &[
    "flora",
    "features",
    "mobs",
    "dangerous",
    "megafauna",
    "flora_chance",
    "feature_chance",
    "mob_chance",
];

pub(crate) const LEVEL_SPEC_KEYS: &[&str] = &[
    "cave_only",
    "initial_closed_chance",
    "rivers",
    "dock_strip_rows",
    "landing_turf",
    "links_down",
    "link_spacing",
    "link_type",
];

pub(crate) const LEVEL_LINK_KEYS: &[&str] = &[
    "links_down",
    "link_spacing",
    "link_type",
    "landing_turf",
];

#[derive(Clone, Copy)]
pub(crate) struct RiverKeys {
    pub turf: &'static str,
    pub nodes: &'static str,
    pub spread: &'static str,
    pub loss: &'static str,
    pub detour: &'static str,
}

impl RiverKeys {
    pub(crate) const V2: Self = Self {
        turf: "turf_type",
        nodes: "node_count",
        spread: "spread_chance",
        loss: "spread_loss",
        detour: "detour_chance",
    };
    pub(crate) const CLASSIC: Self = Self {
        turf: "turf",
        nodes: "nodes",
        spread: "spread",
        loss: "loss",
        detour: "detour",
    };
}

pub(crate) trait SpecReader {
    type Value: Copy;

    fn is_null(&self, v: Self::Value) -> bool;
    fn text(&mut self, v: Self::Value, key: &str) -> Result<String, String>;
    fn number(&mut self, v: Self::Value, key: &str) -> Result<f32, String>;
    fn uint(&mut self, v: Self::Value, key: &str, min: u32, max: u32) -> Result<u32, String>;
    fn flag(&mut self, v: Self::Value, key: &str) -> Result<bool, String>;
    fn list(&mut self, v: Self::Value, key: &str) -> Result<Vec<Self::Value>, String>;
    fn fields(
        &mut self,
        v: Self::Value,
        required: &[&str],
        optional: &[&str],
    ) -> Result<BTreeMap<String, Self::Value>, String>;
    fn entries(&mut self, v: Self::Value, key: &str) -> Result<Vec<(Self::Value, Self::Value)>, String>;
    fn class(&mut self, v: Self::Value, tag: u8, what: &str) -> Result<TypeId, String>;
    fn spawn(
        &mut self,
        v: Self::Value,
        parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
    ) -> Result<Spawn, String>;
    fn ore_pick(&mut self, v: Self::Value) -> Result<OrePick, String>;
    fn biome_ref(&mut self, v: Self::Value) -> Result<TypeId, String> {
        self.class(v, 0x20, "biome")
    }
}

fn array<R: SpecReader, const N: usize>(
    r: &mut R,
    v: R::Value,
    name: &str,
) -> Result<[R::Value; N], String> {
    r.list(v, name)?
        .try_into()
        .map_err(|_| format!("{name} must have {N} entries"))
}

pub(crate) fn decode_weighted<R: SpecReader, T>(
    r: &mut R,
    v: R::Value,
    key: &str,
    mut decode_key: impl FnMut(&mut R, R::Value) -> Result<T, String>,
) -> Result<Weighted<T>, String> {
    let mut out = Vec::new();
    for (k, w) in r.entries(v, key)? {
        let weight = r.uint(w, "weight", 1, u32::MAX)?;
        out.push((decode_key(r, k)?, weight));
    }
    Ok(out)
}

pub(crate) fn decode_ca_array<R: SpecReader>(r: &mut R, v: R::Value) -> Result<CaParams, String> {
    let [closed, iterations, birth, death] = array::<R, 4>(r, v, "ca")?;
    Ok(CaParams {
        initial_closed_chance: r.uint(closed, "ca parameter", 0, 255)? as u8,
        iterations: r.uint(iterations, "ca parameter", 0, 255)? as u8,
        birth_limit: r.uint(birth, "ca parameter", 0, 255)? as u8,
        death_limit: r.uint(death, "ca parameter", 0, 255)? as u8,
    })
}

pub(crate) fn decode_ca_map<R: SpecReader>(r: &mut R, v: R::Value) -> Result<CaParams, String> {
    let f = r.fields(v, &["fill", "iterations", "birth", "death"], &[])?;
    Ok(CaParams {
        initial_closed_chance: r.uint(f["fill"], "ca.fill", 0, 100)? as u8,
        iterations: r.uint(f["iterations"], "ca.iterations", 0, 255)? as u8,
        birth_limit: r.uint(f["birth"], "ca.birth", 0, 255)? as u8,
        death_limit: r.uint(f["death"], "ca.death", 0, 255)? as u8,
    })
}

pub(crate) fn decode_population<R: SpecReader>(
    r: &mut R,
    options: BTreeMap<String, R::Value>,
    parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
) -> Result<BiomePopulation, String> {
    let mut p = BiomePopulation::default();
    for &key in BIOME_POP_KEYS {
        let Some(&value) = options.get(key) else {
            continue;
        };
        match key {
            "flora" => p.flora = decode_weighted(r, value, key, |r, k| r.spawn(k, parents))?,
            "features" => {
                p.features = decode_weighted(r, value, key, |r, k| r.spawn(k, parents))?
            }
            "mobs" => p.mobs = decode_weighted(r, value, key, |r, k| r.spawn(k, parents))?,
            "dangerous" => {
                p.dangerous = decode_weighted(r, value, key, |r, k| r.spawn(k, parents))?
            }
            "megafauna" => {
                p.megafauna = decode_weighted(r, value, key, |r, k| r.class(k, 0x08, "mob"))?
            }
            "flora_chance" => p.flora_chance = r.number(value, key)?,
            "feature_chance" => p.feature_chance = r.number(value, key)?,
            "mob_chance" => p.mob_chance = r.number(value, key)?,
            _ => unreachable!("biome options validated"),
        }
    }
    Ok(p)
}

pub(crate) fn decode_ore_v2<R: SpecReader>(r: &mut R, v: R::Value) -> Result<OreSpec, String> {
    let mut ore = OreSpec::default();
    let f = r.fields(v, &["walls", "minerals"], &[])?;
    for (k, val) in r.entries(f["minerals"], "minerals")? {
        let id = r.class(k, 0x09, "ore object")?;
        let mf = r.fields(val, &["spread_chance", "scan_state"], &[])?;
        ore.minerals.insert(
            id,
            Mineral {
                spread_chance: r.uint(mf["spread_chance"], "spread_chance", 0, 255)? as u8,
                scan_state: r.text(mf["scan_state"], "scan_state")?,
            },
        );
    }
    for (k, val) in r.entries(f["walls"], "walls")? {
        let id = r.class(k, 0x0a, "rock turf")?;
        let rows = array::<R, 3>(r, val, "ore wall profiles")?;
        let mut profiles = std::array::from_fn(|_| OreProfile::default());
        for (p, row) in profiles.iter_mut().zip(rows) {
            let rf = r.fields(row, &["chance", "choices"], &[])?;
            p.chance = r.uint(rf["chance"], "ore chance", 0, 255)? as u8;
            p.choices = decode_weighted(r, rf["choices"], "choices", |r, c| r.ore_pick(c))?;
        }
        ore.walls.insert(id, profiles);
    }
    Ok(ore)
}

pub(crate) fn decode_rivers<R: SpecReader>(
    r: &mut R,
    v: R::Value,
    keys: RiverKeys,
    extra_allowed: &[&str],
) -> Result<RiverSpec, String> {
    let required = [keys.turf, keys.nodes, keys.spread, keys.loss, keys.detour];
    let mut optional = Vec::with_capacity(1 + extra_allowed.len());
    optional.push("biomes");
    optional.extend_from_slice(extra_allowed);
    let f = r.fields(v, &required, &optional)?;
    let turf_type = r.class(f[keys.turf], 0x0a, "river turf")?;
    let node_count = r.uint(f[keys.nodes], keys.nodes, 2, 12)? as u8;
    let spread_chance = r.number(f[keys.spread], keys.spread)?;
    if !(0.0..=40.0).contains(&spread_chance) {
        return Err(format!("{}: expected value in 0..=40", keys.spread));
    }
    let spread_loss = r.number(f[keys.loss], keys.loss)?;
    if !(10.0..=100.0).contains(&spread_loss) {
        return Err(format!("{}: expected value in 10..=100", keys.loss));
    }
    let detour_chance = r.number(f[keys.detour], keys.detour)?;
    if !(0.0..=60.0).contains(&detour_chance) {
        return Err(format!("{}: expected value in 0..=60", keys.detour));
    }
    let biomes = match f.get("biomes").copied() {
        Some(bv) if !r.is_null(bv) => {
            let mut ids = Vec::new();
            for item in r.list(bv, "biomes")? {
                ids.push(r.biome_ref(item)?);
            }
            Some(ids)
        }
        _ => None,
    };
    Ok(RiverSpec {
        turf_type,
        node_count,
        spread_chance,
        spread_loss,
        detour_chance,
        biomes,
    })
}

pub(crate) fn decode_berths<R: SpecReader>(
    r: &mut R,
    v: R::Value,
    allow_name: bool,
    min_size: u32,
) -> Result<Vec<Rect>, String> {
    let optional: &[&str] = if allow_name { &["name"] } else { &[] };
    let mut out = Vec::new();
    for row in r.list(v, "berths")? {
        let f = r.fields(row, &["x", "y", "width", "height"], optional)?;
        let width = r.uint(f["width"], "berth width", min_size, u16::MAX.into())? as u16;
        let height = r.uint(f["height"], "berth height", min_size, u16::MAX.into())? as u16;
        out.push(Rect {
            x: r.uint(f["x"], "berth x", 0, u16::MAX.into())? as u16,
            y: r.uint(f["y"], "berth y", 0, u16::MAX.into())? as u16,
            width,
            height,
        });
    }
    Ok(out)
}

fn decode_ruin_types<R: SpecReader>(
    r: &mut R,
    v: R::Value,
    key: &str,
) -> Result<Vec<TypeId>, String> {
    let mut out = Vec::new();
    for item in r.list(v, key)? {
        out.push(r.class(item, 0x20, "ruin")?);
    }
    Ok(out)
}

pub(crate) fn decode_ruin_entries<R: SpecReader>(
    r: &mut R,
    rows: R::Value,
) -> Result<Vec<Candidate>, String> {
    let mut entries = Vec::new();
    for row in r.list(rows, "templates")? {
        let f = r.fields(
            row,
            &[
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
            &[],
        )?;
        let kind = r.class(f["type"], 0x20, "ruin")?;
        let group = r.text(f["id"], "ruin id")?;
        let width = r.uint(f["width"], "ruin width", 1, u16::MAX.into())? as u16;
        let height = r.uint(f["height"], "ruin height", 1, u16::MAX.into())? as u16;
        let cost = r.number(f["cost"], "cost")?;
        let minerals = r.number(f["mineral_cost"], "mineral_cost")?;
        let weight = r.number(f["weight"], "weight")?;
        let duplicates = r.flag(f["duplicates"], "duplicates")?;
        let forced = r.flag(f["forced"], "forced")?;
        let unpickable = r.flag(f["unpickable"], "unpickable")?;
        let exclude = decode_ruin_types(r, f["exclude"], "exclude")?;
        let linked = decode_ruin_types(r, f["linked"], "linked")?;
        entries.push(Candidate {
            kind,
            group,
            width,
            height,
            cost,
            minerals,
            weight,
            duplicates,
            forced,
            unpickable,
            exclude,
            linked,
        });
    }
    ruins::validate_entries(&entries)?;
    Ok(entries)
}

pub(crate) fn decode_ruin_pool<R: SpecReader>(r: &mut R, v: R::Value) -> Result<Pool, String> {
    let f = r.fields(v, &["budget", "mineral_budget", "templates"], &[])?;
    let pool = Pool {
        budget: r.number(f["budget"], "budget")?,
        minerals: r.number(f["mineral_budget"], "mineral_budget")?,
        entries: decode_ruin_entries(r, f["templates"])?,
    };
    ruins::validate_pool(&pool)?;
    Ok(pool)
}

pub(crate) fn decode_bands_v2<R: SpecReader>(
    r: &mut R,
    bands: &mut [ZoneBand; 3],
    v: R::Value,
) -> Result<(), String> {
    for (band, row) in bands.iter_mut().zip(array::<R, 3>(r, v, "bands")?) {
        let f = r.fields(
            row,
            &[],
            &[
                "mob_chance_mult",
                "mob_upgrade_prob",
                "spawner_budget",
                "anomaly_budget",
                "megafauna_allowed",
                "anomalies",
            ],
        )?;
        for (key, val) in f {
            match key.as_str() {
                "mob_chance_mult" => band.mob_chance_mult = r.number(val, &key)?,
                "mob_upgrade_prob" => band.mob_upgrade_prob = r.number(val, &key)?,
                "spawner_budget" => {
                    band.spawner_budget = r.uint(val, &key, 0, u16::MAX.into())? as u16
                }
                "anomaly_budget" => {
                    band.anomaly_budget = r.uint(val, &key, 0, u16::MAX.into())? as u16
                }
                "megafauna_allowed" => band.megafauna_allowed = r.flag(val, &key)?,
                "anomalies" => {
                    band.anomalies =
                        decode_weighted(r, val, &key, |r, k| r.class(k, 0x09, "anomaly object"))?
                }
                _ => unreachable!("band options validated"),
            }
        }
    }
    Ok(())
}

pub(crate) fn decode_smooth_areas<R: SpecReader>(
    r: &mut R,
    v: R::Value,
) -> Result<[Option<Vec<u8>>; 2], String> {
    let mut out = [None, None];
    for (slot, row) in out.iter_mut().zip(array::<R, 2>(r, v, "smooth_areas")?) {
        if !r.is_null(row) {
            let mut keys = Vec::new();
            for item in r.list(row, "smooth_areas row")? {
                keys.push(r.uint(item, "area key", 0, 1)? as u8);
            }
            *slot = Some(keys);
        }
    }
    Ok(out)
}

pub(crate) fn decode_level_spec_fields<R: SpecReader>(
    r: &mut R,
    settings: &mut LevelSpec,
    fields: &BTreeMap<String, R::Value>,
) -> Result<(), String> {
    const ORDER: &[&str] = &[
        "cave_only",
        "rivers",
        "initial_closed_chance",
        "dock_strip_rows",
        "links_down",
        "link_spacing",
        "link_type",
        "landing_turf",
    ];
    for &key in ORDER {
        let Some(&val) = fields.get(key) else {
            continue;
        };
        match key {
            "cave_only" => settings.cave_only = r.flag(val, key)?,
            "initial_closed_chance" => {
                settings.initial_closed_chance = r.uint(val, key, 0, 100)? as u8
            }
            "rivers" => settings.rivers = r.flag(val, key)?,
            "dock_strip_rows" => {
                settings.dock_strip_rows = Some(r.uint(val, key, 0, u16::MAX.into())? as u16)
            }
            "links_down" => settings.links_down = r.uint(val, key, 1, 64)? as u8,
            "link_spacing" => {
                settings.link_spacing = r.uint(val, key, 1, u16::MAX.into())? as u16
            }
            "landing_turf" if !r.is_null(val) => {
                settings.landing_turf = Some(r.class(val, 0x0a, "landing turf")?)
            }
            "link_type" if !r.is_null(val) => {
                settings.link_type = Some(r.class(val, 0x09, "link object")?)
            }
            "landing_turf" | "link_type" => (),
            _ => unreachable!("validated level_specs key '{key}'"),
        }
    }
    Ok(())
}

pub(crate) fn decode_level_specs<R: SpecReader>(
    r: &mut R,
    target: &mut [LevelSpec; 3],
    v: R::Value,
) -> Result<(), String> {
    let rows = r.list(v, "level_specs")?;
    if rows.len() > target.len() {
        return Err("level_specs accepts at most three surface-first records".into());
    }
    for (settings, row) in target.iter_mut().zip(rows) {
        let fields = r.fields(row, &[], LEVEL_SPEC_KEYS)?;
        decode_level_spec_fields(r, settings, &fields)?;
    }
    Ok(())
}
