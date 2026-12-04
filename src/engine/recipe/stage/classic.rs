//! Classic planet stages: thin wrappers over src/engine/planet/ with zero duplicated algorithms.
use super::super::{
    doc::{Grid as GridRef, Names, Node, Recipe, index},
    expr::{Cell, Expr, Scope},
    seam::*,
};
use super::{core::expression, rows::cells};
use crate::engine::{
    jobs::GenCx,
    planet::{
        caves::CaveMask,
        r#gen::{Bands, WeightedTurfs},
        noise::{self, DRIFT, Field, Lattice},
        ruins::{self, Candidate, Placement, Pool},
        spec::{
            AREA_CAVE, AREA_SURFACE, BiomePopulation, BiomeSpec, CLASSIC_SURFACE_AREA, CaParams,
            GenParams, LevelResult, Mineral, NO_RUINS, OrePick, OreProfile, OreSpec, PlanetSpec,
            PlanetSpecV2, RiverSpec, Spawn, TileClass, TypeId, ZoneBand,
            emit::{Grid as ClassicGrid, Plans, Rect},
            levels::{self, LevelSpec},
            ore, populate, rivers,
        },
    },
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Mutex;
use std::time::Instant;

pub(crate) fn level_seed(seed: u64, depth: Level) -> u64 {
    if depth == 0 {
        seed
    } else {
        noise::stream(seed, 80 + u64::from(depth))
    }
}

pub(crate) struct ClassicContext {
    pub spec: PlanetSpecV2,
    pub ruin_templates: BTreeMap<usize, Vec<Candidate>>,
    pub turf_kinds: Vec<BTreeMap<TypeId, Kind>>,
}

impl fmt::Debug for ClassicContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassicContext")
            .field("biomes", &self.spec.terrain.biomes.len())
            .field("classes", &self.spec.tile_classes.len())
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ClassicLevelState {
    pub grid: Option<ClassicGrid>,
    pub placements: Vec<Placement>,
    pub ruin_plan_micros: u64,
    pub links: Vec<(u32, Option<TypeId>)>,
    pub plans: Option<Plans>,
    pub has_scatter: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ClassicState {
    pub levels: Vec<ClassicLevelState>,
}

impl ClassicState {
    pub(crate) fn new(levels: usize) -> Self {
        Self {
            levels: vec![ClassicLevelState::default(); levels],
        }
    }
}

fn lookup_path(paths: &BTreeMap<String, (u8, TypeId)>, name: &str, tag: u8, what: &str) -> Result<TypeId, String> {
    paths
        .get(name)
        .and_then(|&(actual, id)| (actual == tag).then_some(id))
        .ok_or_else(|| format!("palette.{name}: expected {what} type path"))
}

fn lookup_movable(paths: &BTreeMap<String, (u8, TypeId)>, name: &str) -> Result<TypeId, String> {
    paths
        .get(name)
        .and_then(|&(actual, id)| matches!(actual, 8 | 9).then_some(id))
        .ok_or_else(|| format!("palette.{name}: expected obj or mob type path"))
}

fn eval_scalar(expr: &Expr, names: &Names, band: u8) -> f32 {
    let params: Vec<f32> = names.defaults.iter().map(|p| p[band as usize]).collect();
    let layers = Layers::new(names, 1, 1);
    let env = Env {
        names,
        w: 1,
        h: 1,
        band,
        seed: 1,
        stream: 0,
        params: &params,
    };
    expr.eval(&Cell::new(&layers, &env, 0, 1, 1))
}

fn compile_chance_mult(raw: &Node, names: &Names) -> Result<Expr, String> {
    let text = match raw {
        Node::Num(_) => raw.num()?.to_string(),
        Node::Text(s) => s.replace("biome.mobs.chance", "1"),
        _ => return Err("chance: expected expression".into()),
    };
    let expr = Expr::compile(
        &text,
        names,
        &Scope {
            level: None,
            locals: &[],
        },
    )
    .map_err(|e| format!("chance: {e}"))?;
    if !expr.is_stage_condition() {
        return Err("chance: expected scalar expression over params/band".into());
    }
    Ok(expr)
}

fn parse_ore_doc(
    stage: &Node,
    paths: &BTreeMap<String, (u8, TypeId)>,
    mineral_scans: &BTreeMap<TypeId, String>,
) -> Result<OreSpec, String> {
    let chance_nodes = stage.items("chance")?;
    if chance_nodes.len() != 3 {
        return Err("ore.chance: expected three band values".into());
    }
    let mut chances = [0u8; 3];
    for (i, n) in chance_nodes.iter().enumerate() {
        chances[i] = n.integer(100)? as u8;
    }
    let mut profile_order = Vec::new();
    let mut profile_weights: BTreeMap<String, [u32; 3]> = BTreeMap::new();
    let mut ore_spec = OreSpec::default();
    for (name, v) in stage.req("profile")?.entries()? {
        let id = lookup_path(paths, name, 9, "ore object")?;
        let arr = v.list()?;
        if arr.len() != 3 {
            return Err(format!("ore.profile.{name}: expected three band weights"));
        }
        let w = [
            arr[0].integer(u32::MAX)?,
            arr[1].integer(u32::MAX)?,
            arr[2].integer(u32::MAX)?,
        ];
        profile_order.push(name.clone());
        profile_weights.insert(name.clone(), w);
        ore_spec.minerals.entry(id).or_insert_with(|| Mineral {
            spread_chance: 0,
            scan_state: mineral_scans.get(&id).cloned().unwrap_or_default(),
        });
    }
    for (name, v) in stage.req("spread")?.entries()? {
        let id = lookup_path(paths, name, 9, "ore object")?;
        let spread = v.integer(100)? as u8;
        let entry = ore_spec.minerals.entry(id).or_insert_with(|| Mineral {
            spread_chance: 0,
            scan_state: mineral_scans.get(&id).cloned().unwrap_or_default(),
        });
        entry.spread_chance = spread;
    }
    if let Some(scans) = stage.get("scan_state") {
        for (name, v) in scans.entries()? {
            let id = lookup_path(paths, name, 9, "ore object")?;
            let state = v.text()?.to_owned();
            ore_spec
                .minerals
                .entry(id)
                .or_insert_with(|| Mineral {
                    spread_chance: 0,
                    scan_state: String::new(),
                })
                .scan_state = state;
        }
    }
    for (wall_name, cfg) in stage.req("walls")?.entries()? {
        let wall_id = lookup_path(paths, wall_name, 10, "ore rock turf")?;
        let mut profiles: [OreProfile; 3] = std::array::from_fn(|b| OreProfile {
            chance: chances[b],
            choices: Vec::new(),
        });
        if let Some(explicit) = cfg.get("choices") {
            let bands = explicit.list()?;
            if bands.len() != 3 {
                return Err(format!("ore.walls.{wall_name}.choices: expected 3 bands"));
            }
            for (b, row) in bands.iter().enumerate() {
                for pair in row.list()? {
                    let [item, weight] = pair.list()? else {
                        return Err("expected [type, weight]".into());
                    };
                    let item = item.text()?;
                    let weight = weight.integer(u32::MAX)?;
                    if weight == 0 {
                        continue;
                    }
                    let &(tag, id) = paths
                        .get(item)
                        .ok_or_else(|| format!("missing palette entry '{item}'"))?;
                    let pick = match tag {
                        10 => OrePick::SpecialTurf(id),
                        9 => {
                            ore_spec.minerals.entry(id).or_insert_with(|| Mineral {
                                spread_chance: 0,
                                scan_state: mineral_scans.get(&id).cloned().unwrap_or_default(),
                            });
                            OrePick::Mineral(id)
                        }
                        _ => return Err(format!("ore choice '{item}': expected turf or ore obj")),
                    };
                    profiles[b].choices.push((pick, weight));
                }
            }
        } else {
            let mut specials_order = Vec::new();
            let mut specials_weights = BTreeMap::new();
            for pair in cfg.items("specials")? {
                let [item, weight] = pair.list()? else {
                    return Err(format!("ore.walls.{wall_name}.specials: expected [turf, weight]"));
                };
                let item = item.text()?;
                let weight = weight.integer(u32::MAX)?;
                if weight == 0 {
                    continue;
                }
                let id = lookup_path(paths, item, 10, "special ore turf")?;
                specials_order.push(item.to_owned());
                specials_weights.insert(item.to_owned(), (id, weight));
            }
            if let Some(order) = cfg.get("order") {
                for item in order.list()? {
                    let name = item.text()?;
                    if let Some(w) = profile_weights.get(name) {
                        let id = lookup_path(paths, name, 9, "ore object")?;
                        for b in 0..3 {
                            if w[b] > 0 {
                                profiles[b].choices.push((OrePick::Mineral(id), w[b]));
                            }
                        }
                    } else if let Some(&(id, w)) = specials_weights.get(name) {
                        for profile in &mut profiles {
                            profile.choices.push((OrePick::SpecialTurf(id), w));
                        }
                    } else {
                        return Err(format!(
                            "ore.walls.{wall_name}.order: unknown ore or special '{name}'"
                        ));
                    }
                }
            } else {
                for name in &profile_order {
                    let id = lookup_path(paths, name, 9, "ore object")?;
                    let w = profile_weights[name];
                    for b in 0..3 {
                        if w[b] > 0 {
                            profiles[b].choices.push((OrePick::Mineral(id), w[b]));
                        }
                    }
                }
                for name in &specials_order {
                    let (id, w) = specials_weights[name];
                    for profile in &mut profiles {
                        profile.choices.push((OrePick::SpecialTurf(id), w));
                    }
                }
            }
        }
        ore_spec.walls.insert(wall_id, profiles);
    }
    Ok(ore_spec)
}

fn parse_river_doc(
    stage: &Node,
    paths: &BTreeMap<String, (u8, TypeId)>,
    biome_keys: &BTreeMap<String, TypeId>,
) -> Result<RiverSpec, String> {
    let turf_type = lookup_path(paths, stage.named("turf")?, 10, "river turf")?;
    let node_count = stage.req("nodes")?.integer(u8::MAX.into())? as u8;
    let spread_chance = stage.number("spread")?;
    let spread_loss = stage.number("loss")?;
    let detour_chance = stage.number("detour")?;
    let biomes = match stage.get("biomes") {
        None | Some(Node::Null) => None,
        Some(v) => {
            let mut ids = Vec::new();
            for item in v.list()? {
                let s = item.text()?;
                if let Some(&id) = biome_keys.get(s) {
                    ids.push(id);
                } else {
                    ids.push(lookup_path(paths, s, 32, "biome")?);
                }
            }
            Some(ids)
        }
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

fn same_rivers(a: &RiverSpec, b: &RiverSpec) -> bool {
    a.turf_type == b.turf_type
        && a.node_count == b.node_count
        && a.spread_chance.to_bits() == b.spread_chance.to_bits()
        && a.spread_loss.to_bits() == b.spread_loss.to_bits()
        && a.detour_chance.to_bits() == b.detour_chance.to_bits()
        && a.biomes == b.biomes
}

fn same_bands(a: &[ZoneBand; 3], b: &[ZoneBand; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        x.mob_chance_mult.to_bits() == y.mob_chance_mult.to_bits()
            && x.mob_upgrade_prob.to_bits() == y.mob_upgrade_prob.to_bits()
            && x.spawner_budget == y.spawner_budget
            && x.anomaly_budget == y.anomaly_budget
            && x.megafauna_allowed == y.megafauna_allowed
            && x.anomalies == y.anomalies
    })
}

fn parse_berths(stage: &Node) -> Result<Vec<Rect>, String> {
    let Some(v) = stage.get("berths") else {
        return Ok(vec![]);
    };
    let mut rects = Vec::new();
    for row in v.list()? {
        row.keys(&["x", "y", "width", "height", "name"])?;
        let width = row.req("width")?.integer(u16::MAX.into())? as u16;
        let height = row.req("height")?.integer(u16::MAX.into())? as u16;
        if width == 0 || height == 0 {
            return Err("berths: width and height must be positive".into());
        }
        rects.push(Rect {
            x: row.req("x")?.integer(u16::MAX.into())? as u16,
            y: row.req("y")?.integer(u16::MAX.into())? as u16,
            width,
            height,
        });
    }
    Ok(rects)
}

fn parse_ruin_templates(
    stage: &Node,
    paths: &BTreeMap<String, (u8, TypeId)>,
) -> Result<Vec<Candidate>, String> {
    let Some(rows) = stage.get("templates") else {
        return Ok(vec![]);
    };
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    let parse_types = |node: &Node| -> Result<Vec<TypeId>, String> {
        node.list()?
            .iter()
            .map(|v| lookup_path(paths, v.text()?, 32, "ruin"))
            .collect()
    };
    let nonneg = |n: &Node, key: &str| -> Result<f32, String> {
        let v = n.num().map_err(|e| format!("{key}: {e}"))?;
        if v >= 0. && v.is_finite() {
            Ok(v)
        } else {
            Err(format!("{key}: negative or nonfinite ruin parameter"))
        }
    };
    for row in rows.list()? {
        row.keys(&[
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
        ])?;
        let kind = lookup_path(paths, row.named("type")?, 32, "ruin")?;
        if !seen.insert(kind) {
            return Err("duplicate ruin template type".into());
        }
        let width = row.req("width")?.integer(65535)? as u16;
        let height = row.req("height")?.integer(65535)? as u16;
        if width == 0 || height == 0 {
            return Err("ruin width and height must be in 1..=65535".into());
        }
        entries.push(Candidate {
            kind,
            group: row.named("id")?.to_owned(),
            width,
            height,
            cost: nonneg(row.req("cost")?, "cost")?,
            minerals: nonneg(row.req("mineral_cost")?, "mineral_cost")?,
            weight: nonneg(row.req("weight")?, "weight")?,
            duplicates: row.req("duplicates")?.integer(1)? != 0,
            forced: row.req("forced")?.integer(1)? != 0,
            unpickable: row.req("unpickable")?.integer(1)? != 0,
            exclude: parse_types(row.req("exclude")?)?,
            linked: parse_types(row.req("linked")?)?,
        });
    }
    if entries
        .iter()
        .flat_map(|c| &c.linked)
        .any(|t| !seen.contains(t))
    {
        return Err("linked template missing from the single-level pool".into());
    }
    Ok(entries)
}

fn parse_classic_bands(
    stage: &Node,
    names: &Names,
    paths: &BTreeMap<String, (u8, TypeId)>,
) -> Result<[ZoneBand; 3], String> {
    let mult_expr = compile_chance_mult(stage.req("chance")?, names)?;
    let upgrade = stage.req("upgrade")?;
    let upgrade_expr = expression(
        upgrade.req("chance")?,
        names,
        &Scope {
            level: None,
            locals: &[],
        },
        "upgrade.chance",
    )?;
    if !upgrade_expr.is_stage_condition() {
        return Err("upgrade.chance: expected scalar expression over params/band".into());
    }
    let mega_bands: Vec<u8> = stage
        .req("megafauna")?
        .items("bands")?
        .iter()
        .map(|v| Ok(v.integer(2)? as u8))
        .collect::<Result<_, String>>()?;
    let spawner_budgets = stage.req("spawners")?.items("budget")?;
    if spawner_budgets.len() != 3 {
        return Err("spawners.budget: expected 3 band values".into());
    }
    let anomalies_node = stage.req("anomalies")?;
    let anomaly_budgets = anomalies_node.items("budget")?;
    if anomaly_budgets.len() != 3 {
        return Err("anomalies.budget: expected 3 band values".into());
    }
    let mut anomalies = Vec::new();
    for pair in anomalies_node.items("list")? {
        let [item, weight] = pair.list()? else {
            return Err("anomalies.list: expected [path, weight]".into());
        };
        let w = weight.integer(u32::MAX)?;
        if w == 0 {
            return Err("anomalies.list: weight must be positive".into());
        }
        anomalies.push((lookup_path(paths, item.text()?, 9, "anomaly object")?, w));
    }
    let mut bands = Vec::with_capacity(3);
    for b in 0..3u8 {
        bands.push(ZoneBand {
            mob_chance_mult: eval_scalar(&mult_expr, names, b),
            mob_upgrade_prob: eval_scalar(&upgrade_expr, names, b),
            spawner_budget: spawner_budgets[usize::from(b)].integer(u16::MAX.into())? as u16,
            anomaly_budget: anomaly_budgets[usize::from(b)].integer(u16::MAX.into())? as u16,
            megafauna_allowed: mega_bands.contains(&b),
            anomalies: anomalies.clone(),
        });
    }
    Ok(bands.try_into().ok().unwrap())
}

fn parse_level_links(
    stage: &Node,
    names: &Names,
    paths: &BTreeMap<String, (u8, TypeId)>,
    defaults: &[LevelSpec; 3],
) -> Result<[LevelSpec; 3], String> {
    let mut specs = defaults.clone();
    let rows = stage.items("levels")?;
    if rows.len() > 3 {
        return Err("level_links.levels: at most 3 levels supported".into());
    }
    for row in rows {
        let depth = usize::from(names.level(row.named("level")?)?);
        if depth >= 3 {
            return Err("level_links: depth exceeds 3".into());
        }
        if let Some(v) = row.get("links_down") {
            specs[depth].links_down = v.integer(64)? as u8;
        }
        if let Some(v) = row.get("link_spacing") {
            specs[depth].link_spacing = v.integer(u16::MAX.into())? as u16;
        }
        if let Some(v) = row.get("link_type")
            && !matches!(v, Node::Null)
        {
            specs[depth].link_type = Some(lookup_path(paths, v.text()?, 9, "link object")?);
        }
        if let Some(v) = row.get("landing_turf")
            && !matches!(v, Node::Null)
        {
            specs[depth].landing_turf = Some(lookup_path(paths, v.text()?, 10, "landing turf")?);
        }
    }
    Ok(specs)
}

impl ClassicContext {
    pub(crate) fn is_classic_doc(doc: &Node) -> bool {
        doc.get("stages")
            .and_then(|s| s.list().ok())
            .is_some_and(|stages| {
                stages.iter().any(|s| {
                    let kind = s.get("stage").and_then(|k| k.text().ok());
                    matches!(
                        kind,
                        Some(
                            "terrain"
                                | "classic_climate"
                                | "ore"
                                | "rivers"
                                | "ruins"
                                | "dock_strip"
                                | "level_links"
                        )
                    ) || (kind == Some("scatter") && s.get("rolls").is_some())
                        || (kind == Some("fauna")
                            && s.get("mode").and_then(|v| v.text().ok()) == Some("classic"))
                })
            })
    }

    pub(crate) fn build(
        doc: &Node,
        recipe: &Recipe,
        paths: &BTreeMap<String, (u8, TypeId)>,
        tile_classes: BTreeMap<TypeId, TileClass>,
        smooth_areas: [Option<Vec<u8>>; 2],
        mineral_scans: BTreeMap<TypeId, String>,
        classify_spawn: &mut dyn FnMut(TypeId, &mut BTreeMap<TypeId, Vec<TypeId>>) -> Spawn,
    ) -> Result<Self, String> {
        let mut biomes = Vec::with_capacity(recipe.classic_biomes.len());
        let mut biome_keys = BTreeMap::new();
        let mut population = BTreeMap::new();
        let mut structure_parents = BTreeMap::new();
        let mut seen_keys = BTreeSet::new();
        for b in &recipe.classic_biomes {
            let key = lookup_path(paths, &b.key, 32, "biome")?;
            if !seen_keys.insert(key) {
                return Err(format!("duplicate biome key '{}'", b.key));
            }
            biome_keys.insert(b.name.clone(), key);
            let open = b
                .open
                .iter()
                .map(|(s, w)| Ok((lookup_path(paths, s, 10, "turf")?, *w)))
                .collect::<Result<Vec<_>, String>>()?;
            let closed = b
                .closed
                .iter()
                .map(|(s, w)| Ok((lookup_path(paths, s, 10, "turf")?, *w)))
                .collect::<Result<Vec<_>, String>>()?;
            biomes.push(BiomeSpec { key, open, closed });

            let mut decode_spawns = |entries: &[(String, u32)], allow_boss: bool| -> Result<Vec<(Spawn, u32)>, String> {
                entries
                    .iter()
                    .map(|(s, w)| {
                        if allow_boss && s == "megafauna" {
                            return Ok((Spawn::Megafauna, *w));
                        }
                        let id = lookup_movable(paths, s)?;
                        Ok((classify_spawn(id, &mut structure_parents), *w))
                    })
                    .collect()
            };
            let pop = BiomePopulation {
                flora: decode_spawns(&b.flora, false)?,
                features: decode_spawns(&b.features, false)?,
                mobs: decode_spawns(&b.mobs, true)?,
                dangerous: decode_spawns(&b.dangerous, false)?,
                megafauna: b
                    .megafauna
                    .iter()
                    .map(|(s, w)| Ok((lookup_path(paths, s, 8, "mob")?, *w)))
                    .collect::<Result<Vec<_>, String>>()?,
                flora_chance: b.flora_chance,
                feature_chance: b.feature_chance,
                mob_chance: b.mob_chance,
            };
            population.insert(key, pop);
        }

        let terrain = PlanetSpec {
            v: 1,
            name: recipe.name.clone(),
            mountain_height: 0.5,
            perlin_zoom: 65.,
            heat_shares: vec![20.; 6],
            cave_heat_shares: vec![25.; 4],
            humidity_shares: vec![20.; 5],
            ca: CaParams {
                initial_closed_chance: 45,
                iterations: 20,
                birth_limit: 4,
                death_limit: 3,
            },
            biomes,
            overworld: vec![],
            caves: vec![],
        };
        let default_level_specs = levels::defaults(&terrain);
        let default_bands = std::array::from_fn(|i| ZoneBand {
            mob_chance_mult: [1., 1.3, 1.6][i],
            mob_upgrade_prob: [0., 20., 40.][i],
            spawner_budget: 3,
            anomaly_budget: 1 + i as u16,
            megafauna_allowed: i != 0,
            anomalies: vec![],
        });
        let mut spec = PlanetSpecV2 {
            terrain,
            ruins: Pool::default(),
            level_specs: default_level_specs.clone(),
            population,
            ore: OreSpec::default(),
            rivers: None,
            tile_classes,
            bands: default_bands,
            dock_strip_rows: 0,
            wide_docks: Vec::new(),
            structure_parents,
            smooth_areas,
        };
        let mut first_ore: Option<OreSpec> = None;
        let mut first_rivers: Option<RiverSpec> = None;
        let mut first_bands: Option<[ZoneBand; 3]> = None;
        let mut first_links: Option<[LevelSpec; 3]> = None;
        let mut ruin_templates: BTreeMap<usize, Vec<Candidate>> = BTreeMap::new();
        let mut link_stages = Vec::new();

        for (i, stage) in doc.items("stages")?.iter().enumerate() {
            match stage.named("stage")? {
                "terrain" => {
                    if spec.terrain.biomes.is_empty() {
                        return Err(format!(
                            "stage {} (terrain): non-empty biomes section is required",
                            i + 1
                        ));
                    }
                }
                "ore" => {
                    let parsed = parse_ore_doc(stage, paths, &mineral_scans)
                        .map_err(|e| format!("stage {} (ore): {e}", i + 1))?;
                    spec.validate_ore(&parsed)
                        .map_err(|e| format!("stage {} (ore): {e}", i + 1))?;
                    if let Some(prev) = &first_ore {
                        if prev != &parsed {
                            return Err(format!(
                                "stage {} (ore): conflicting ore stages are not supported",
                                i + 1
                            ));
                        }
                    } else {
                        first_ore = Some(parsed);
                    }
                }
                "rivers" => {
                    let parsed = parse_river_doc(stage, paths, &biome_keys)
                        .map_err(|e| format!("stage {} (rivers): {e}", i + 1))?;
                    spec.validate_rivers(&parsed)
                        .map_err(|e| format!("stage {} (rivers): {e}", i + 1))?;
                    if let Some(prev) = &first_rivers {
                        if !same_rivers(prev, &parsed) {
                            return Err(format!(
                                "stage {} (rivers): conflicting rivers stages are not supported",
                                i + 1
                            ));
                        }
                    } else {
                        first_rivers = Some(parsed);
                    }
                }
                "dock_strip" => {
                    let rows = stage
                        .req("rows")?
                        .integer(u16::MAX.into())
                        .map_err(|e| format!("stage {} (dock_strip): {e}", i + 1))?
                        as u16;
                    if spec.dock_strip_rows == 0 {
                        spec.dock_strip_rows = rows;
                    }
                    let berths = parse_berths(stage)
                        .map_err(|e| format!("stage {} (dock_strip): {e}", i + 1))?;
                    if !berths.is_empty() && spec.wide_docks.is_empty() {
                        spec.wide_docks = berths;
                    }
                }
                "fauna" if stage.get("mode").and_then(|v| v.text().ok()) == Some("classic") => {
                    let parsed = parse_classic_bands(stage, &recipe.names, paths)
                        .map_err(|e| format!("stage {} (fauna): {e}", i + 1))?;
                    spec.validate_bands(&parsed)
                        .map_err(|e| format!("stage {} (fauna): {e}", i + 1))?;
                    if let Some(prev) = &first_bands {
                        if !same_bands(prev, &parsed) {
                            return Err(format!(
                                "stage {} (fauna): conflicting classic fauna band settings are not supported",
                                i + 1
                            ));
                        }
                    } else {
                        first_bands = Some(parsed);
                    }
                }
                "ruins" => {
                    let entries = parse_ruin_templates(stage, paths)
                        .map_err(|e| format!("stage {} (ruins): {e}", i + 1))?;
                    ruin_templates.insert(i, entries);
                }
                "level_links" => {
                    link_stages.push((i, stage));
                }
                _ => (),
            }
        }
        if let Some(ore) = first_ore {
            spec.ore = ore;
        }
        spec.rivers = first_rivers;
        if let Some(bands) = first_bands {
            spec.bands = bands;
        }
        for (i, stage) in link_stages {
            if !(2..=3).contains(&recipe.names.levels.len()) {
                return Err(format!(
                    "stage {} (level_links): level_links requires 2 or 3 levels",
                    i + 1
                ));
            }
            let parsed = parse_level_links(stage, &recipe.names, paths, &default_level_specs)
                .map_err(|e| format!("stage {} (level_links): {e}", i + 1))?;
            spec.validate_level_specs(&parsed)
                .map_err(|e| format!("stage {} (level_links): {e}", i + 1))?;
            if let Some(prev) = &first_links {
                if prev != &parsed {
                    return Err(format!(
                        "stage {} (level_links): conflicting level_links stages are not supported",
                        i + 1
                    ));
                }
            } else {
                first_links = Some(parsed);
            }
        }
        if let Some(links) = first_links {
            spec.level_specs = links;
        }
        spec.validate()?;

        let mut turf_kinds = Vec::with_capacity(recipe.names.levels.len());
        for kinds in &recipe.names.kinds {
            let mut map = BTreeMap::new();
            for (i, name) in kinds.iter().enumerate() {
                if let Some(&(10, id)) = paths.get(name) {
                    map.insert(id, i as Kind);
                }
            }
            turf_kinds.push(map);
        }

        Ok(Self {
            spec,
            ruin_templates,
            turf_kinds,
        })
    }

    fn sync_kinds(&self, layers: &mut Layers, level: Level, turfs: &[TypeId]) {
        let map = &self.turf_kinds[usize::from(level)];
        let dst = layers.kinds_mut(level);
        for (slot, &id) in dst.iter_mut().zip(turfs) {
            if let Some(&k) = map.get(&id) {
                *slot = k;
            }
        }
    }
}

pub(crate) fn encode_classic(
    layers: &mut Layers,
    ctx: &ClassicContext,
    seed: u64,
    cx: &dyn GenCx,
) -> Result<(Vec<crate::engine::planet::spec::emit::GeneratedLevel>, u64, u64), String> {
    let state = layers
        .take_classic()
        .ok_or("classic recipe did not generate terrain")?;
    let ruin_plan_micros = state.levels.first().map_or(0, |l| l.ruin_plan_micros);
    let n = state.levels.len();
    let slots: Vec<_> = state.levels.into_iter().map(Mutex::new).collect();
    let levels = if n == 1 {
        let lv = slots.into_iter().next().unwrap().into_inner().unwrap();
        let grid = lv.grid.ok_or("missing classic surface grid")?;
        let plans = lv.plans.unwrap_or_else(|| Plans {
            ruins: lv.placements,
            links: lv.links,
            ..Default::default()
        });
        vec![crate::engine::planet::spec::emit::encode(
            &grid, &ctx.spec, seed, plans, cx,
        )?]
    } else {
        levels::by_level(cx, n, |i, inner| {
            let mut guard = slots[i].lock().unwrap();
            let grid = guard.grid.take().ok_or("missing classic stack grid")?;
            let plans = guard.plans.take().unwrap_or_else(|| Plans {
                ruins: std::mem::take(&mut guard.placements),
                links: std::mem::take(&mut guard.links),
                ..Default::default()
            });
            let lv_seed = level_seed(seed, i as u8);
            crate::engine::planet::spec::emit::encode(&grid, &ctx.spec, lv_seed, plans, inner)
        })?
    };
    let hash = if levels.len() == 1 {
        crate::engine::planet::spec::emit::hash_level(&levels[0])
    } else {
        let mut h = noise::stream(levels.len() as u64, 90);
        for level in &levels {
            h = noise::stream(h, crate::engine::planet::spec::emit::hash_level(level));
        }
        h
    };
    Ok((levels, hash, ruin_plan_micros))
}

fn opt_level(b: &Node, n: &Names) -> Result<Level, String> {
    match b.get("level") {
        Some(v) => n.level(v.text()?).map_err(|e| format!("level: {e}")),
        None => Ok(0),
    }
}

fn req_level(b: &Node, n: &Names) -> Result<Level, String> {
    n.level(b.named("level")?).map_err(|e| format!("level: {e}"))
}

fn field_id(n: &Names, l: Level, name: &str) -> Result<LayerId, String> {
    match n.grid(Some(l), name)? {
        GridRef::Field(id) => Ok(id),
        _ => Err(format!("'{name}' must be a field")),
    }
}

fn mask_id(n: &Names, l: Level, name: &str) -> Result<LayerId, String> {
    match n.grid(Some(l), name)? {
        GridRef::Mask(id) => Ok(id),
        _ => Err(format!("'{name}' must be a mask")),
    }
}

fn tag_id(n: &Names, l: Level, name: &str) -> Result<LayerId, String> {
    match n.grid(Some(l), name)? {
        GridRef::Tag(id) => Ok(id),
        _ => Err(format!("'{name}' must be a tag")),
    }
}

// 1. classic_climate
struct ClassicClimate {
    level: Level,
    zoom: f32,
    heat: LayerId,
    humidity: LayerId,
    height: LayerId,
}

impl Stage for ClassicClimate {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let seed = level_seed(env.seed, self.level);
        let wide = usize::from(env.w) * usize::from(env.h) > CLASSIC_SURFACE_AREA;
        let lattice = Lattice::build(env.w, env.h, self.zoom, seed, wide, cx)?;
        let jitter_x = noise::stream(seed, 5);
        let jitter_y = noise::stream(seed, 6);
        let packed = cells(env.w, env.h, 3, cx, |x1, y1, out| {
            let x = x1 - 1;
            let y = y1 - 1;
            let cell = noise::coordinate(x, y);
            let drift = |s| noise::draw(s, cell, (2 * DRIFT + 1) as u64) as i32 - DRIFT;
            let dx = x + drift(jitter_x);
            let dy = y + drift(jitter_y);
            out[0] = lattice.sample(Field::Heat, dx, dy);
            out[1] = lattice.sample(Field::Humidity, dx, dy);
            out[2] = lattice.sample(Field::Height, x, y);
        })?;
        let n = usize::from(env.w) * usize::from(env.h);
        for i in 0..n {
            layers.field_mut(self.heat)[i] = packed[i * 3];
        }
        for i in 0..n {
            layers.field_mut(self.humidity)[i] = packed[i * 3 + 1];
        }
        for i in 0..n {
            layers.field_mut(self.height)[i] = packed[i * 3 + 2];
        }
        Ok(())
    }
}

// 2. automaton
struct Automaton {
    level: Level,
    out: LayerId,
    ca: CaParams,
}

impl Stage for Automaton {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let seed = level_seed(env.seed, self.level);
        let mask = CaveMask::build(env.w, env.h, &self.ca, seed, cx)?;
        let w = usize::from(env.w);
        let h = usize::from(env.h);
        let dst = layers.mask_mut(self.out);
        for y in 0..h {
            if cx.cancelled() {
                return Err("recipe generation cancelled".into());
            }
            for x in 0..w {
                dst[y * w + x] = u8::from(mask.closed(x, y));
            }
        }
        Ok(())
    }
}

// 3. bands
struct BandsStage {
    out: LayerId,
    field: LayerId,
    shares: Vec<f32>,
}

impl Stage for BandsStage {
    fn run(&self, layers: &mut Layers, _env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let bands = Bands::new(&self.shares);
        let src: Vec<u8> = layers
            .field(self.field)
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                if i % 4096 == 0 && cx.cancelled() {
                    return 0;
                }
                bands.index(v) as u8
            })
            .collect();
        if cx.cancelled() {
            return Err("recipe generation cancelled".into());
        }
        layers.tag_mut(self.out).copy_from_slice(&src);
        Ok(())
    }
}

// 4. biome
struct BiomeRule {
    when: Option<Expr>,
    rows: LayerId,
    cols: LayerId,
    cols_len: usize,
    table: Vec<u8>,
}

struct BiomeStage {
    level: Level,
    out: LayerId,
    rules: Vec<BiomeRule>,
}

impl Stage for BiomeStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let w = usize::from(env.w);
        let data = cells(env.w, env.h, 1, cx, |x1, y1, out| {
            let i = (y1 as usize - 1) * w + (x1 as usize - 1);
            let cell = Cell::new(layers, env, self.level, x1, y1);
            for rule in &self.rules {
                if rule.when.as_ref().is_none_or(|e| e.eval(&cell) != 0.) {
                    let r = usize::from(layers.tag(rule.rows)[i]);
                    let c = usize::from(layers.tag(rule.cols)[i]);
                    out[0] = rule.table[r * rule.cols_len + c];
                    return;
                }
            }
        })?;
        layers.tag_mut(self.out).copy_from_slice(&data);
        Ok(())
    }
}

// 5. terrain
struct TerrainStage {
    level: Level,
    biome: LayerId,
    closed: LayerId,
    cave: LayerId,
}

impl Stage for TerrainStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let picks: Vec<_> = ctx
            .spec
            .terrain
            .biomes
            .iter()
            .map(|b| {
                (
                    WeightedTurfs::new(&b.open),
                    if b.closed.is_empty() {
                        None
                    } else {
                        Some(WeightedTurfs::new(&b.closed))
                    },
                )
            })
            .collect();
        let width = usize::from(env.w);
        let len = width * usize::from(env.h);
        let turf_seed = noise::stream(level_seed(env.seed, self.level), 7);
        let biome_col = layers.tag(self.biome);
        let closed_col = layers.mask(self.closed);
        let cave_col = layers.mask(self.cave);
        let mut level = LevelResult {
            width: env.w,
            height: env.h,
            turf: vec![0; len],
            area: vec![0; len],
            biome: vec![0; len],
        };
        const CHUNK: usize = 1024;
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
                let is_cave = cave_col[i] != 0;
                let b = u16::from(biome_col[i]);
                let (open, closed) = &picks[usize::from(b)];
                let use_wall = is_cave && closed_col[i] != 0;
                turfs[offset] = if use_wall {
                    closed.as_ref().unwrap_or(open)
                } else {
                    open
                }
                .pick(turf_seed, cell);
                areas[offset] = if is_cave { AREA_CAVE } else { AREA_SURFACE };
                biomes[offset] = b;
            }
        });
        if cx.cancelled() {
            return Err("recipe generation cancelled".into());
        }
        ctx.sync_kinds(layers, self.level, &level.turf);
        let grid = ClassicGrid::new(level, &ctx.spec);
        layers.classic_mut().levels[usize::from(self.level)].grid = Some(grid);
        Ok(())
    }
}

// 6. ore
struct OreStage {
    level: Level,
}

impl Stage for OreStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let params = GenParams {
            levels: 1,
            seed: level_seed(env.seed, self.level),
            width: env.w,
            height: env.h,
            band: env.band,
        };
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_mut()
            .ok_or("ore stage requires terrain stage first")?;
        ore::place(grid, &ctx.spec.ore, &params, cx)?;
        let turfs = grid.level.turf.clone();
        ctx.sync_kinds(layers, self.level, &turfs);
        Ok(())
    }
}

// 7. dock_strip
struct DockStripStage {
    level: Level,
    rows: u16,
    berths: Vec<Rect>,
    no_ruin: LayerId,
}

impl Stage for DockStripStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, _cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let w = usize::from(env.w);
        let rows = usize::from(self.rows.min(env.h));
        let is_stack = env.names.levels.len() > 1;
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_mut()
            .ok_or("dock_strip stage requires terrain stage first")?;
        grid.reserve(self.rows, &[])?;
        let mut prepared_berths = false;
        if !is_stack && !self.berths.is_empty() && grid.level.turf.len() > CLASSIC_SURFACE_AREA {
            grid.prepare_berths_rects(&ctx.spec, &self.berths)?;
            prepared_berths = true;
        }
        let turfs = prepared_berths.then(|| grid.level.turf.clone());
        let berth_flags = prepared_berths.then(|| grid.berth.clone());
        layers.mask_mut(self.no_ruin)[..w * rows].fill(1);
        if let Some(berths) = berth_flags {
            let mask = layers.mask_mut(self.no_ruin);
            for (m, b) in mask.iter_mut().zip(berths) {
                if b {
                    *m = 1;
                }
            }
        }
        if let Some(turfs) = turfs {
            ctx.sync_kinds(layers, self.level, &turfs);
        }
        Ok(())
    }
}

// 8. ruins
struct RuinsStage {
    stage_index: usize,
    level: Level,
    budget: Expr,
    mineral_budget: Expr,
    repair: bool,
    no_ruin: LayerId,
}

impl Stage for RuinsStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let cell = Cell::new(layers, env, self.level, 1, 1);
        let budget = self.budget.eval(&cell);
        let minerals = self.mineral_budget.eval(&cell);
        if !budget.is_finite() || budget < 0. || !minerals.is_finite() || minerals < 0. {
            return Err("ruins: negative or nonfinite budget".into());
        }
        let entries = ctx
            .ruin_templates
            .get(&self.stage_index)
            .ok_or("missing validated ruin templates")?
            .clone();
        let pool = Pool {
            budget,
            minerals,
            entries,
        };
        let seed = level_seed(env.seed, self.level);
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_mut()
            .ok_or("ruins stage requires terrain stage first")?;
        let start = Instant::now();
        let original_flags = self.repair.then(|| grid.flags.clone());
        let mut placements = ruins::plan(&pool, grid, seed, cx)?;
        if let Some(flags) = original_flags {
            ruins::topology::repair(grid, &flags, &[], &mut placements, seed, cx)?;
        }
        let micros = start.elapsed().as_micros() as u64;
        let ruin_mask = grid.ruins.clone();
        state.placements.extend(placements);
        state.ruin_plan_micros = state.ruin_plan_micros.saturating_add(micros);
        let mask = layers.mask_mut(self.no_ruin);
        for (m, r) in mask.iter_mut().zip(ruin_mask) {
            if r {
                *m = 1;
            }
        }
        Ok(())
    }
}

// 9. rivers
struct RiversStage {
    level: Level,
}

impl Stage for RiversStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let river_spec = ctx.spec.rivers.as_ref().ok_or("missing validated river spec")?;
        let seed = level_seed(env.seed, self.level);
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_mut()
            .ok_or("rivers stage requires terrain stage first")?;
        rivers::carve(grid, &ctx.spec, river_spec, seed, cx)?;
        let turfs = grid.level.turf.clone();
        ctx.sync_kinds(layers, self.level, &turfs);
        Ok(())
    }
}

// 10. level_links (multi-level classic stacks)
struct LevelLinksStage {
    no_ruins: Vec<LayerId>,
}

impl Stage for LevelLinksStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let n = env.names.levels.len();
        if !(2..=3).contains(&n) {
            return Err("level_links requires 2 or 3 levels".into());
        }
        let level_specs = &ctx.spec.level_specs;
        let classic = layers.classic_mut();
        for i in 0..n {
            let grid = classic.levels[i]
                .grid
                .as_mut()
                .ok_or("level_links requires terrain on every level")?;
            grid.prepare_landings(&ctx.spec);
        }
        for i in 0..n - 1 {
            let (above, below) = classic.levels.split_at_mut(i + 1);
            let upper = above[i].grid.as_mut().unwrap();
            let lower = below[0].grid.as_mut().unwrap();
            let seed = level_seed(env.seed, i as Level);
            for c in levels::choose_sites(upper, lower, &level_specs[i], seed, cx)? {
                for (g, depth) in [(&mut *upper, i), (&mut *lower, i + 1)] {
                    levels::excavate(g, c, &ctx.spec, &level_specs[depth], true)?;
                    g.landings[c] = true;
                    g.flags[c] |= NO_RUINS;
                }
                above[i].links.push((c as u32, level_specs[i].link_type));
            }
        }
        // Connect corridors per depth (mirrors levels::generate_stack).
        let mut grids: Vec<Mutex<ClassicGrid>> = (0..n)
            .map(|i| Mutex::new(classic.levels[i].grid.take().unwrap()))
            .collect();
        let connected = levels::by_level(cx, n, |i, inner| {
            let mut g = grids[i].lock().unwrap();
            levels::connect(&mut g, &ctx.spec, &level_specs[i], inner, false)?;
            if g.ruins.iter().any(|&r| r) && !levels::exterior_connected(&g, inner)? {
                levels::connect(&mut g, &ctx.spec, &level_specs[i], inner, true)?;
            }
            Ok(())
        });
        // Put grids back before propagating any error.
        let mut turfs_by_level = Vec::with_capacity(n);
        let mut landings_by_level = Vec::with_capacity(n);
        for (i, slot) in grids.drain(..).enumerate() {
            let g = slot.into_inner().unwrap();
            turfs_by_level.push(g.level.turf.clone());
            landings_by_level.push(g.landings.clone());
            classic.levels[i].grid = Some(g);
        }
        connected?;
        for i in 0..n {
            ctx.sync_kinds(layers, i as Level, &turfs_by_level[i]);
            let mask = layers.mask_mut(self.no_ruins[i]);
            for (m, l) in mask.iter_mut().zip(&landings_by_level[i]) {
                if *l {
                    *m = 1;
                }
            }
        }
        Ok(())
    }
}

// 11. scatter (classic rolls mode)
struct ClassicScatterStage {
    level: Level,
}

impl Stage for ClassicScatterStage {
    fn run(&self, layers: &mut Layers, _env: &Env<'_>, _cx: &dyn GenCx) -> Result<(), String> {
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        if state.grid.is_none() {
            return Err("classic scatter stage requires terrain stage first".into());
        }
        state.has_scatter = true;
        Ok(())
    }
}

// 12. fauna (classic mode)
struct ClassicFaunaStage {
    level: Level,
}

impl Stage for ClassicFaunaStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let params = GenParams {
            levels: 1,
            seed: level_seed(env.seed, self.level),
            width: env.w,
            height: env.h,
            band: env.band,
        };
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_ref()
            .ok_or("classic fauna stage requires terrain stage first")?;
        let mut plans = populate::plan(grid, &ctx.spec, &params, cx)?;
        plans.ruins = std::mem::take(&mut state.placements);
        plans.links.clone_from(&state.links);
        state.plans = Some(plans);
        Ok(())
    }
}

pub(crate) fn decode(
    kind: &str,
    b: &Node,
    n: &Names,
    pos: usize,
) -> Option<Result<Box<dyn Stage>, String>> {
    match kind {
        "classic_climate" => Some((|| {
            b.keys(&["stage", "when", "level", "zoom", "out"])?;
            let level = opt_level(b, n)?;
            let zoom = b.number("zoom")?;
            if zoom <= 0. {
                return Err("zoom: must be positive".into());
            }
            let out = b.req("out")?;
            out.keys(&["heat", "humidity", "height"])?;
            Ok(Box::new(ClassicClimate {
                level,
                zoom,
                heat: field_id(n, level, out.named("heat")?)?,
                humidity: field_id(n, level, out.named("humidity")?)?,
                height: field_id(n, level, out.named("height")?)?,
            }) as Box<dyn Stage>)
        })()),
        "automaton" => Some((|| {
            b.keys(&[
                "stage",
                "when",
                "level",
                "out",
                "fill",
                "iterations",
                "birth",
                "death",
            ])?;
            let level = opt_level(b, n)?;
            let out = mask_id(n, level, b.named("out")?)?;
            let ca = CaParams {
                initial_closed_chance: b.req("fill")?.integer(100)? as u8,
                iterations: b.req("iterations")?.integer(255)? as u8,
                birth_limit: b.req("birth")?.integer(255)? as u8,
                death_limit: b.req("death")?.integer(255)? as u8,
            };
            Ok(Box::new(Automaton { level, out, ca }) as Box<dyn Stage>)
        })()),
        "bands" => Some((|| {
            b.keys(&["stage", "when", "level", "out", "field", "shares"])?;
            let level = opt_level(b, n)?;
            let out = tag_id(n, level, b.named("out")?)?;
            let field = field_id(n, level, b.named("field")?)?;
            let shares: Vec<f32> = b
                .items("shares")?
                .iter()
                .map(Node::num)
                .collect::<Result<_, _>>()?;
            if shares.len() != n.tag_values[out].len() {
                return Err(format!(
                    "shares: expected {} entries to match tag '{}'",
                    n.tag_values[out].len(),
                    b.named("out")?
                ));
            }
            Ok(Box::new(BandsStage { out, field, shares }) as Box<dyn Stage>)
        })()),
        "biome" => Some((|| {
            b.keys(&["stage", "when", "level", "out", "rules"])?;
            let level = req_level(b, n)?;
            let out = tag_id(n, level, b.named("out")?)?;
            let mut rules = Vec::new();
            for row in b.items("rules")? {
                row.keys(&["when", "rows", "cols", "table"])?;
                let when = row
                    .get("when")
                    .map(|v| {
                        expression(
                            v,
                            n,
                            &Scope {
                                level: Some(level),
                                locals: &[],
                            },
                            "when",
                        )
                    })
                    .transpose()?;
                let rows_id = tag_id(n, level, row.named("rows")?)?;
                let cols_id = tag_id(n, level, row.named("cols")?)?;
                let rows_len = n.tag_values[rows_id].len();
                let cols_len = n.tag_values[cols_id].len();
                let grid = row.items("table")?;
                if grid.len() != rows_len {
                    return Err(format!("table: expected {rows_len} rows"));
                }
                let mut table = Vec::with_capacity(rows_len * cols_len);
                for r in grid {
                    let cols = r.list()?;
                    if cols.len() != cols_len {
                        return Err(format!("table: expected {cols_len} columns"));
                    }
                    for cell in cols {
                        let idx = index(&n.tag_values[out], cell.text()?, "biome")?;
                        table.push(idx as u8);
                    }
                }
                rules.push(BiomeRule {
                    when,
                    rows: rows_id,
                    cols: cols_id,
                    cols_len,
                    table,
                });
            }
            if rules.is_empty() {
                return Err("rules: expected at least one rule".into());
            }
            Ok(Box::new(BiomeStage { level, out, rules }) as Box<dyn Stage>)
        })()),
        "terrain" => Some((|| {
            b.keys(&["stage", "when", "level", "biome", "closed", "cave", "areas"])?;
            let level = req_level(b, n)?;
            let areas = b.req("areas")?;
            areas.keys(&["surface", "cave"])?;
            areas.named("surface")?;
            areas.named("cave")?;
            let biome_name = b.named("biome")?;
            let biome = tag_id(n, level, biome_name)?;
            if !n.biome_tags.contains(&biome) {
                return Err(format!(
                    "biome: tag '{biome_name}' must be declared with values: \"biomes\""
                ));
            }
            Ok(Box::new(TerrainStage {
                level,
                biome,
                closed: mask_id(n, level, b.named("closed")?)?,
                cave: mask_id(n, level, b.named("cave")?)?,
            }) as Box<dyn Stage>)
        })()),
        "ore" => Some((|| {
            b.keys(&[
                "stage",
                "when",
                "level",
                "chance",
                "profile",
                "spread",
                "amount",
                "walls",
                "scan_state",
            ])?;
            let level = req_level(b, n)?;
            let amount = b.items("amount")?;
            if amount.len() != 2 {
                return Err("amount: expected [min, max]".into());
            }
            amount[0].integer(255)?;
            amount[1].integer(255)?;
            if b.items("chance")?.len() != 3 {
                return Err("chance: expected 3 band values".into());
            }
            for (_, cfg) in b.req("walls")?.entries()? {
                cfg.keys(&["specials", "order", "choices"])?;
            }
            Ok(Box::new(OreStage { level }) as Box<dyn Stage>)
        })()),
        "dock_strip" => Some((|| {
            b.keys(&["stage", "when", "level", "rows", "berths"])?;
            let level = req_level(b, n)?;
            let rows = b.req("rows")?.integer(u16::MAX.into())? as u16;
            let berths = parse_berths(b)?;
            let no_ruin = mask_id(n, level, "no_ruin")?;
            Ok(Box::new(DockStripStage {
                level,
                rows,
                berths,
                no_ruin,
            }) as Box<dyn Stage>)
        })()),
        "ruins" => Some((|| {
            b.keys(&[
                "stage",
                "when",
                "level",
                "theme",
                "budget",
                "mineral_budget",
                "tries",
                "margin",
                "templates",
                "repair",
            ])?;
            let level = req_level(b, n)?;
            b.named("theme")?;
            let scope = Scope {
                level: None,
                locals: &[],
            };
            let budget = expression(b.req("budget")?, n, &scope, "budget")?;
            let mineral_budget = expression(b.req("mineral_budget")?, n, &scope, "mineral_budget")?;
            b.req("tries")?.integer(u32::MAX)?;
            b.req("margin")?.integer(u32::MAX)?;
            let repair = b
                .get("repair")
                .map(|v| v.integer(1))
                .transpose()?
                .unwrap_or(0)
                != 0;
            let no_ruin = mask_id(n, level, "no_ruin")?;
            Ok(Box::new(RuinsStage {
                stage_index: pos,
                level,
                budget,
                mineral_budget,
                repair,
                no_ruin,
            }) as Box<dyn Stage>)
        })()),
        "rivers" => Some((|| {
            b.keys(&[
                "stage", "when", "level", "turf", "nodes", "spread", "loss", "detour", "biomes",
            ])?;
            let level = req_level(b, n)?;
            b.named("turf")?;
            let nodes = b.req("nodes")?.integer(12)?;
            if nodes < 2 {
                return Err("nodes: expected integer in 2..=12".into());
            }
            let spread = b.number("spread")?;
            if !(0.0..=40.0).contains(&spread) {
                return Err("spread: expected value in 0..=40".into());
            }
            let loss = b.number("loss")?;
            if !(10.0..=100.0).contains(&loss) {
                return Err("loss: expected value in 10..=100".into());
            }
            let detour = b.number("detour")?;
            if !(0.0..=60.0).contains(&detour) {
                return Err("detour: expected value in 0..=60".into());
            }
            if let Some(v) = b.get("biomes")
                && !matches!(v, Node::Null)
            {
                for item in v.list()? {
                    item.text()?;
                }
            }
            Ok(Box::new(RiversStage { level }) as Box<dyn Stage>)
        })()),
        "level_links" => Some((|| {
            b.keys(&["stage", "when", "levels"])?;
            if !(2..=3).contains(&n.levels.len()) {
                return Err("level_links requires 2 or 3 levels".into());
            }
            let rows = b.items("levels")?;
            if rows.len() > 3 {
                return Err("level_links.levels: at most 3 levels supported".into());
            }
            for row in rows {
                row.keys(&[
                    "level",
                    "links_down",
                    "link_spacing",
                    "link_type",
                    "landing_turf",
                ])?;
                n.level(row.named("level")?)?;
                if let Some(v) = row.get("links_down")
                    && v.integer(64)? < 1
                {
                    return Err("links_down: expected integer in 1..=64".into());
                }
                if let Some(v) = row.get("link_spacing")
                    && v.integer(u16::MAX.into())? < 1
                {
                    return Err("link_spacing: expected integer in 1..=65535".into());
                }
                if let Some(v) = row.get("link_type")
                    && !matches!(v, Node::Null)
                {
                    v.text()?;
                }
                if let Some(v) = row.get("landing_turf")
                    && !matches!(v, Node::Null)
                {
                    v.text()?;
                }
            }
            let no_ruins = (0..n.levels.len())
                .map(|l| mask_id(n, l as Level, "no_ruin"))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Box::new(LevelLinksStage { no_ruins }) as Box<dyn Stage>)
        })()),
        "scatter" if b.get("rolls").is_some() => Some((|| {
            b.keys(&["stage", "when", "level", "where", "order", "rolls"])?;
            let level = req_level(b, n)?;
            if b.named("order")? != "scan" {
                return Err("order: classic scatter requires 'scan'".into());
            }
            b.req("where")?.text()?;
            for roll in b.items("rolls")? {
                roll.keys(&["chance", "pick", "as", "unique_within", "never", "hand_over"])?;
                roll.named("as")?;
                if let Some(ho) = roll.get("hand_over") {
                    ho.keys(&["parent", "to"])?;
                    ho.named("parent")?;
                    ho.named("to")?;
                }
            }
            Ok(Box::new(ClassicScatterStage { level }) as Box<dyn Stage>)
        })()),
        "fauna" if b.get("mode").and_then(|v| v.text().ok()) == Some("classic") => Some((|| {
            b.keys(&[
                "stage",
                "when",
                "level",
                "where",
                "mode",
                "chance",
                "pick",
                "upgrade",
                "megafauna",
                "spawners",
                "anomalies",
                "avoid",
            ])?;
            let level = req_level(b, n)?;
            compile_chance_mult(b.req("chance")?, n)?;
            let upgrade = b.req("upgrade")?;
            upgrade.keys(&["chance", "pick"])?;
            let upgrade_expr = expression(
                upgrade.req("chance")?,
                n,
                &Scope {
                    level: None,
                    locals: &[],
                },
                "upgrade.chance",
            )?;
            if !upgrade_expr.is_stage_condition() {
                return Err("upgrade.chance: expected scalar expression over params/band".into());
            }
            let mega = b.req("megafauna")?;
            mega.keys(&["marker", "bands", "rerolls", "pick", "max"])?;
            mega.named("marker")?;
            mega.req("rerolls")?.integer(u32::MAX)?;
            mega.req("max")?.integer(u32::MAX)?;
            for v in mega.items("bands")? {
                v.integer(2)?;
            }
            let spawners = b.req("spawners")?;
            spawners.keys(&["parent", "budget", "spacing"])?;
            spawners.named("parent")?;
            if spawners.items("budget")?.len() != 3 {
                return Err("spawners.budget: expected 3 band values".into());
            }
            let anomalies = b.req("anomalies")?;
            anomalies.keys(&["budget", "spacing", "tries", "list"])?;
            if anomalies.items("budget")?.len() != 3 {
                return Err("anomalies.budget: expected 3 band values".into());
            }
            anomalies.req("tries")?.integer(u32::MAX)?;
            Ok(Box::new(ClassicFaunaStage { level }) as Box<dyn Stage>)
        })()),
        _ => None,
    }
}
