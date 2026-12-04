//! Classic planet stages: thin wrappers over shared helpers in `src/engine/planet/`.
use super::super::{
    doc::{Grid as GridRef, Names, Node, Recipe},
    expr::{Cell, Expr, Scope},
    seam::*,
};
use super::core::expression;
use crate::engine::{
    jobs::GenCx,
    planet::{
        r#gen::{self, TerrainConfig},
        ruins::{self, Candidate, Placement, Pool},
        spec::{
            BiomePopulation, BiomeSpec, CaParams, ClassicSpec, ClassicView, GenParams, Mineral,
            OrePick, OreProfile, OreSpec, RiverSpec, Spawn, TileClass, TypeId, ZoneBand,
            decode::{self as spec_decode, RiverKeys, SpecReader},
            emit::{self, Grid as ClassicGrid, Plans, Rect},
            levels::{self, LevelSpec},
            ore, populate, rivers,
        },
    },
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Mutex;

#[derive(Clone)]
pub(crate) struct TerrainStageSpec {
    pub zoom: f32,
    pub heat_shares: Vec<f32>,
    pub cave_heat_shares: Vec<f32>,
    pub humidity_shares: Vec<f32>,
    pub ca: CaParams,
    pub overworld: Vec<Vec<u16>>,
    pub caves: Vec<Vec<u16>>,
    pub cave_only: bool,
}

pub(crate) struct ClassicContext {
    pub spec: ClassicSpec,
    pub terrains: BTreeMap<usize, TerrainStageSpec>,
    pub ruin_templates: BTreeMap<usize, Vec<Candidate>>,
    pub turf_kinds: Vec<BTreeMap<TypeId, Kind>>,
    pub rivers_bands: [bool; 3],
}

impl ClassicContext {
    pub(crate) fn view(&self, band: u8) -> ClassicView<'_> {
        let view = self.spec.view();
        if self.rivers_bands[usize::from(band)] {
            view
        } else {
            view.with_rivers(None)
        }
    }
}

impl fmt::Debug for ClassicContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassicContext")
            .field("biomes", &self.spec.biomes.len())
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
    pub ore_ran: bool,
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

fn lookup_path(
    paths: &BTreeMap<String, (u8, TypeId)>,
    name: &str,
    tag: u8,
    what: &str,
) -> Result<TypeId, String> {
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

#[derive(Clone, Copy)]
enum DocVal<'a> {
    Node(&'a Node),
    Key(&'a str),
}

struct ClassicDocReader<'r, 'd> {
    paths: Option<&'r BTreeMap<String, (u8, TypeId)>>,
    biome_keys: Option<&'r BTreeMap<String, TypeId>>,
    _doc: std::marker::PhantomData<&'d Node>,
}

impl<'r, 'd> ClassicDocReader<'r, 'd> {
    fn syntax_only() -> Self {
        Self {
            paths: None,
            biome_keys: None,
            _doc: std::marker::PhantomData,
        }
    }

    fn resolved(
        paths: &'r BTreeMap<String, (u8, TypeId)>,
        biome_keys: &'r BTreeMap<String, TypeId>,
    ) -> Self {
        Self {
            paths: Some(paths),
            biome_keys: Some(biome_keys),
            _doc: std::marker::PhantomData,
        }
    }

    fn as_node(v: DocVal<'d>, key: &str) -> Result<&'d Node, String> {
        match v {
            DocVal::Node(n) => Ok(n),
            DocVal::Key(_) => Err(format!("{key}: expected value")),
        }
    }

    fn as_str(v: DocVal<'d>, key: &str) -> Result<&'d str, String> {
        match v {
            DocVal::Node(n) => n.text().map_err(|e| format!("{key}: {e}")),
            DocVal::Key(s) => Ok(s),
        }
    }
}

impl<'d> SpecReader for ClassicDocReader<'_, 'd> {
    type Value = DocVal<'d>;

    fn is_null(&self, v: DocVal<'d>) -> bool {
        matches!(v, DocVal::Node(Node::Null))
    }

    fn text(&mut self, v: DocVal<'d>, key: &str) -> Result<String, String> {
        Self::as_str(v, key).map(str::to_owned)
    }

    fn number(&mut self, v: DocVal<'d>, key: &str) -> Result<f32, String> {
        Self::as_node(v, key)?
            .num()
            .map_err(|e| format!("{key}: {e}"))
    }

    fn uint(&mut self, v: DocVal<'d>, key: &str, min: u32, max: u32) -> Result<u32, String> {
        let n = Self::as_node(v, key)?
            .integer(max)
            .map_err(|_| format!("{key}: expected integer in {min}..={max}"))?;
        if n < min {
            return Err(format!("{key}: expected integer in {min}..={max}"));
        }
        Ok(n)
    }

    fn flag(&mut self, v: DocVal<'d>, key: &str) -> Result<bool, String> {
        Ok(self.uint(v, key, 0, 1)? != 0)
    }

    fn list(&mut self, v: DocVal<'d>, key: &str) -> Result<Vec<DocVal<'d>>, String> {
        Ok(Self::as_node(v, key)?
            .list()
            .map_err(|e| format!("{key}: {e}"))?
            .iter()
            .map(DocVal::Node)
            .collect())
    }

    fn fields(
        &mut self,
        v: DocVal<'d>,
        required: &[&str],
        optional: &[&str],
    ) -> Result<BTreeMap<String, DocVal<'d>>, String> {
        let node = Self::as_node(v, "object")?;
        let allowed = [required, optional].concat();
        node.keys(&allowed)?;
        let mut out = BTreeMap::new();
        for (k, val) in node.entries()? {
            out.insert(k.clone(), DocVal::Node(val));
        }
        for &req in required {
            if !out.contains_key(req) {
                return Err(format!("missing key '{req}'"));
            }
        }
        Ok(out)
    }

    fn entries(&mut self, v: DocVal<'d>, key: &str) -> Result<Vec<(DocVal<'d>, DocVal<'d>)>, String> {
        Ok(Self::as_node(v, key)?
            .entries()
            .map_err(|e| format!("{key}: {e}"))?
            .map(|(k, val)| (DocVal::Key(k.as_str()), DocVal::Node(val)))
            .collect())
    }

    fn class(&mut self, v: DocVal<'d>, tag: u8, what: &str) -> Result<TypeId, String> {
        let s = Self::as_str(v, what)?;
        let Some(paths) = self.paths else {
            return Ok(0);
        };
        lookup_path(paths, s, tag, what)
    }

    fn biome_ref(&mut self, v: DocVal<'d>) -> Result<TypeId, String> {
        let s = Self::as_str(v, "biome")?;
        if let Some(keys) = self.biome_keys
            && let Some(&id) = keys.get(s)
        {
            return Ok(id);
        }
        let Some(paths) = self.paths else {
            return Ok(0);
        };
        lookup_path(paths, s, 32, "biome")
    }

    fn spawn(
        &mut self,
        _v: DocVal<'d>,
        _parents: &mut BTreeMap<TypeId, Vec<TypeId>>,
    ) -> Result<Spawn, String> {
        Err("unexpected spawn entry in classic stage decoder".into())
    }

    fn ore_pick(&mut self, v: DocVal<'d>) -> Result<OrePick, String> {
        let item = Self::as_str(v, "ore choice")?;
        let Some(paths) = self.paths else {
            return Ok(OrePick::Mineral(0));
        };
        let &(tag, id) = paths
            .get(item)
            .ok_or_else(|| format!("missing palette entry '{item}'"))?;
        match tag {
            10 => Ok(OrePick::SpecialTurf(id)),
            9 => Ok(OrePick::Mineral(id)),
            _ => Err(format!("ore choice '{item}': expected turf or ore obj")),
        }
    }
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

fn stage_bands(when: Option<&Expr>, names: &Names) -> [bool; 3] {
    let Some(expr) = when else {
        return [true; 3];
    };
    if !expr.is_static_condition() {
        return [true; 3];
    }
    std::array::from_fn(|b| eval_scalar(expr, names, b as u8) != 0.)
}

fn always_active(when: Option<&Expr>, names: &Names) -> bool {
    let Some(expr) = when else {
        return true;
    };
    expr.is_static_condition()
        && !expr.uses_params()
        && (0..3u8).all(|b| eval_scalar(expr, names, b) != 0.)
}

fn compile_scalar_expr(raw: &Node, names: &Names, field: &str) -> Result<Expr, String> {
    let expr = expression(
        raw,
        names,
        &Scope {
            level: None,
            locals: &[],
        },
        field,
    )?;
    if !expr.is_stage_condition() {
        return Err(format!("{field}: expected scalar expression over params/band"));
    }
    Ok(expr)
}

fn parse_shares(stage: &Node, key: &str, count: usize) -> Result<Vec<f32>, String> {
    let vals: Vec<f32> = stage
        .items(key)?
        .iter()
        .map(Node::num)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{key}: {e}"))?;
    if vals.len() != count {
        return Err(format!("{key} must have {count} finite shares"));
    }
    Ok(vals)
}

fn parse_biome_matrix_names<'a>(
    stage: &'a Node,
    key: &str,
    expected_rows: usize,
) -> Result<Vec<Vec<&'a str>>, String> {
    let Some(val) = stage.get(key) else {
        return Ok(vec![]);
    };
    if matches!(val, Node::Null) {
        return Ok(vec![]);
    }
    let rows = val.list().map_err(|e| format!("{key}: {e}"))?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    if rows.len() != expected_rows {
        return Err(format!("{key} must have {expected_rows} rows"));
    }
    let mut out = Vec::with_capacity(expected_rows);
    for (y, row) in rows.iter().enumerate() {
        let cols = row.list().map_err(|e| format!("{key}[{y}]: {e}"))?;
        if cols.len() != 5 {
            return Err(format!("{key}[{y}] must have 5 humidity columns"));
        }
        let names = cols
            .iter()
            .map(|c| c.text().map_err(|e| format!("{key}[{y}]: {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        out.push(names);
    }
    Ok(out)
}

fn parse_terrain_spec(
    stage: &Node,
    names: &Names,
    biomes: &[BiomeSpec],
    biome_indices: &BTreeMap<String, u16>,
) -> Result<TerrainStageSpec, String> {
    if biomes.is_empty() {
        return Err("non-empty biomes section is required".into());
    }
    let zoom = stage.number("zoom")?;
    let mh_expr = compile_scalar_expr(stage.req("mountain_height")?, names, "mountain_height")?;
    let heat_shares = parse_shares(stage, "heat_shares", 6)?;
    let cave_heat_shares = parse_shares(stage, "cave_heat_shares", 4)?;
    let humidity_shares = parse_shares(stage, "humidity_shares", 5)?;
    let ca = spec_decode::decode_ca_map(
        &mut ClassicDocReader::syntax_only(),
        DocVal::Node(stage.req("ca")?),
    )?;
    let cave_only = stage
        .get("cave_only")
        .map(|v| v.integer(1).map(|n| n != 0))
        .transpose()
        .map_err(|e| format!("cave_only: {e}"))?
        .unwrap_or(false);

    let resolve_matrix = |key: &str, expected_rows: usize| -> Result<Vec<Vec<u16>>, String> {
        let raw = parse_biome_matrix_names(stage, key, expected_rows)?;
        let mut out = Vec::with_capacity(raw.len());
        for (y, row) in raw.into_iter().enumerate() {
            let mut mapped = Vec::with_capacity(row.len());
            for (x, name) in row.into_iter().enumerate() {
                let &idx = biome_indices
                    .get(name)
                    .ok_or_else(|| format!("{key}[{y}][{x}] refers to unknown biome '{name}'"))?;
                mapped.push(idx);
            }
            out.push(mapped);
        }
        Ok(out)
    };
    let overworld = resolve_matrix("overworld", 6)?;
    let caves = resolve_matrix("caves", 4)?;

    for band in 0..=2u8 {
        let mountain_height = eval_scalar(&mh_expr, names, band);
        let cfg = TerrainConfig {
            mountain_height,
            perlin_zoom: zoom,
            heat_shares: &heat_shares,
            cave_heat_shares: &cave_heat_shares,
            humidity_shares: &humidity_shares,
            ca: ca.clone(),
            biomes,
            overworld: &overworld,
            caves: &caves,
            cave_only,
        };
        r#gen::validate_terrain(&cfg)?;
    }

    Ok(TerrainStageSpec {
        zoom,
        heat_shares,
        cave_heat_shares,
        humidity_shares,
        ca,
        overworld,
        caves,
        cave_only,
    })
}

fn parse_ore_doc(
    stage: &Node,
    paths: &BTreeMap<String, (u8, TypeId)>,
    biome_keys: &BTreeMap<String, TypeId>,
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
    let mut reader = ClassicDocReader::resolved(paths, biome_keys);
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
                    let weight = weight.integer(u32::MAX)?;
                    if weight == 0 {
                        continue;
                    }
                    let pick = reader.ore_pick(DocVal::Node(item))?;
                    if let OrePick::Mineral(id) = pick {
                        ore_spec.minerals.entry(id).or_insert_with(|| Mineral {
                            spread_chance: 0,
                            scan_state: mineral_scans.get(&id).cloned().unwrap_or_default(),
                        });
                    }
                    profiles[b].choices.push((pick, weight));
                }
            }
        } else {
            let mut specials_order = Vec::new();
            let mut specials_weights = BTreeMap::new();
            for pair in cfg.items("specials")? {
                let [item, weight] = pair.list()? else {
                    return Err(format!(
                        "ore.walls.{wall_name}.specials: expected [turf, weight]"
                    ));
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

fn parse_classic_bands(
    stage: &Node,
    names: &Names,
    paths: &BTreeMap<String, (u8, TypeId)>,
) -> Result<[ZoneBand; 3], String> {
    let mult_expr = compile_scalar_expr(stage.req("chance")?, names, "chance")?;
    let upgrade = stage.req("upgrade")?;
    let upgrade_expr = compile_scalar_expr(upgrade.req("chance")?, names, "upgrade.chance")?;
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

fn parse_level_links<'d>(
    stage: &'d Node,
    names: &Names,
    reader: &mut ClassicDocReader<'_, 'd>,
    defaults: &[LevelSpec; 3],
) -> Result<[LevelSpec; 3], String> {
    let mut specs = defaults.clone();
    let rows = stage.items("levels")?;
    if rows.len() > 3 {
        return Err("level_links.levels: at most 3 levels supported".into());
    }
    for row in rows {
        let fields = reader.fields(DocVal::Node(row), &["level"], spec_decode::LEVEL_LINK_KEYS)?;
        let depth = usize::from(names.level(row.named("level")?)?);
        if depth >= 3 {
            return Err("level_links: depth exceeds 3".into());
        }
        spec_decode::decode_level_spec_fields(reader, &mut specs[depth], &fields)?;
    }
    Ok(specs)
}

fn check_per_level_order(
    phase: &mut [u8],
    seen_links: bool,
    lv: usize,
    level_name: &str,
    rank: u8,
    stage_idx: usize,
    kind: &str,
) -> Result<(), String> {
    if rank == 1 {
        if seen_links {
            return Err(format!(
                "stage {} ({kind}): {kind} must precede level_links",
                stage_idx + 1
            ));
        }
        if phase[lv] >= 1 {
            return Err(format!(
                "stage {} ({kind}): duplicate {kind} stage on level '{level_name}'",
                stage_idx + 1
            ));
        }
        phase[lv] = 1;
        return Ok(());
    }
    if phase[lv] == 0 {
        return Err(format!(
            "stage {} ({kind}): {kind} requires terrain first on level '{level_name}'",
            stage_idx + 1
        ));
    }
    if rank < 6 && seen_links {
        return Err(format!(
            "stage {} ({kind}): {kind} must precede level_links",
            stage_idx + 1
        ));
    }
    if phase[lv] == rank {
        return Err(format!(
            "stage {} ({kind}): duplicate {kind} stage on level '{level_name}'",
            stage_idx + 1
        ));
    }
    if phase[lv] > rank {
        return Err(format!(
            "stage {} ({kind}): {kind} is out of order on level '{level_name}'",
            stage_idx + 1
        ));
    }
    phase[lv] = rank;
    Ok(())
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
                        Some("terrain" | "ore" | "rivers" | "ruins" | "dock_strip" | "level_links")
                    ) || (kind == Some("fauna")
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
        let level_count = recipe.names.levels.len();
        if !(1..=3).contains(&level_count) {
            return Err(format!(
                "classic recipes support 1 to 3 levels, got {level_count}"
            ));
        }
        let mut biomes = Vec::with_capacity(recipe.classic_biomes.len());
        let mut biome_keys = BTreeMap::new();
        let mut biome_indices = BTreeMap::new();
        let mut population = BTreeMap::new();
        let mut structure_parents = BTreeMap::new();
        let mut seen_keys = BTreeSet::new();
        for b in &recipe.classic_biomes {
            let key = lookup_path(paths, &b.key, 32, "biome")?;
            if !seen_keys.insert(key) {
                return Err(format!("duplicate biome key '{}'", b.key));
            }
            let idx = u16::try_from(biomes.len()).map_err(|_| "biomes exceed u16 range")?;
            biome_keys.insert(b.name.clone(), key);
            biome_indices.insert(b.name.clone(), idx);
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

            let mut decode_spawns =
                |entries: &[(String, u32)], allow_boss: bool| -> Result<Vec<(Spawn, u32)>, String> {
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

        let default_level_specs = levels::default_links();
        let mut spec = ClassicSpec {
            biomes,
            level_specs: default_level_specs.clone(),
            population,
            ore: OreSpec::default(),
            rivers: None,
            tile_classes,
            bands: ZoneBand::defaults(),
            structure_parents,
            smooth_areas,
        };
        let mut terrains: BTreeMap<usize, TerrainStageSpec> = BTreeMap::new();
        let mut ruin_templates: BTreeMap<usize, Vec<Candidate>> = BTreeMap::new();
        let mut first_ore: Option<OreSpec> = None;
        let mut first_rivers: Option<RiverSpec> = None;
        let mut rivers_bands = [false; 3];
        let mut first_bands: Option<[ZoneBand; 3]> = None;
        let mut first_links: Option<[LevelSpec; 3]> = None;
        let mut phase = vec![0u8; recipe.names.levels.len()];
        let mut seen_links = false;
        let mut reader = ClassicDocReader::resolved(paths, &biome_keys);

        for (i, stage) in doc.items("stages")?.iter().enumerate() {
            let kind = stage.named("stage")?;
            let is_classic_stage = matches!(
                kind,
                "terrain" | "ore" | "rivers" | "ruins" | "dock_strip" | "level_links"
            ) || (kind == "fauna"
                && stage.get("mode").and_then(|v| v.text().ok()) == Some("classic"));
            if !is_classic_stage {
                return Err(format!(
                    "stage {} ({kind}): non-classic stage is not allowed in a classic recipe",
                    i + 1
                ));
            }
            if matches!(kind, "terrain" | "level_links" | "fauna")
                && !always_active(recipe.stages[i].when.as_ref(), &recipe.names)
            {
                return Err(format!(
                    "stage {} ({kind}): {kind} stage must be active in every band",
                    i + 1
                ));
            }
            // A stage whose `when` is statically false across all bands never runs
            // and must not contribute to the classic context.
            let active_bands = stage_bands(recipe.stages[i].when.as_ref(), &recipe.names);
            if !active_bands.iter().any(|&a| a) {
                continue;
            }
            match kind {
                "terrain" => {
                    let lv = usize::from(req_level(stage, &recipe.names)?);
                    let parsed = parse_terrain_spec(stage, &recipe.names, &spec.biomes, &biome_indices)
                        .map_err(|e| format!("stage {} (terrain): {e}", i + 1))?;
                    check_per_level_order(
                        &mut phase,
                        seen_links,
                        lv,
                        &recipe.names.levels[lv],
                        1,
                        i,
                        kind,
                    )?;
                    terrains.insert(i, parsed);
                }
                "ore" => {
                    let lv = usize::from(req_level(stage, &recipe.names)?);
                    let parsed = parse_ore_doc(stage, paths, &biome_keys, &mineral_scans)
                        .map_err(|e| format!("stage {} (ore): {e}", i + 1))?;
                    spec.view()
                        .validate_ore(&parsed)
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
                    check_per_level_order(
                        &mut phase,
                        seen_links,
                        lv,
                        &recipe.names.levels[lv],
                        2,
                        i,
                        kind,
                    )?;
                }
                "dock_strip" => {
                    let lv = usize::from(req_level(stage, &recipe.names)?);
                    check_per_level_order(
                        &mut phase,
                        seen_links,
                        lv,
                        &recipe.names.levels[lv],
                        3,
                        i,
                        kind,
                    )?;
                }
                "ruins" => {
                    let lv = usize::from(req_level(stage, &recipe.names)?);
                    if lv != 0 {
                        return Err(format!(
                            "stage {} (ruins): ruins stage is only allowed on surface level '{}', not '{}'",
                            i + 1,
                            recipe.names.levels[0],
                            recipe.names.levels[lv]
                        ));
                    }
                    let entries = match stage.get("templates") {
                        Some(rows) => spec_decode::decode_ruin_entries(&mut reader, DocVal::Node(rows))
                            .map_err(|e| format!("stage {} (ruins): {e}", i + 1))?,
                        None => vec![],
                    };
                    check_per_level_order(
                        &mut phase,
                        seen_links,
                        lv,
                        &recipe.names.levels[lv],
                        4,
                        i,
                        kind,
                    )?;
                    ruin_templates.insert(i, entries);
                }
                "rivers" => {
                    let lv = usize::from(req_level(stage, &recipe.names)?);
                    let parsed = spec_decode::decode_rivers(
                        &mut reader,
                        DocVal::Node(stage),
                        RiverKeys::CLASSIC,
                        &["stage", "when", "level"],
                    )
                    .map_err(|e| format!("stage {} (rivers): {e}", i + 1))?;
                    spec.view()
                        .validate_rivers(&parsed)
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
                    for b in 0..3 {
                        rivers_bands[b] |= active_bands[b];
                    }
                    check_per_level_order(
                        &mut phase,
                        seen_links,
                        lv,
                        &recipe.names.levels[lv],
                        5,
                        i,
                        kind,
                    )?;
                }
                "level_links" => {
                    if !(2..=3).contains(&recipe.names.levels.len()) {
                        return Err(format!(
                            "stage {} (level_links): level_links requires 2 or 3 levels",
                            i + 1
                        ));
                    }
                    spec.rivers = first_rivers.clone();
                    let parsed =
                        parse_level_links(stage, &recipe.names, &mut reader, &default_level_specs)
                            .map_err(|e| format!("stage {} (level_links): {e}", i + 1))?;
                    spec.view()
                        .validate_level_specs(&parsed)
                        .map_err(|e| format!("stage {} (level_links): {e}", i + 1))?;
                    if let Some(prev) = &first_links {
                        if prev != &parsed {
                            return Err(format!(
                                "stage {} (level_links): conflicting level_links stages are not supported",
                                i + 1
                            ));
                        }
                        return Err(format!(
                            "stage {} (level_links): duplicate level_links stage",
                            i + 1
                        ));
                    }
                    for (lv, &p) in phase.iter().enumerate() {
                        if p == 0 {
                            return Err(format!(
                                "stage {} (level_links): level_links requires terrain on level '{}' first",
                                i + 1,
                                recipe.names.levels[lv]
                            ));
                        }
                        if p >= 7 {
                            return Err(format!(
                                "stage {} (level_links): level_links must precede fauna on level '{}'",
                                i + 1,
                                recipe.names.levels[lv]
                            ));
                        }
                    }
                    seen_links = true;
                    for p in &mut phase {
                        *p = 6;
                    }
                    first_links = Some(parsed);
                }
                "fauna" if stage.get("mode").and_then(|v| v.text().ok()) == Some("classic") => {
                    let lv = usize::from(req_level(stage, &recipe.names)?);
                    let parsed = parse_classic_bands(stage, &recipe.names, paths)
                        .map_err(|e| format!("stage {} (fauna): {e}", i + 1))?;
                    spec.view()
                        .validate_bands(&parsed)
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
                    check_per_level_order(
                        &mut phase,
                        seen_links,
                        lv,
                        &recipe.names.levels[lv],
                        7,
                        i,
                        kind,
                    )?;
                }
                _ => unreachable!("non-classic stages rejected above"),
            }
        }
        for (lv, &p) in phase.iter().enumerate() {
            if p == 0 {
                return Err(format!(
                    "level '{}': missing terrain stage",
                    recipe.names.levels[lv]
                ));
            }
        }
        if level_count > 1 && !seen_links {
            return Err(format!(
                "classic stack with {level_count} levels requires a level_links stage"
            ));
        }
        for (lv, &p) in phase.iter().enumerate() {
            if p < 7 {
                return Err(format!(
                    "level '{}': missing classic fauna stage",
                    recipe.names.levels[lv]
                ));
            }
        }
        if let Some(ore) = first_ore {
            spec.ore = ore;
        }
        spec.rivers = first_rivers;
        if let Some(bands) = first_bands {
            spec.bands = bands;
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
            terrains,
            ruin_templates,
            turf_kinds,
            rivers_bands,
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
    band: u8,
    cx: &dyn GenCx,
) -> Result<
    (
        Vec<crate::engine::planet::spec::emit::GeneratedLevel>,
        u64,
        u64,
        BTreeSet<TypeId>,
    ),
    String,
> {
    let state = layers
        .take_classic()
        .ok_or("classic recipe did not generate terrain")?;
    let ruin_plan_micros = state.levels.first().map_or(0, |l| l.ruin_plan_micros);
    let any_ore_ran = state.levels.iter().any(|l| l.ore_ran);
    let special_ore = if any_ore_ran {
        ctx.spec.ore.special_turfs(band)
    } else {
        BTreeSet::new()
    };
    let view = ctx.view(band);
    let n = state.levels.len();
    let slots: Vec<_> = state.levels.into_iter().map(Mutex::new).collect();
    let levels = if n == 1 {
        let lv = slots.into_iter().next().unwrap().into_inner().unwrap();
        let grid = lv.grid.ok_or("missing classic surface grid")?;
        let mut plans = lv.plans.unwrap_or_default();
        plans.ruins = lv.placements;
        plans.links = lv.links;
        vec![emit::encode(&grid, view, seed, plans, cx)?]
    } else {
        levels::by_level(cx, n, |i, inner| {
            let mut guard = slots[i].lock().unwrap();
            let grid = guard.grid.take().ok_or("missing classic stack grid")?;
            let mut plans = guard.plans.take().unwrap_or_default();
            plans.ruins = std::mem::take(&mut guard.placements);
            plans.links = std::mem::take(&mut guard.links);
            let lv_seed = levels::level_seed(seed, i);
            emit::encode(&grid, view, lv_seed, plans, inner)
        })?
    };
    let hash = levels::stack_hash(&levels, cx)?;
    Ok((levels, hash, ruin_plan_micros, special_ore))
}

fn req_level(b: &Node, n: &Names) -> Result<Level, String> {
    n.level(b.named("level")?).map_err(|e| format!("level: {e}"))
}

fn mask_id(n: &Names, l: Level, name: &str) -> Result<LayerId, String> {
    match n.grid(Some(l), name)? {
        GridRef::Mask(id) => Ok(id),
        _ => Err(format!("'{name}' must be a mask")),
    }
}

// 1. terrain (shared climate, CA, bands, biome lookup, cave_only via planet::gen::build_level)
struct TerrainStage {
    stage_index: usize,
    level: Level,
    mountain_height: Expr,
}

impl Stage for TerrainStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let t = ctx
            .terrains
            .get(&self.stage_index)
            .ok_or("missing validated terrain stage")?;
        let seed = levels::level_seed(env.seed, usize::from(self.level));
        let mountain_height = self
            .mountain_height
            .eval(&Cell::new(layers, env, self.level, 1, 1));
        if !mountain_height.is_finite() {
            return Err("mountain_height must be finite".into());
        }
        let cfg = TerrainConfig {
            mountain_height,
            perlin_zoom: t.zoom,
            heat_shares: &t.heat_shares,
            cave_heat_shares: &t.cave_heat_shares,
            humidity_shares: &t.humidity_shares,
            ca: t.ca.clone(),
            biomes: &ctx.spec.biomes,
            overworld: &t.overworld,
            caves: &t.caves,
            cave_only: t.cave_only,
        };
        let level = r#gen::build_level(&cfg, env.w, env.h, seed, cx)?;
        ctx.sync_kinds(layers, self.level, &level.turf);
        let grid = ClassicGrid::new(level, ctx.view(env.band));
        layers.classic_mut().levels[usize::from(self.level)].grid = Some(grid);
        Ok(())
    }
}

// 2. ore
struct OreStage {
    level: Level,
}

impl Stage for OreStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let params = GenParams {
            levels: 1,
            seed: levels::level_seed(env.seed, usize::from(self.level)),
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
        state.ore_ran = true;
        let turfs = grid.level.turf.clone();
        ctx.sync_kinds(layers, self.level, &turfs);
        Ok(())
    }
}

// 3. dock_strip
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
        let prepared_berths =
            grid.prepare_wide_berths(ctx.view(env.band), &self.berths, is_stack)?;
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

// 4. ruins
struct RuinsStage {
    stage_index: usize,
    level: Level,
    budget: Expr,
    mineral_budget: Expr,
    no_ruin: LayerId,
}

impl Stage for RuinsStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let cell = Cell::new(layers, env, self.level, 1, 1);
        let budget = self.budget.eval(&cell);
        let minerals = self.mineral_budget.eval(&cell);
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
        ruins::validate_pool(&pool)?;
        let is_stack = env.names.levels.len() > 1;
        let seed = levels::level_seed(env.seed, usize::from(self.level));
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_mut()
            .ok_or("ruins stage requires terrain stage first")?;
        let (placements, micros) =
            ruins::plan_with_repair(&pool, grid, &[], seed, is_stack, cx)?;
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

// 5. rivers
struct RiversStage {
    level: Level,
}

impl Stage for RiversStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let river_spec = ctx
            .spec
            .rivers
            .as_ref()
            .ok_or("missing validated river spec")?;
        let seed = levels::level_seed(env.seed, usize::from(self.level));
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_mut()
            .ok_or("rivers stage requires terrain stage first")?;
        rivers::carve(grid, ctx.view(env.band), river_spec, seed, cx)?;
        let turfs = grid.level.turf.clone();
        ctx.sync_kinds(layers, self.level, &turfs);
        Ok(())
    }
}

// 6. level_links (multi-level classic stacks)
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
        let classic = layers.classic_mut();
        let mut grids: Vec<Option<ClassicGrid>> = classic
            .levels
            .iter_mut()
            .take(n)
            .map(|lv| lv.grid.take())
            .collect();
        let res = levels::link_and_connect(
            &mut grids,
            ctx.view(env.band),
            &ctx.spec.level_specs,
            env.seed,
            cx,
        );
        let mut turfs_by_level = Vec::with_capacity(n);
        let mut landings_by_level = Vec::with_capacity(n);
        for (i, g) in grids.into_iter().enumerate() {
            if let Some(grid) = g {
                turfs_by_level.push(grid.level.turf.clone());
                landings_by_level.push(grid.landings.clone());
                classic.levels[i].grid = Some(grid);
            }
        }
        let links = res?;
        for (i, lv_links) in links.into_iter().enumerate() {
            classic.levels[i].links.extend(lv_links);
        }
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

// 7. fauna (classic mode)
struct ClassicFaunaStage {
    level: Level,
}

impl Stage for ClassicFaunaStage {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String> {
        let ctx = layers.classic_ctx()?;
        let params = GenParams {
            levels: 1,
            seed: levels::level_seed(env.seed, usize::from(self.level)),
            width: env.w,
            height: env.h,
            band: env.band,
        };
        let state = &mut layers.classic_mut().levels[usize::from(self.level)];
        let grid = state
            .grid
            .as_ref()
            .ok_or("classic fauna stage requires terrain stage first")?;
        let plans = populate::plan(grid, ctx.view(env.band), &params, cx)?;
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
        "terrain" => Some((|| {
            b.keys(&[
                "stage",
                "when",
                "level",
                "zoom",
                "mountain_height",
                "heat_shares",
                "cave_heat_shares",
                "humidity_shares",
                "ca",
                "overworld",
                "caves",
                "cave_only",
            ])?;
            let level = req_level(b, n)?;
            let zoom = b.number("zoom")?;
            if zoom <= 0. {
                return Err("zoom: must be positive".into());
            }
            let mountain_height = compile_scalar_expr(b.req("mountain_height")?, n, "mountain_height")?;
            parse_shares(b, "heat_shares", 6)?;
            parse_shares(b, "cave_heat_shares", 4)?;
            parse_shares(b, "humidity_shares", 5)?;
            spec_decode::decode_ca_map(&mut ClassicDocReader::syntax_only(), DocVal::Node(b.req("ca")?))?;
            if let Some(v) = b.get("cave_only") {
                v.integer(1).map_err(|e| format!("cave_only: {e}"))?;
            }
            let overworld = parse_biome_matrix_names(b, "overworld", 6)?;
            let caves = parse_biome_matrix_names(b, "caves", 4)?;
            if overworld.is_empty() && caves.is_empty() {
                return Err("at least one of overworld and caves must have biome rows".into());
            }
            Ok(Box::new(TerrainStage {
                stage_index: pos,
                level,
                mountain_height,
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
                "walls",
                "scan_state",
            ])?;
            let level = req_level(b, n)?;
            if b.items("chance")?.len() != 3 {
                return Err("chance: expected 3 band values".into());
            }
            for (_, cfg) in b.req("walls")?.entries()? {
                if cfg.get("choices").is_some() {
                    cfg.keys(&["choices"])?;
                } else {
                    cfg.keys(&["specials", "order"])?;
                    cfg.req("specials")?;
                }
            }
            Ok(Box::new(OreStage { level }) as Box<dyn Stage>)
        })()),
        "dock_strip" => Some((|| {
            b.keys(&["stage", "when", "level", "rows", "berths"])?;
            let level = req_level(b, n)?;
            let rows = b.req("rows")?.integer(u16::MAX.into())? as u16;
            let berths = match b.get("berths") {
                Some(v) => spec_decode::decode_berths(
                    &mut ClassicDocReader::syntax_only(),
                    DocVal::Node(v),
                    false,
                    1,
                )?,
                None => vec![],
            };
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
                "budget",
                "mineral_budget",
                "templates",
            ])?;
            let level = req_level(b, n)?;
            if level != 0 {
                return Err(format!(
                    "ruins stage is only allowed on surface level '{}', not '{}'",
                    n.levels[0],
                    n.levels[usize::from(level)]
                ));
            }
            let scope = Scope {
                level: None,
                locals: &[],
            };
            let budget = expression(b.req("budget")?, n, &scope, "budget")?;
            let mineral_budget = expression(b.req("mineral_budget")?, n, &scope, "mineral_budget")?;
            let no_ruin = mask_id(n, level, "no_ruin")?;
            Ok(Box::new(RuinsStage {
                stage_index: pos,
                level,
                budget,
                mineral_budget,
                no_ruin,
            }) as Box<dyn Stage>)
        })()),
        "rivers" => Some((|| {
            let level = req_level(b, n)?;
            spec_decode::decode_rivers(
                &mut ClassicDocReader::syntax_only(),
                DocVal::Node(b),
                RiverKeys::CLASSIC,
                &["stage", "when", "level"],
            )?;
            Ok(Box::new(RiversStage { level }) as Box<dyn Stage>)
        })()),
        "level_links" => Some((|| {
            b.keys(&["stage", "when", "levels"])?;
            if !(2..=3).contains(&n.levels.len()) {
                return Err("level_links requires 2 or 3 levels".into());
            }
            let defaults = levels::default_links();
            parse_level_links(b, n, &mut ClassicDocReader::syntax_only(), &defaults)?;
            let no_ruins = (0..n.levels.len())
                .map(|l| mask_id(n, l as Level, "no_ruin"))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Box::new(LevelLinksStage { no_ruins }) as Box<dyn Stage>)
        })()),
        "fauna" if b.get("mode").and_then(|v| v.text().ok()) == Some("classic") => Some((|| {
            b.keys(&[
                "stage",
                "when",
                "level",
                "mode",
                "chance",
                "upgrade",
                "megafauna",
                "spawners",
                "anomalies",
            ])?;
            let level = req_level(b, n)?;
            compile_scalar_expr(b.req("chance")?, n, "chance")?;
            let upgrade = b.req("upgrade")?;
            upgrade.keys(&["chance"])?;
            compile_scalar_expr(upgrade.req("chance")?, n, "upgrade.chance")?;
            let mega = b.req("megafauna")?;
            mega.keys(&["bands"])?;
            for v in mega.items("bands")? {
                v.integer(2)?;
            }
            let spawners = b.req("spawners")?;
            spawners.keys(&["budget"])?;
            if spawners.items("budget")?.len() != 3 {
                return Err("spawners.budget: expected 3 band values".into());
            }
            let anomalies = b.req("anomalies")?;
            anomalies.keys(&["budget", "list"])?;
            if anomalies.items("budget")?.len() != 3 {
                return Err("anomalies.budget: expected 3 band values".into());
            }
            for pair in anomalies.items("list")? {
                let [item, weight] = pair.list()? else {
                    return Err("anomalies.list: expected [path, weight]".into());
                };
                item.text()?;
                if weight.integer(u32::MAX)? == 0 {
                    return Err("anomalies.list: weight must be positive".into());
                }
            }
            Ok(Box::new(ClassicFaunaStage { level }) as Box<dyn Stage>)
        })()),
        _ => None,
    }
}
