use super::{
    doc::{Node, Recipe},
    run,
    stage::classic::{ClassicContext, encode_classic},
};
use crate::engine::{
    jobs::{JobSpec, JobSystem, NoCx},
    planet::{
        preview::decode::Paths as PreviewPaths,
        spec::{
            BiomePopulation, BiomeSpec, CaParams, GenParams, Mineral, OrePick, OreProfile, OreSpec,
            PlanetSpec, PlanetSpecV2, Spawn, TileClass, TypeId, ZoneBand,
            emit::{self, GeneratedLevel, Rect},
        },
    },
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const SEEDS_FAST: &[u64] = &[1042, 2718, 7919];
const SEEDS_FULL: &[u64] = &[
    1042, 2718, 7919, 10007, 13337, 20011, 31415, 42000, 43000, 50021, 61803, 73331, 84521, 91237,
    104729, 250007, 500009, 777777, 1234567, 16777215,
];

const REAL_LAVA_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/lava.json");
const REAL_ICE_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/ice.json");
const REAL_SNOW_DEEP_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/snow_deep.json");
const REAL_BEACH_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/beach.json");
const REAL_JUNGLE_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/jungle.json");
const REAL_WASTELAND_JSON: &str =
    include_str!("../../../../tests/probes_diff/planet_v2/recipes/wasteland.json");

fn wide_berths() -> Vec<Rect> {
    vec![
        Rect {
            x: 4,
            y: 4,
            width: 56,
            height: 40,
        },
        Rect {
            x: 63,
            y: 4,
            width: 56,
            height: 40,
        },
    ]
}

fn describe_diff(expected: &GeneratedLevel, actual: &GeneratedLevel) -> String {
    if expected.data.width != actual.data.width || expected.data.height != actual.data.height {
        return format!(
            "size differs: expected {}x{}, got {}x{}",
            expected.data.width, expected.data.height, actual.data.width, actual.data.height
        );
    }
    if expected.data.classes != actual.data.classes {
        return format!(
            "classes palette differs: expected {:?}, got {:?}",
            expected.data.classes, actual.data.classes
        );
    }
    if expected.data.area_keys != actual.data.area_keys {
        return format!(
            "area_keys differs: expected {:?}, got {:?}",
            expected.data.area_keys, actual.data.area_keys
        );
    }
    let w = usize::from(expected.data.width);
    for (i, (a, b)) in expected
        .data
        .cells
        .iter()
        .zip(&actual.data.cells)
        .enumerate()
    {
        if a != b {
            return format!(
                "first differing cell at ({},{}) [idx {i}]: expected {:?}, got {:?}",
                i % w,
                i / w,
                a,
                b
            );
        }
    }
    for (a, b) in expected.data.columns.iter().zip(&actual.data.columns) {
        if a != b {
            return format!(
                "column '{}' differs (len {} vs {})",
                a.name,
                a.bytes.len(),
                b.bytes.len()
            );
        }
    }
    if expected.plans != actual.plans {
        return format!(
            "plans differ: objects {}/{}, mobs {}/{}, spawners {}/{}, megafauna {}/{}, anomalies {}/{}, ruins {}/{}, links {}/{}, eager {}/{}, bleed {}/{}",
            expected.plans.objects.len(),
            actual.plans.objects.len(),
            expected.plans.mobs.len(),
            actual.plans.mobs.len(),
            expected.plans.spawners.len(),
            actual.plans.spawners.len(),
            expected.plans.megafauna.len(),
            actual.plans.megafauna.len(),
            expected.plans.anomalies.len(),
            actual.plans.anomalies.len(),
            expected.plans.ruins.len(),
            actual.plans.ruins.len(),
            expected.plans.links.len(),
            actual.plans.links.len(),
            expected.plans.eager.len(),
            actual.plans.eager.len(),
            expected.plans.bleed.len(),
            actual.plans.bleed.len(),
        );
    }
    "other GeneratedLevel metadata differs".into()
}

fn path_tag(path: &str) -> u8 {
    if path == "/mob" || path.starts_with("/mob/") {
        8
    } else if path == "/obj" || path.starts_with("/obj/") {
        9
    } else if path == "/turf" || path.starts_with("/turf/") {
        10
    } else if path == "/area" || path.starts_with("/area/") {
        11
    } else {
        32
    }
}

fn lexical_ancestors(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let mut out = Vec::with_capacity(parts.len() + 3);
    for i in (1..=parts.len()).rev() {
        out.push(format!("/{}", parts[..i].join("/")));
    }
    match parts[0] {
        "obj" | "mob" => {
            out.push("/atom/movable".into());
            out.push("/atom".into());
            out.push("/datum".into());
        }
        "turf" | "area" => {
            out.push("/atom".into());
            out.push("/datum".into());
        }
        _ => {}
    }
    out
}

fn collect_paths(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::String(s) if s.starts_with('/') => {
            out.insert(s.clone());
        }
        Value::Array(items) => {
            for item in items {
                collect_paths(item, out);
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                if k.starts_with('/') {
                    out.insert(k.clone());
                }
                collect_paths(val, out);
            }
        }
        _ => {}
    }
}

fn build_appearances(v2: &Value) -> Value {
    let mut all = BTreeSet::new();
    collect_paths(v2, &mut all);
    let mut map = Map::new();
    for path in all {
        map.insert(path.clone(), json!({ "ancestors": lexical_ancestors(&path) }));
    }
    Value::Object(map)
}

fn biome_short_id(path: &str, used: &mut BTreeSet<String>) -> String {
    let base = path
        .strip_prefix("/datum/biome/")
        .unwrap_or(path.trim_start_matches('/'))
        .replace('/', "_");
    let base = if base.is_empty() {
        "biome".to_owned()
    } else {
        base
    };
    let mut candidate = base.clone();
    let mut suffix = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!("{base}_{suffix}");
        suffix += 1;
    }
    candidate
}

fn weight_pairs(v: &Value) -> Vec<Value> {
    let Some(obj) = v.as_object() else {
        return vec![];
    };
    obj.iter().map(|(k, w)| json!([k, w])).collect()
}

fn v2_json_to_classic_recipe(v2: &Value, levels: u8, berths: &[Rect]) -> Value {
    let level_ids: Vec<&str> = match levels {
        1 => vec!["surface"],
        2 => vec!["surface", "caverns"],
        3 => vec!["surface", "caverns", "deep"],
        _ => panic!("unsupported classic level count {levels}"),
    };
    let mut kinds = Map::new();
    for &lv in &level_ids {
        kinds.insert(lv.into(), json!("turfs"));
    }

    let bands = v2["bands"].as_array().expect("v2 bands");
    let mut params = Map::new();
    params.insert("mountain_height".into(), v2["mountain_height"].clone());
    params.insert(
        "mob_chance_mult".into(),
        json!([
            bands[0]["mob_chance_mult"],
            bands[1]["mob_chance_mult"],
            bands[2]["mob_chance_mult"],
        ]),
    );
    params.insert(
        "mob_upgrade".into(),
        json!([
            bands[0]["mob_upgrade_prob"],
            bands[1]["mob_upgrade_prob"],
            bands[2]["mob_upgrade_prob"],
        ]),
    );
    if let Some(ruins) = v2.get("ruins").filter(|v| v.is_object()) {
        params.insert("ruin_budget".into(), ruins["budget"].clone());
    }

    let mut biome_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut used_ids: BTreeSet<String> = BTreeSet::new();
    let mut biomes_doc = Map::new();
    for entry in v2["biomes"].as_array().expect("v2 biomes") {
        let key = entry["key"].as_str().expect("biome key");
        let bid = biome_short_id(key, &mut used_ids);
        biome_ids.insert(key.to_owned(), bid.clone());
        let mut row = Map::new();
        row.insert("key".into(), json!(key));
        row.insert("open".into(), json!(weight_pairs(&entry["open"])));
        let closed = weight_pairs(&entry["closed"]);
        if !closed.is_empty() {
            row.insert("closed".into(), json!(closed));
        }
        let flora = weight_pairs(&entry["flora"]);
        if !flora.is_empty() {
            row.insert(
                "flora".into(),
                json!({"chance": entry["flora_chance"], "list": flora}),
            );
        }
        let features = weight_pairs(&entry["features"]);
        if !features.is_empty() {
            row.insert(
                "features".into(),
                json!({"chance": entry["feature_chance"], "list": features}),
            );
        }
        let mobs = weight_pairs(&entry["mobs"]);
        if !mobs.is_empty() {
            row.insert(
                "mobs".into(),
                json!({"chance": entry["mob_chance"], "list": mobs}),
            );
        }
        let dangerous = weight_pairs(&entry["dangerous"]);
        if !dangerous.is_empty() {
            row.insert("dangerous".into(), json!(dangerous));
        }
        let megafauna = weight_pairs(&entry["megafauna"]);
        if !megafauna.is_empty() {
            row.insert("megafauna".into(), json!(megafauna));
        }
        biomes_doc.insert(bid, Value::Object(row));
    }

    let map_matrix = |v: &Value| -> Option<Value> {
        let rows = v.as_array()?;
        if rows.is_empty() {
            return None;
        }
        Some(Value::Array(
            rows.iter()
                .map(|r| {
                    Value::Array(
                        r.as_array()
                            .unwrap()
                            .iter()
                            .map(|cell| {
                                let k = cell.as_str().unwrap();
                                json!(biome_ids[k])
                            })
                            .collect(),
                    )
                })
                .collect(),
        ))
    };
    let overworld_table = map_matrix(&v2["overworld"]);
    let cave_table = map_matrix(&v2["caves"]);

    let ca = v2["ca"].as_array().expect("v2 ca");
    let custom_levels = v2.get("level_specs").and_then(Value::as_array);
    let base_dock_rows = v2["dock_strip_rows"].as_u64().unwrap_or(0);

    // Ore stage base (mirrors planet_classic_recipe.dm:164-245).
    let ore_stage_base = v2.get("ore").and_then(|ore| {
        let walls_in = ore.get("walls")?.as_object()?;
        if walls_in.is_empty() {
            return None;
        }
        let minerals_in = ore.get("minerals").and_then(Value::as_object);
        let mut chances = json!([8, 12, 16]);
        let mut profile = Map::new();
        let mut spread = Map::new();
        let mut scan_state = Map::new();
        let mut walls_out = Map::new();
        if let Some(mins) = minerals_in {
            for (path, mdata) in mins {
                if let Some(sc) = mdata.get("spread_chance").and_then(Value::as_u64)
                    && sc > 0
                {
                    spread.insert(path.clone(), json!(sc));
                }
                if let Some(ss) = mdata.get("scan_state").and_then(Value::as_str) {
                    scan_state.insert(path.clone(), json!(ss));
                }
            }
        }
        let mut first_wall = true;
        for (wall_path, profiles_val) in walls_in {
            let profiles = profiles_val.as_array().unwrap();
            if first_wall {
                chances = json!([
                    profiles[0]["chance"],
                    profiles[1]["chance"],
                    profiles[2]["chance"]
                ]);
                first_wall = false;
            }
            let p1 = profiles[0]["choices"].as_object();
            let p2 = profiles[1]["choices"].as_object();
            let p3 = profiles[2]["choices"].as_object();
            let mut matches_profile = p1.is_some() && p2.is_some() && p3.is_some();
            let mut specials = Vec::new();
            let mut order = Vec::new();
            if matches_profile {
                let (m1, m2, m3) = (p1.unwrap(), p2.unwrap(), p3.unwrap());
                let k1: Vec<&String> = m1.keys().collect();
                let k2: Vec<&String> = m2.keys().collect();
                let k3: Vec<&String> = m3.keys().collect();
                if k1 != k2 || k1 != k3 {
                    matches_profile = false;
                } else {
                    for k in k1 {
                        order.push(json!(k));
                        if k.starts_with("/turf/") {
                            let w1 = &m1[k];
                            if &m2[k] != w1 || &m3[k] != w1 {
                                matches_profile = false;
                                break;
                            }
                            specials.push(json!([k, w1]));
                        } else {
                            let tri = json!([m1[k], m2[k], m3[k]]);
                            if let Some(existing) = profile.get(k) {
                                if existing != &tri {
                                    matches_profile = false;
                                    break;
                                }
                            } else {
                                profile.insert(k.clone(), tri);
                            }
                        }
                    }
                }
            }
            if matches_profile {
                walls_out.insert(
                    wall_path.clone(),
                    json!({"specials": specials, "order": order}),
                );
            } else {
                let mut band_choices = Vec::new();
                for prof in profiles {
                    band_choices.push(Value::Array(weight_pairs(&prof["choices"])));
                }
                walls_out.insert(wall_path.clone(), json!({"choices": band_choices}));
            }
        }
        Some(json!({
            "stage": "ore",
            "chance": chances,
            "profile": profile,
            "spread": spread,
            "scan_state": scan_state,
            "walls": walls_out,
        }))
    });

    let rivers_stage_base = v2.get("rivers").filter(|v| v.is_object()).map(|riv| {
        let mut obj = Map::new();
        obj.insert("stage".into(), json!("rivers"));
        obj.insert("turf".into(), riv["turf_type"].clone());
        obj.insert("nodes".into(), riv["node_count"].clone());
        obj.insert("spread".into(), riv["spread_chance"].clone());
        obj.insert("loss".into(), riv["spread_loss"].clone());
        obj.insert("detour".into(), riv["detour_chance"].clone());
        if let Some(rbiomes) = riv.get("biomes").and_then(Value::as_array) {
            let mapped: Vec<Value> = rbiomes
                .iter()
                .map(|b| {
                    let s = b.as_str().unwrap();
                    json!(biome_ids.get(s).map(String::as_str).unwrap_or(s))
                })
                .collect();
            obj.insert("biomes".into(), Value::Array(mapped));
        }
        Value::Object(obj)
    });

    let ruins_info = v2.get("ruins").filter(|v| v.is_object()).map(|r| {
        let templates = r["templates"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        (r["mineral_budget"].clone(), templates)
    });

    let mut stages: Vec<Value> = Vec::new();
    let mut link_rows: Vec<Value> = Vec::new();

    for (d, &lv) in level_ids.iter().enumerate() {
        let mut cave_only = d > 0;
        let mut fill = (ca[0].as_u64().unwrap() + 5 * d as u64).min(100);
        let mut allow_rivers = d == 0;
        let mut dock_rows = if d == 0 { base_dock_rows } else { 0 };
        let mut links_down = 2u64;
        let mut link_spacing = 12u64;
        let mut link_type: Option<String> = None;
        let mut landing_turf: Option<String> = None;

        if let Some(override_row) = custom_levels.and_then(|rows| rows.get(d)) {
            if let Some(v) = override_row.get("cave_only") {
                cave_only = v.as_bool().unwrap_or_else(|| v.as_u64().unwrap_or(0) != 0);
            }
            if let Some(v) = override_row.get("initial_closed_chance").and_then(Value::as_u64) {
                fill = v;
            }
            if let Some(v) = override_row.get("rivers") {
                allow_rivers = v.as_bool().unwrap_or_else(|| v.as_u64().unwrap_or(0) != 0);
            }
            if let Some(v) = override_row.get("dock_strip_rows").and_then(Value::as_u64) {
                dock_rows = v;
            }
            if let Some(v) = override_row.get("links_down").and_then(Value::as_u64) {
                links_down = v;
            }
            if let Some(v) = override_row.get("link_spacing").and_then(Value::as_u64) {
                link_spacing = v;
            }
            if let Some(v) = override_row.get("link_type").and_then(Value::as_str) {
                link_type = Some(v.to_owned());
            }
            if let Some(v) = override_row.get("landing_turf").and_then(Value::as_str) {
                landing_turf = Some(v.to_owned());
            }
        }

        stages.push(json!({
            "stage": "classic_climate",
            "level": lv,
            "zoom": v2["perlin_zoom"],
            "out": {"heat": "heat", "humidity": "humidity", "height": "height"},
        }));
        if cave_table.is_some() {
            stages.push(json!({
                "stage": "automaton",
                "level": lv,
                "out": "closed",
                "fill": fill,
                "iterations": ca[1],
                "birth": ca[2],
                "death": ca[3],
            }));
        }
        let cave_expr = if cave_only {
            json!(1)
        } else if cave_table.is_some() {
            json!("height > mountain_height")
        } else {
            json!(0)
        };
        stages.push(json!({
            "stage": "fields",
            "level": lv,
            "set": [["cave", cave_expr]],
        }));
        stages.push(json!({
            "stage": "bands", "level": lv, "out": "heat_band", "field": "heat", "shares": v2["heat_shares"],
        }));
        stages.push(json!({
            "stage": "bands", "level": lv, "out": "cave_band", "field": "heat", "shares": v2["cave_heat_shares"],
        }));
        stages.push(json!({
            "stage": "bands", "level": lv, "out": "humid_band", "field": "humidity", "shares": v2["humidity_shares"],
        }));
        let mut biome_rules = Vec::new();
        if let Some(ct) = &cave_table {
            if cave_only || overworld_table.is_none() {
                biome_rules.push(json!({"rows": "cave_band", "cols": "humid_band", "table": ct}));
            } else {
                biome_rules
                    .push(json!({"when": "cave", "rows": "cave_band", "cols": "humid_band", "table": ct}));
            }
        }
        if !cave_only
            && let Some(ot) = &overworld_table
        {
            biome_rules.push(json!({"rows": "heat_band", "cols": "humid_band", "table": ot}));
        }
        stages.push(json!({
            "stage": "biome", "level": lv, "out": "biome", "rules": biome_rules,
        }));
        stages.push(json!({
            "stage": "terrain",
            "level": lv,
            "biome": "biome",
            "closed": "closed",
            "cave": "cave",
        }));
        if let Some(base) = &ore_stage_base {
            let mut st = base.clone();
            st.as_object_mut().unwrap().insert("level".into(), json!(lv));
            stages.push(st);
        }
        let mut dock_stage = json!({
            "stage": "dock_strip",
            "level": lv,
            "rows": dock_rows,
        });
        if d == 0 && !berths.is_empty() {
            let b_arr: Vec<Value> = berths
                .iter()
                .map(|r| json!({"x": r.x, "y": r.y, "width": r.width, "height": r.height}))
                .collect();
            dock_stage
                .as_object_mut()
                .unwrap()
                .insert("berths".into(), Value::Array(b_arr));
        }
        stages.push(dock_stage);

        if d == 0
            && let Some((min_budget, templates)) = &ruins_info
        {
            let mut rs = json!({
                "stage": "ruins",
                "level": lv,
                "budget": "ruin_budget",
                "mineral_budget": min_budget,
                "templates": templates,
            });
            if levels > 1 {
                rs.as_object_mut().unwrap().insert("repair".into(), json!(1));
            }
            stages.push(rs);
        }
        if allow_rivers
            && let Some(base) = &rivers_stage_base
        {
            let mut st = base.clone();
            st.as_object_mut().unwrap().insert("level".into(), json!(lv));
            stages.push(st);
        }

        if levels > 1 {
            let mut lrow = Map::new();
            lrow.insert("level".into(), json!(lv));
            lrow.insert("links_down".into(), json!(links_down));
            lrow.insert("link_spacing".into(), json!(link_spacing));
            if let Some(lt) = link_type {
                lrow.insert("link_type".into(), json!(lt));
            }
            if let Some(lt) = landing_turf {
                lrow.insert("landing_turf".into(), json!(lt));
            }
            link_rows.push(Value::Object(lrow));
        }
    }

    if levels > 1 {
        stages.push(json!({"stage": "level_links", "levels": link_rows}));
    }

    let anomalies_pairs = weight_pairs(&bands[0]["anomalies"]);
    let mega_bands: Vec<u8> = (0..3u8)
        .filter(|&b| {
            let v = &bands[usize::from(b)]["megafauna_allowed"];
            v.as_bool().unwrap_or_else(|| v.as_u64().unwrap_or(0) != 0)
        })
        .collect();

    for &lv in &level_ids {
        stages.push(json!({
            "stage": "fauna",
            "level": lv,
            "mode": "classic",
            "chance": "mob_chance_mult",
            "upgrade": {"chance": "mob_upgrade"},
            "megafauna": {"bands": mega_bands},
            "spawners": {
                "budget": [bands[0]["spawner_budget"], bands[1]["spawner_budget"], bands[2]["spawner_budget"]],
            },
            "anomalies": {
                "budget": [bands[0]["anomaly_budget"], bands[1]["anomaly_budget"], bands[2]["anomaly_budget"]],
                "list": anomalies_pairs,
            },
        }));
    }

    json!({
        "recipe": 1,
        "name": v2["name"],
        "sizes": {"min": 16, "max": 510},
        "levels": level_ids,
        "params": params,
        "kinds": kinds,
        "layers": {
            "fields": ["heat", "humidity", "height"],
            "masks": ["cave", "closed"],
            "tags": {
                "heat_band":  {"levels": level_ids, "values": ["coldest", "cold", "warm", "temperate", "hot", "hottest"]},
                "cave_band":  {"levels": level_ids, "values": ["coldest_cave", "cold_cave", "warm_cave", "hot_cave"]},
                "humid_band": {"levels": level_ids, "values": ["lowest", "low", "medium", "high", "highest"]},
                "biome":      {"levels": level_ids, "values": "biomes"},
            },
        },
        "areas": {
            "surface": "/area/overmap_encounter/planetoid/surface",
            "cave": "/area/overmap_encounter/planetoid/cave",
        },
        "biomes": biomes_doc,
        "stages": stages,
    })
}

pub(super) struct Fixture {
    pub name: &'static str,
    pub spec: PlanetSpecV2,
    pub doc_json: String,
    pub paths: BTreeMap<String, (u8, TypeId)>,
    pub mineral_scans: BTreeMap<TypeId, String>,
    pub id_to_path: BTreeMap<TypeId, String>,
    pub levels: u8,
}

impl Fixture {
    fn from_real_v2(name: &'static str, raw_json: &str, levels: u8, berths: Vec<Rect>) -> Self {
        let v2: Value = serde_json::from_str(raw_json).expect("valid real v2 planet JSON");
        let appearances = build_appearances(&v2);
        let mut preview_paths = PreviewPaths::new(&appearances);
        let mut spec = preview_paths
            .decode(&v2)
            .unwrap_or_else(|e| panic!("{name}: preview decode failed: {e}"));
        spec.wide_docks = berths.clone();

        let recipe_val = v2_json_to_classic_recipe(&v2, levels, &berths);
        let doc_json = serde_json::to_string(&recipe_val).unwrap();

        let mut paths = BTreeMap::new();
        let mut id_to_path = BTreeMap::new();
        let mut next_id = 0u32;
        for (p, id) in preview_paths.all_paths() {
            paths.insert(p.to_owned(), (path_tag(p), id));
            id_to_path.insert(id, p.to_owned());
            next_id = next_id.max(id + 1);
        }
        // Ensure recipe-only paths (areas, sentinel base paths) exist in palette too.
        let mut extra = BTreeSet::new();
        collect_paths(&recipe_val, &mut extra);
        for p in extra {
            if !paths.contains_key(&p) {
                let id = next_id;
                next_id += 1;
                paths.insert(p.clone(), (path_tag(&p), id));
                id_to_path.insert(id, p);
            }
        }
        let mineral_scans = spec
            .ore
            .minerals
            .iter()
            .map(|(&id, m)| (id, m.scan_state.clone()))
            .collect();

        Self {
            name,
            spec,
            doc_json,
            paths,
            mineral_scans,
            id_to_path,
            levels,
        }
    }

    fn build_recipe(&self) -> Arc<Recipe> {
        let doc = Node::json(&self.doc_json).expect("valid classic recipe JSON");
        let palette_keys: Vec<String> = self.paths.keys().cloned().collect();
        let mut recipe = Recipe::decode_with(&doc, Some(&palette_keys), &[])
            .unwrap_or_else(|e| panic!("{}: Recipe::decode_with failed: {e}", self.name));
        let mut classify = |id: TypeId, parents: &mut BTreeMap<TypeId, Vec<TypeId>>| -> Spawn {
            let chain = self
                .spec
                .structure_parents
                .get(&id)
                .cloned()
                .unwrap_or_else(|| vec![id]);
            let spawn = chain
                .iter()
                .find_map(|parent| match self.id_to_path.get(parent).map(String::as_str) {
                    Some("/obj/structure/ladder") => Some(Spawn::Ladder(id)),
                    Some("/obj/structure/spawner") => Some(Spawn::Spawner(id)),
                    Some("/obj/structure") => Some(Spawn::Structure(id)),
                    _ => None,
                })
                .unwrap_or(Spawn::Type(id));
            parents.insert(id, chain);
            spawn
        };
        let ctx = ClassicContext::build(
            &doc,
            &recipe,
            &self.paths,
            self.spec.tile_classes.clone(),
            self.spec.smooth_areas.clone(),
            self.mineral_scans.clone(),
            &mut classify,
        )
        .unwrap_or_else(|e| panic!("{}: ClassicContext::build failed: {e}", self.name));
        recipe.classic = Some(Arc::new(ctx));
        Arc::new(recipe)
    }

    fn verify(&self, sizes: &[u16], seeds: &[u64], verbose: bool) {
        let recipe = self.build_recipe();
        let ctx = recipe.classic.as_ref().unwrap();
        let mut passed = 0usize;
        for &size in sizes {
            for band in 0..=2u8 {
                for &seed in seeds {
                    let params = GenParams {
                        levels: self.levels,
                        seed,
                        width: size,
                        height: size,
                        band,
                    };
                    let classic_res = emit::generate(&self.spec, &params, &NoCx(seed));
                    let recipe_res = run::generate(&recipe, size, size, band, &NoCx(seed))
                        .map_err(|e| e.to_string())
                        .and_then(|mut out| encode_classic(&mut out.layers, ctx, seed, &NoCx(seed)));
                    match (classic_res, recipe_res) {
                        (Err(ec), Err(er)) => panic!(
                            "{}: both classic ({ec}) and recipe ({er}) failed at size={size} band={band} seed={seed}",
                            self.name
                        ),
                        (Err(ec), Ok(_)) => panic!(
                            "{}: classic failed ({ec}) but recipe succeeded at size={size} band={band} seed={seed}",
                            self.name
                        ),
                        (Ok(_), Err(er)) => panic!(
                            "{}: classic succeeded but recipe failed ({er}) at size={size} band={band} seed={seed}",
                            self.name
                        ),
                        (Ok(classic), Ok((levels, hash, _))) => {
                            assert_eq!(
                                classic.levels.len(),
                                levels.len(),
                                "{}: level count mismatch at size={size} band={band} seed={seed}",
                                self.name
                            );
                            for (d, (exp, got)) in classic.levels.iter().zip(&levels).enumerate() {
                                if exp != got {
                                    panic!(
                                        "{}: byte mismatch at size={size} band={band} seed={seed} depth={}: {}",
                                        self.name,
                                        d + 1,
                                        describe_diff(exp, got)
                                    );
                                }
                            }
                            assert_eq!(
                                classic.hash, hash,
                                "{}: hash mismatch at size={size} band={band} seed={seed}: classic={:016x} recipe={:016x}",
                                self.name, classic.hash, hash
                            );
                            passed += 1;
                            if verbose {
                                println!(
                                    "PASS planet={} levels={} size={} band={} seed={} hash={:016x} ruins={} objects={} mobs={} links={}",
                                    self.name,
                                    self.levels,
                                    size,
                                    band,
                                    seed,
                                    hash,
                                    levels[0].plans.ruins.len(),
                                    levels.iter().map(|l| l.plans.objects.len()).sum::<usize>(),
                                    levels.iter().map(|l| l.plans.mobs.len()).sum::<usize>(),
                                    levels.iter().map(|l| l.plans.links.len()).sum::<usize>(),
                                );
                            }
                        }
                    }
                }
            }
        }
        // Confirm worker-pool determinism matches single-threaded NoCx on first seed/size.
        let size = sizes[0];
        let seed = seeds[0];
        let expected = emit::generate(
            &self.spec,
            &GenParams {
                levels: self.levels,
                seed,
                width: size,
                height: size,
                band: 1,
            },
            &NoCx(seed),
        )
        .expect("pooled reference seed generates cleanly")
        .hash;
        let pool = JobSystem::new(4);
        let (tx, rx) = mpsc::channel();
        let r = recipe.clone();
        pool.submit(
            0,
            JobSpec {
                system: "recipe",
                seed,
                deadline_tick: None,
                latency_ticks: None,
                bytes_hint: 0,
                run: Box::new(move |cx| {
                    let mut out =
                        run::generate(&r, size, size, 1, cx).map_err(|e| e.to_string())?;
                    let (_, hash, _) =
                        encode_classic(&mut out.layers, r.classic.as_ref().unwrap(), seed, cx)?;
                    tx.send(hash).unwrap();
                    Ok(Box::new(()))
                }),
            },
        )
        .unwrap();
        let pooled = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(expected, pooled, "{}: pooled hash diverged", self.name);
        if verbose {
            println!(
                "SUMMARY planet={} levels={} sizes={:?} bands=0..=2 seeds={} total_checks={} ALL_EQUAL",
                self.name,
                self.levels,
                sizes,
                seeds.len(),
                passed
            );
        }
    }
}

fn lava_fixture() -> Fixture {
    let f = Fixture::from_real_v2("lava", REAL_LAVA_JSON, 1, wide_berths());
    assert_eq!(f.spec.terrain.biomes.len(), 2);
    f
}

fn snow_fixture() -> Fixture {
    let f = Fixture::from_real_v2("snow", REAL_ICE_JSON, 1, wide_berths());
    assert_eq!(f.spec.terrain.biomes.len(), 13);
    f
}

fn snow_deep_fixture() -> Fixture {
    let f = Fixture::from_real_v2("snow_deep", REAL_SNOW_DEEP_JSON, 3, vec![]);
    assert_eq!(f.spec.terrain.biomes.len(), 13);
    assert_eq!(f.spec.ruins.entries.len(), 14);
    f
}

fn beach_fixture() -> Fixture {
    let f = Fixture::from_real_v2("beach", REAL_BEACH_JSON, 1, wide_berths());
    assert_eq!(f.spec.terrain.biomes.len(), 10);
    f
}

fn jungle_fixture() -> Fixture {
    let f = Fixture::from_real_v2("jungle", REAL_JUNGLE_JSON, 1, wide_berths());
    assert_eq!(f.spec.terrain.biomes.len(), 10);
    f
}

fn wasteland_fixture() -> Fixture {
    let f = Fixture::from_real_v2("wasteland", REAL_WASTELAND_JSON, 1, wide_berths());
    assert_eq!(f.spec.terrain.biomes.len(), 8);
    f
}

#[test]
fn lava_classic_recipe_matches_planet_define() {
    lava_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_lava_20x3() {
    lava_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
fn snow_classic_recipe_matches_planet_define() {
    snow_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
fn snow_deep_classic_recipe_matches_planet_define() {
    snow_deep_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_snow_20x3() {
    snow_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
#[ignore]
fn proof_snow_deep_20x3() {
    snow_deep_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
fn beach_classic_recipe_matches_planet_define() {
    beach_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_beach_20x3() {
    beach_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
fn jungle_classic_recipe_matches_planet_define() {
    jungle_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_jungle_20x3() {
    jungle_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
fn wasteland_classic_recipe_matches_planet_define() {
    wasteland_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_wasteland_20x3() {
    wasteland_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
}

#[test]
fn landing_turf_classic_recipe_matches_planet_define() {
    let mut v2: Value = serde_json::from_str(REAL_SNOW_DEEP_JSON).unwrap();
    // Remove ruins so every 64x64 test seed connects cleanly, and set a custom landing_turf.
    v2.as_object_mut().unwrap().remove("ruins");
    let custom_landing = "/turf/open/floor/plating/landing_pad";
    v2["tile_classes"].as_object_mut().unwrap().insert(
        custom_landing.into(),
        json!({
            "dense": 0, "opaque": 0, "gas": "o2=21", "turf_flags": 0,
            "indestructible_floor": 0, "smoothing_flags": 0,
            "smoothing_groups": [], "can_smooth_with": [],
            "base_icon_state": "landing", "image": 0, "icon_variants": []
        }),
    );
    let specs = v2["level_specs"].as_array_mut().unwrap();
    specs[0].as_object_mut().unwrap().insert("landing_turf".into(), json!(custom_landing));
    specs[1].as_object_mut().unwrap().insert("landing_turf".into(), json!(custom_landing));

    let raw = serde_json::to_string(&v2).unwrap();
    let fixture = Fixture::from_real_v2("snow_landing_turf", &raw, 2, vec![]);
    fixture.verify(&[64], SEEDS_FAST, false);

    // Confirm custom landing_turf was actually placed at the link coordinates.
    let landing_id = fixture.paths[custom_landing].1;
    let recipe = fixture.build_recipe();
    let mut out = run::generate(&recipe, 64, 64, 1, &NoCx(1042)).unwrap();
    let (levels, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, &NoCx(1042))
            .unwrap();
    assert!(!levels[0].plans.links.is_empty());
    for &(cell, _) in &levels[0].plans.links {
        for lv in &levels {
            let class_idx = usize::from(lv.data.cells[cell as usize].class);
            assert_eq!(lv.data.classes[class_idx], landing_id);
        }
    }
}

#[test]
fn river_biome_filter_classic_recipe_matches_planet_define() {
    let mut v2: Value = serde_json::from_str(REAL_ICE_JSON).unwrap();
    // Filter rivers to two specific surface biomes out of the 13 snow biomes.
    let allowed = [
        "/datum/biome/snow",
        "/datum/biome/snow/forest",
    ];
    v2["rivers"]
        .as_object_mut()
        .unwrap()
        .insert("biomes".into(), json!(allowed));
    let raw = serde_json::to_string(&v2).unwrap();
    let fixture = Fixture::from_real_v2("snow_river_filter", &raw, 1, vec![]);
    fixture.verify(&[123], SEEDS_FAST, false);

    // Confirm rivers actually carved and every river cell belongs to an allowed biome.
    let allowed_ids: BTreeSet<TypeId> = allowed.iter().map(|&p| fixture.paths[p].1).collect();
    let recipe = fixture.build_recipe();
    let mut out = run::generate(&recipe, 123, 123, 1, &NoCx(1042)).unwrap();
    let (levels, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, &NoCx(1042))
            .unwrap();
    let lv = &levels[0];
    let river_bits = &lv
        .data
        .columns
        .iter()
        .find(|c| c.name == "planet_river")
        .unwrap()
        .bytes;
    let biome_col = &lv
        .data
        .columns
        .iter()
        .find(|c| c.name == "generating_biome")
        .unwrap()
        .bytes;
    let mut river_count = 0usize;
    for (c, &b_idx) in biome_col.iter().enumerate() {
        if river_bits[c / 8] & (1 << (c % 8)) != 0 {
            river_count += 1;
            let b_key = lv.biome_keys[usize::from(b_idx)];
            assert!(
                allowed_ids.contains(&b_key),
                "river cell {c} carved outside allowed biomes"
            );
        }
    }
    assert!(river_count > 0, "expected filtered rivers to carve cells");
}

#[test]
fn explicit_ore_choices_and_scan_override_matches_planet_define() {
    let (paths, classes, scans) = minimal_classic_env();
    let floor = paths["/turf/open/floor"].1;
    let rock = paths["/turf/closed/rock"].1;
    let special_a = paths["/turf/closed/special_a"].1;
    let iron = paths["/obj/ore/iron"].1;
    let b_surf = paths["/datum/biome/surface"].1;
    let b_cave = paths["/datum/biome/cave"].1;

    let mut spec = PlanetSpecV2::new(PlanetSpec {
        v: 2,
        name: "/datum/planet/ore_choices".into(),
        mountain_height: 0.0,
        perlin_zoom: 25.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25.; 4],
        humidity_shares: vec![20.; 5],
        ca: CaParams {
            initial_closed_chance: 65,
            iterations: 4,
            birth_limit: 4,
            death_limit: 3,
        },
        biomes: vec![
            BiomeSpec {
                key: b_surf,
                open: vec![(floor, 1)],
                closed: vec![],
            },
            BiomeSpec {
                key: b_cave,
                open: vec![(floor, 1)],
                closed: vec![(rock, 1)],
            },
        ],
        overworld: vec![],
        caves: vec![vec![1; 5]; 4],
    })
    .unwrap();
    spec.tile_classes = classes.clone();
    spec.ore = OreSpec {
        walls: BTreeMap::from([(
            rock,
            [
                OreProfile {
                    chance: 20,
                    choices: vec![(OrePick::Mineral(iron), 5), (OrePick::SpecialTurf(special_a), 2)],
                },
                OreProfile {
                    chance: 25,
                    choices: vec![(OrePick::SpecialTurf(special_a), 4), (OrePick::Mineral(iron), 6)],
                },
                OreProfile {
                    chance: 30,
                    choices: vec![(OrePick::Mineral(iron), 8), (OrePick::SpecialTurf(special_a), 5)],
                },
            ],
        )]),
        minerals: BTreeMap::from([(
            iron,
            Mineral {
                spread_chance: 15,
                scan_state: "rock_CustomIron".into(),
            },
        )]),
    };
    spec.bands = ZoneBand::defaults();
    spec.population.insert(b_surf, BiomePopulation::default());
    spec.population.insert(b_cave, BiomePopulation::default());

    let doc_json = r#"{
      "recipe": 1,
      "name": "/datum/planet/ore_choices",
      "sizes": {"min": 16, "max": 64},
      "levels": ["surface"],
      "kinds": {"surface": "turfs"},
      "layers": {
        "fields": ["heat", "humidity", "height"],
        "masks": ["cave", "closed"],
        "tags": {
          "cave_band": {"levels": ["surface"], "values": ["a", "b", "c", "d"]},
          "humid_band": {"levels": ["surface"], "values": ["a", "b", "c", "d", "e"]},
          "biome": {"levels": ["surface"], "values": "biomes"}
        }
      },
      "areas": {"surface": "/area/surface", "cave": "/area/cave"},
      "biomes": {
        "surface": {"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]},
        "cave": {"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}
      },
      "stages": [
        {"stage": "classic_climate", "level": "surface", "zoom": 25, "out": {"heat": "heat", "humidity": "humidity", "height": "height"}},
        {"stage": "automaton", "level": "surface", "out": "closed", "fill": 65, "iterations": 4, "birth": 4, "death": 3},
        {"stage": "fields", "level": "surface", "set": [["cave", 1]]},
        {"stage": "bands", "level": "surface", "out": "cave_band", "field": "heat", "shares": [25, 25, 25, 25]},
        {"stage": "bands", "level": "surface", "out": "humid_band", "field": "humidity", "shares": [20, 20, 20, 20, 20]},
        {"stage": "biome", "level": "surface", "out": "biome", "rules": [
          {"rows": "cave_band", "cols": "humid_band", "table": [
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"]
          ]}
        ]},
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave"},
        {"stage": "ore", "level": "surface", "chance": [20, 25, 30],
         "profile": {"/obj/ore/iron": [5, 6, 8]},
         "spread": {"/obj/ore/iron": 15},
         "scan_state": {"/obj/ore/iron": "rock_CustomIron"},
         "walls": {"/turf/closed/rock": {
           "choices": [
             [["/obj/ore/iron", 5], ["/turf/closed/special_a", 2]],
             [["/turf/closed/special_a", 4], ["/obj/ore/iron", 6]],
             [["/obj/ore/iron", 8], ["/turf/closed/special_a", 5]]
           ]
         }}}
      ]
    }"#;

    let id_to_path: BTreeMap<TypeId, String> =
        paths.iter().map(|(k, &(_, id))| (id, k.clone())).collect();
    let fixture = Fixture {
        name: "ore_choices",
        spec,
        doc_json: doc_json.into(),
        paths,
        mineral_scans: scans,
        id_to_path,
        levels: 1,
    };
    fixture.verify(&[32], SEEDS_FAST, false);
}

fn try_decode_classic(
    doc_json: &str,
    paths: &BTreeMap<String, (u8, TypeId)>,
    tile_classes: BTreeMap<TypeId, TileClass>,
    mineral_scans: BTreeMap<TypeId, String>,
) -> Result<Arc<Recipe>, String> {
    let doc = Node::json(doc_json)?;
    let palette_keys: Vec<String> = paths.keys().cloned().collect();
    let mut recipe = Recipe::decode_with(&doc, Some(&palette_keys), &[])?;
    let ctx = ClassicContext::build(
        &doc,
        &recipe,
        paths,
        tile_classes,
        [None, None],
        mineral_scans,
        &mut |id, parents| {
            parents.insert(id, vec![id]);
            Spawn::Type(id)
        },
    )?;
    recipe.classic = Some(Arc::new(ctx));
    Ok(Arc::new(recipe))
}

fn minimal_classic_env() -> (
    BTreeMap<String, (u8, TypeId)>,
    BTreeMap<TypeId, TileClass>,
    BTreeMap<TypeId, String>,
) {
    let mut paths = BTreeMap::new();
    paths.insert("/area/surface".into(), (11, 10));
    paths.insert("/area/cave".into(), (11, 11));
    paths.insert("/datum/biome/surface".into(), (32, 20));
    paths.insert("/datum/biome/cave".into(), (32, 21));
    paths.insert("/turf/open/floor".into(), (10, 100));
    paths.insert("/turf/closed/rock".into(), (10, 101));
    paths.insert("/turf/open/lava".into(), (10, 102));
    paths.insert("/turf/open/acid".into(), (10, 103));
    paths.insert("/turf/closed/special_a".into(), (10, 104));
    paths.insert("/turf/closed/special_b".into(), (10, 105));
    paths.insert("/obj/ore/iron".into(), (9, 200));
    paths.insert("/obj/structure/stairs".into(), (9, 201));
    paths.insert("/datum/ruin/camp".into(), (32, 300));
    let mut classes = BTreeMap::new();
    classes.insert(100, TileClass::default());
    classes.insert(
        101,
        TileClass {
            dense: true,
            opaque: true,
            mineral_floor: Some(100),
            ..TileClass::default()
        },
    );
    classes.insert(102, TileClass::default());
    classes.insert(
        104,
        TileClass {
            dense: true,
            opaque: true,
            mineral_floor: Some(100),
            ..TileClass::default()
        },
    );
    let mut scans = BTreeMap::new();
    scans.insert(200, "rock_Iron".into());
    (paths, classes, scans)
}

fn minimal_classic_doc(levels: &str, extra_stages: &str) -> String {
    let levels_arr: serde_json::Value = serde_json::from_str(levels).unwrap();
    let names: Vec<&str> = levels_arr
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let kinds = names
        .iter()
        .map(|lv| format!(r#""{lv}": "turfs""#))
        .collect::<Vec<_>>()
        .join(", ");
    let base_stages = names
        .iter()
        .map(|lv| {
            format!(
                r#"{{"stage": "terrain", "level": "{lv}", "biome": "biome", "closed": "closed", "cave": "cave"}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let sep = if extra_stages.is_empty() { "" } else { ", " };
    format!(
        r#"{{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {{"min": 16, "max": 255}},
      "levels": {levels},
      "params": {{"mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40]}},
      "kinds": {{{kinds}}},
      "layers": {{
        "masks": ["cave", "closed"],
        "tags": {{"biome": {{"levels": {levels}, "values": "biomes"}}}}
      }},
      "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
      "biomes": {{
        "surface": {{"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]}},
        "cave": {{"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}}
      }},
      "stages": [{base_stages}{sep}{extra_stages}]
    }}"#
    )
}

#[test]
fn p1_second_rivers_stage_low_or_negative_loss_rejected() {
    let (paths, classes, scans) = minimal_classic_env();
    for bad_loss in ["0", "-5", "9.5"] {
        let doc = minimal_classic_doc(
            r#"["surface"]"#,
            &format!(
                r#"{{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}},
                   {{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": {bad_loss}, "detour": 20}}"#
            ),
        );
        let err = try_decode_classic(&doc, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("expected loss={bad_loss} to be rejected"));
        assert!(err.contains("loss"), "unexpected error: {err}");
    }
}

#[test]
fn p2_second_rivers_stage_single_node_rejected() {
    let (paths, classes, scans) = minimal_classic_env();
    let doc = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20},
           {"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 1, "spread": 25, "loss": 11, "detour": 20}"#,
    );
    let err = try_decode_classic(&doc, &paths, classes, scans)
        .err()
        .expect("nodes=1 must be rejected at definition time");
    assert!(err.contains("nodes"), "unexpected error: {err}");
}

#[test]
fn p3_second_rivers_stage_unregistered_turf_rejected() {
    let (paths, classes, scans) = minimal_classic_env();
    // /turf/open/acid is in paths but absent from tile_classes and differs from the first rivers stage.
    let doc = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20},
           {"stage": "rivers", "level": "surface", "turf": "/turf/open/acid", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}"#,
    );
    let err = try_decode_classic(&doc, &paths, classes, scans)
        .err()
        .expect("conflicting second rivers stage must be rejected at definition time");
    assert!(err.contains("conflicting rivers"), "unexpected error: {err}");
}

#[test]
fn p5_ore_stage_empty_choices_and_conflicting_specials_rejected() {
    let (paths, classes, scans) = minimal_classic_env();
    // Case A: earlier ore stage has empty choices for band 0 while later ore stage is valid.
    let doc_empty = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [0, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": []}}},
           {"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_a", 4]]}}}"#,
    );
    let err = try_decode_classic(&doc_empty, &paths, classes.clone(), scans.clone())
        .err()
        .expect("earlier ore stage with empty band choices must be rejected");
    assert!(err.contains("missing ore choices"), "unexpected error: {err}");

    // Case B: earlier ore stage has another special turf (/turf/closed/special_b) for the same wall.
    let doc_conflict = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_b", 4]]}}},
           {"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_a", 4]]}}}"#,
    );
    let err = try_decode_classic(&doc_conflict, &paths, classes, scans)
        .err()
        .expect("conflicting ore stages must be rejected at definition time");
    assert!(err.contains("conflicting ore"), "unexpected error: {err}");
}

#[test]
fn invalid_or_conflicting_level_links_and_fauna_rejected() {
    let (paths, classes, scans) = minimal_classic_env();
    // Invalid links_down = 0
    let doc_zero = minimal_classic_doc(
        r#"["surface", "caverns"]"#,
        r#"{"stage": "level_links", "levels": [{"level": "surface", "links_down": 0, "link_spacing": 8}, {"level": "caverns", "links_down": 2, "link_spacing": 8}]}"#,
    );
    assert!(try_decode_classic(&doc_zero, &paths, classes.clone(), scans.clone()).is_err());

    // Conflicting second level_links stage
    let doc_dup_links = minimal_classic_doc(
        r#"["surface", "caverns"]"#,
        r#"{"stage": "level_links", "levels": [{"level": "surface", "links_down": 2, "link_spacing": 8}, {"level": "caverns", "links_down": 2, "link_spacing": 8}]},
           {"stage": "level_links", "levels": [{"level": "surface", "links_down": 3, "link_spacing": 8}, {"level": "caverns", "links_down": 2, "link_spacing": 8}]}"#,
    );
    let err = try_decode_classic(&doc_dup_links, &paths, classes.clone(), scans.clone())
        .err()
        .expect("conflicting level_links must be rejected");
    assert!(err.contains("conflicting level_links"), "unexpected error: {err}");

    // level_links on a single-level recipe
    let doc_single = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "level_links", "levels": [{"level": "surface", "links_down": 2, "link_spacing": 8}]}"#,
    );
    assert!(try_decode_classic(&doc_single, &paths, classes.clone(), scans.clone()).is_err());

    // Conflicting fauna bands
    let fauna_a = r#"{"stage": "fauna", "level": "surface", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {"chance": "mob_upgrade"}, "megafauna": {"bands": [1, 2]}, "spawners": {"budget": [3, 3, 3]}, "anomalies": {"budget": [1, 2, 3], "list": []}}"#;
    let fauna_b = r#"{"stage": "fauna", "level": "caverns", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {"chance": "mob_upgrade"}, "megafauna": {"bands": [2]}, "spawners": {"budget": [3, 3, 3]}, "anomalies": {"budget": [1, 2, 3], "list": []}}"#;
    let doc_fauna = minimal_classic_doc(r#"["surface", "caverns"]"#, &format!("{fauna_a}, {fauna_b}"));
    let err = try_decode_classic(&doc_fauna, &paths, classes, scans)
        .err()
        .expect("conflicting classic fauna bands must be rejected");
    assert!(err.contains("conflicting classic fauna"), "unexpected error: {err}");
}

#[test]
fn zero_size_ruin_template_and_berth_rejected_at_definition() {
    let (paths, classes, scans) = minimal_classic_env();
    let doc_ruin = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "ruins", "level": "surface", "budget": 10, "mineral_budget": 0, "templates": [{"type": "/datum/ruin/camp", "id": "camp", "width": 0, "height": 10, "cost": 5, "mineral_cost": 0, "weight": 1, "duplicates": 0, "forced": 0, "unpickable": 0, "exclude": [], "linked": []}]}"#,
    );
    assert!(try_decode_classic(&doc_ruin, &paths, classes.clone(), scans.clone()).is_err());

    let doc_berth = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "dock_strip", "level": "surface", "rows": 4, "berths": [{"x": 1, "y": 1, "width": 0, "height": 4}]}"#,
    );
    assert!(try_decode_classic(&doc_berth, &paths, classes, scans).is_err());
}

#[test]
fn p4_terrain_requires_biomes_section_and_biomes_tag() {
    let (paths, classes, scans) = minimal_classic_env();

    let doc_no_biomes = r#"{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {"min": 16, "max": 64},
      "levels": ["surface"],
      "kinds": {"surface": "turfs"},
      "layers": {
        "masks": ["cave", "closed"],
        "tags": {"biome": {"levels": ["surface"], "values": ["a", "b"]}}
      },
      "areas": {"surface": "/area/surface", "cave": "/area/cave"},
      "stages": [
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave"}
      ]
    }"#;
    let err = try_decode_classic(doc_no_biomes, &paths, classes.clone(), scans.clone())
        .err()
        .expect("terrain without biomes section must be rejected");
    assert!(err.contains("values: \"biomes\""), "unexpected error: {err}");

    for tag_values in [r#"["surface", "cave", "extra"]"#, r#"["cave", "surface"]"#] {
        let doc_custom_tag = format!(
            r#"{{
          "recipe": 1,
          "name": "/datum/planet/test",
          "sizes": {{"min": 16, "max": 64}},
          "levels": ["surface"],
          "kinds": {{"surface": "turfs"}},
          "layers": {{
            "masks": ["cave", "closed"],
            "tags": {{"biome": {{"levels": ["surface"], "values": {tag_values}}}}}
          }},
          "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
          "biomes": {{
            "surface": {{"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]}},
            "cave": {{"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}}
          }},
          "stages": [
            {{"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave"}}
          ]
        }}"#
        );
        let err = try_decode_classic(&doc_custom_tag, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("expected explicit tag values {tag_values} to be rejected"));
        assert!(err.contains("values: \"biomes\""), "unexpected error: {err}");
    }

    let doc_empty_biomes = r#"{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {"min": 16, "max": 64},
      "levels": ["surface"],
      "kinds": {"surface": "turfs"},
      "layers": {
        "masks": ["cave", "closed"],
        "tags": {"biome": {"levels": ["surface"], "values": "biomes"}}
      },
      "areas": {"surface": "/area/surface", "cave": "/area/cave"},
      "biomes": {},
      "stages": [
        {"stage": "terrain", "level": "surface", "biome": "biome", "closed": "closed", "cave": "cave"}
      ]
    }"#;
    assert!(try_decode_classic(doc_empty_biomes, &paths, classes, scans).is_err());
}

#[test]
fn p6_ruins_and_level_links_after_fauna_appear_in_encoded_plans() {
    let (paths, classes, scans) = minimal_classic_env();
    let fauna_for = |lv: &str| {
        format!(
            r#"{{"stage": "fauna", "level": "{lv}", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {{"chance": "mob_upgrade"}}, "megafauna": {{"bands": [1, 2]}}, "spawners": {{"budget": [3, 3, 3]}}, "anomalies": {{"budget": [1, 2, 3], "list": []}}}}"#
        )
    };

    let doc_ruins = minimal_classic_doc(
        r#"["surface"]"#,
        &format!(
            r#"{},
               {{"stage": "ruins", "level": "surface", "budget": 20, "mineral_budget": 0, "templates": [{{"type": "/datum/ruin/camp", "id": "camp", "width": 4, "height": 4, "cost": 5, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []}}]}}"#,
            fauna_for("surface")
        ),
    );
    let recipe = try_decode_classic(&doc_ruins, &paths, classes.clone(), scans.clone()).unwrap();
    let mut out = run::generate(&recipe, 64, 64, 1, &NoCx(1042)).unwrap();
    let (levels, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, &NoCx(1042))
            .unwrap();
    assert_eq!(levels[0].plans.ruins.len(), 1);
    assert_eq!(levels[0].plans.ruins[0].kind, 300);

    let doc_links = minimal_classic_doc(
        r#"["surface", "caverns"]"#,
        &format!(
            r#"{}, {},
               {{"stage": "level_links", "levels": [{{"level": "surface", "links_down": 2, "link_spacing": 6, "link_type": "/obj/structure/stairs"}}, {{"level": "caverns", "links_down": 2, "link_spacing": 6}}]}}"#,
            fauna_for("surface"),
            fauna_for("caverns")
        ),
    );
    let recipe = try_decode_classic(&doc_links, &paths, classes, scans).unwrap();
    let mut out = run::generate(&recipe, 32, 32, 1, &NoCx(1042)).unwrap();
    let (levels, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, &NoCx(1042))
            .unwrap();
    assert_eq!(levels[0].plans.links.len(), 2);
    assert!(levels[0].plans.links.iter().all(|&(_, kind)| kind == Some(201)));
}

#[test]
fn fix7_ignored_classic_keys_and_noop_scatter_rejected() {
    let (paths, classes, scans) = minimal_classic_env();

    // 1. No-op scatter (rolls mode) must be rejected.
    let doc_scatter = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "scatter", "level": "surface", "order": "scan", "where": "1", "rolls": [{"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"}]}"#,
    );
    assert!(
        try_decode_classic(&doc_scatter, &paths, classes.clone(), scans.clone()).is_err(),
        "no-op scatter rolls stage must be rejected"
    );

    // 2. terrain.areas must be rejected.
    let doc_terrain_areas = minimal_classic_doc(r#"["surface"]"#, "").replace(
        r#""cave": "cave"}"#,
        r#""cave": "cave", "areas": {"surface": "surface", "cave": "cave"}}"#,
    );
    assert!(
        try_decode_classic(&doc_terrain_areas, &paths, classes.clone(), scans.clone()).is_err(),
        "terrain.areas must be rejected"
    );

    // 3. ore.amount and ore.walls mixing choices+specials must be rejected.
    for bad_ore in [
        r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": []}}}"#,
        r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": [], "choices": [[["/obj/ore/iron", 1]], [["/obj/ore/iron", 1]], [["/obj/ore/iron", 1]]]}}}"#,
    ] {
        let doc = minimal_classic_doc(r#"["surface"]"#, bad_ore);
        assert!(
            try_decode_classic(&doc, &paths, classes.clone(), scans.clone()).is_err(),
            "bad ore stage must be rejected: {bad_ore}"
        );
    }

    // 4. dock_strip.berths[].name must be rejected.
    let doc_berth_name = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "dock_strip", "level": "surface", "rows": 4, "berths": [{"name": "primary", "x": 1, "y": 1, "width": 4, "height": 4}]}"#,
    );
    assert!(
        try_decode_classic(&doc_berth_name, &paths, classes.clone(), scans.clone()).is_err(),
        "dock_strip.berths[].name must be rejected"
    );

    // 5. ruins.{theme, tries, margin} must be rejected.
    for extra in [r#""theme": "classic", "#, r#""tries": 100, "#, r#""margin": 22, "#] {
        let stage = format!(
            r#"{{"stage": "ruins", "level": "surface", {extra}"budget": 10, "mineral_budget": 0}}"#
        );
        let doc = minimal_classic_doc(r#"["surface"]"#, &stage);
        assert!(
            try_decode_classic(&doc, &paths, classes.clone(), scans.clone()).is_err(),
            "ignored ruins key must be rejected: {extra}"
        );
    }

    // 6. fauna ignored keys and biome.mobs.chance text rewrite must be rejected.
    let valid_fauna = r#"{"stage": "fauna", "level": "surface", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {"chance": "mob_upgrade"}, "megafauna": {"bands": [1, 2]}, "spawners": {"budget": [3, 3, 3]}, "anomalies": {"budget": [1, 2, 3], "list": []}}"#;
    assert!(
        try_decode_classic(
            &minimal_classic_doc(r#"["surface"]"#, valid_fauna),
            &paths,
            classes.clone(),
            scans.clone()
        )
        .is_ok(),
        "clean classic fauna stage must decode"
    );
    for (needle, replacement) in [
        (r#""mode": "classic""#, r#""mode": "classic", "where": "1""#),
        (r#""mode": "classic""#, r#""mode": "classic", "pick": "biome.mobs.list""#),
        (r#""mode": "classic""#, r#""mode": "classic", "avoid": "no_ruin""#),
        (r#""chance": "mob_chance_mult""#, r#""chance": "biome.mobs.chance * mob_chance_mult""#),
        (r#""upgrade": {"chance": "mob_upgrade"}"#, r#""upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"}"#),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "marker": "megafauna"}"#),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "rerolls": 10}"#),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "pick": "biome.megafauna"}"#),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "max": 1}"#),
        (r#""spawners": {"budget": [3, 3, 3]}"#, r#""spawners": {"budget": [3, 3, 3], "parent": "/obj/structure/stairs"}"#),
        (r#""spawners": {"budget": [3, 3, 3]}"#, r#""spawners": {"budget": [3, 3, 3], "spacing": 24}"#),
        (r#""anomalies": {"budget": [1, 2, 3], "list": []}"#, r#""anomalies": {"budget": [1, 2, 3], "spacing": 20, "list": []}"#),
        (r#""anomalies": {"budget": [1, 2, 3], "list": []}"#, r#""anomalies": {"budget": [1, 2, 3], "tries": 400, "list": []}"#),
    ] {
        let bad_fauna = valid_fauna.replace(needle, replacement);
        let doc = minimal_classic_doc(r#"["surface"]"#, &bad_fauna);
        assert!(
            try_decode_classic(&doc, &paths, classes.clone(), scans.clone()).is_err(),
            "ignored fauna key must be rejected: {replacement}"
        );
    }
}
