use super::{
    doc::{Node, Recipe},
    run,
    sidecar::LoadedClassic,
    stage::classic::{ClassicContext, encode_classic},
};
use crate::engine::{
    jobs::{JobSpec, JobSystem, NoCx},
    planet::{
        preview::decode::Paths as PreviewPaths,
        spec::{
            BiomePopulation, BiomeSpec, CLASSIC_SURFACE_AREA, CaParams, GenParams, Mineral,
            NO_LAVA_GEN, NO_RUINS, OrePick, OreProfile, OreSpec, PlanetSpec, PlanetSpecV2, Spawn,
            TileClass, TypeId, ZoneBand,
            emit::{self, GeneratedLevel},
            levels::stack_hash_by_path,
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

// Matched (rd_spec(2), rd_classic_recipe_spec(), rd_classic_recipe_sidecar()) triples
// exported from the same live Voidcrew run (with ruins and wide_docks present).
const EXPORT_LAVA_V2: &str = include_str!("recipes/classic/lava.v2.json");
const EXPORT_LAVA_RECIPE: &str = include_str!("recipes/classic/lava.recipe.json");
const EXPORT_LAVA_SIDECAR: &str = include_str!("recipes/classic/lava.sidecar.json");
const EXPORT_LAVA_BIG_V2: &str = include_str!("recipes/classic/lava_big.v2.json");
const EXPORT_LAVA_BIG_RECIPE: &str = include_str!("recipes/classic/lava_big.recipe.json");
const EXPORT_LAVA_BIG_SIDECAR: &str = include_str!("recipes/classic/lava_big.sidecar.json");
const EXPORT_SNOW_V2: &str = include_str!("recipes/classic/snow.v2.json");
const EXPORT_SNOW_RECIPE: &str = include_str!("recipes/classic/snow.recipe.json");
const EXPORT_SNOW_SIDECAR: &str = include_str!("recipes/classic/snow.sidecar.json");
const EXPORT_SNOW_BIG_V2: &str = include_str!("recipes/classic/snow_big.v2.json");
const EXPORT_SNOW_BIG_RECIPE: &str = include_str!("recipes/classic/snow_big.recipe.json");
const EXPORT_SNOW_BIG_SIDECAR: &str = include_str!("recipes/classic/snow_big.sidecar.json");
const EXPORT_SNOW_DEEP_V2: &str = include_str!("recipes/classic/snow_deep.v2.json");
const EXPORT_SNOW_DEEP_RECIPE: &str = include_str!("recipes/classic/snow_deep.recipe.json");
const EXPORT_SNOW_DEEP_SIDECAR: &str = include_str!("recipes/classic/snow_deep.sidecar.json");
const EXPORT_BEACH_V2: &str = include_str!("recipes/classic/beach.v2.json");
const EXPORT_BEACH_RECIPE: &str = include_str!("recipes/classic/beach.recipe.json");
const EXPORT_BEACH_SIDECAR: &str = include_str!("recipes/classic/beach.sidecar.json");
const EXPORT_JUNGLE_V2: &str = include_str!("recipes/classic/jungle.v2.json");
const EXPORT_JUNGLE_RECIPE: &str = include_str!("recipes/classic/jungle.recipe.json");
const EXPORT_JUNGLE_SIDECAR: &str = include_str!("recipes/classic/jungle.sidecar.json");
const EXPORT_WASTELAND_V2: &str = include_str!("recipes/classic/wasteland.v2.json");
const EXPORT_WASTELAND_RECIPE: &str = include_str!("recipes/classic/wasteland.recipe.json");
const EXPORT_WASTELAND_SIDECAR: &str = include_str!("recipes/classic/wasteland.sidecar.json");

fn count_river_cells(lv: &GeneratedLevel) -> usize {
    lv.data
        .columns
        .iter()
        .find(|c| c.name == "planet_river")
        .expect("planet_river column")
        .bytes
        .iter()
        .map(|b| b.count_ones() as usize)
        .sum()
}

fn count_ore_cells(lv: &GeneratedLevel, special: &BTreeSet<TypeId>) -> usize {
    let mineral_col = &lv
        .data
        .columns
        .iter()
        .find(|c| c.name == "mineralType")
        .expect("mineralType column")
        .bytes;
    let mineral_hits = mineral_col
        .chunks_exact(2)
        .filter(|b| u16::from_le_bytes([b[0], b[1]]) != 0)
        .count();
    let special_hits = lv
        .data
        .cells
        .iter()
        .filter(|c| special.contains(&lv.data.classes[usize::from(c.class)]))
        .count();
    mineral_hits + special_hits
}

fn verify_wide_berths(lv: &GeneratedLevel, docks: &[emit::Rect], label: &str) -> usize {
    let w = usize::from(lv.data.width);
    let flags_col = &lv
        .data
        .columns
        .iter()
        .find(|c| c.name == "turf_flags")
        .expect("turf_flags column")
        .bytes;
    let river_col = &lv
        .data
        .columns
        .iter()
        .find(|c| c.name == "planet_river")
        .expect("planet_river column")
        .bytes;
    let mut checked = 0usize;
    for dock in docks {
        for y in usize::from(dock.y)..usize::from(dock.y) + usize::from(dock.height) {
            for x in usize::from(dock.x)..usize::from(dock.x) + usize::from(dock.width) {
                let c = y * w + x;
                let f = u32::from_le_bytes(flags_col[c * 4..c * 4 + 4].try_into().unwrap());
                assert_eq!(
                    f & (NO_RUINS | NO_LAVA_GEN),
                    NO_RUINS | NO_LAVA_GEN,
                    "{label}: berth cell ({x},{y}) missing NO_RUINS|NO_LAVA_GEN"
                );
                assert_eq!(
                    lv.data.cells[c].flags & 1,
                    0,
                    "{label}: berth cell ({x},{y}) remained dense"
                );
                assert_eq!(
                    river_col[c / 8] & (1 << (c % 8)),
                    0,
                    "{label}: berth cell ({x},{y}) was carved by a river"
                );
                checked += 1;
            }
        }
    }
    checked
}

fn diff_level_by_path<'a>(
    expected: &GeneratedLevel,
    actual: &GeneratedLevel,
    exp_path: &(dyn Fn(TypeId) -> &'a str + 'a),
    act_path: &(dyn Fn(TypeId) -> &'a str + 'a),
) -> Option<String> {
    if expected.data.width != actual.data.width || expected.data.height != actual.data.height {
        return Some(format!(
            "size differs: expected {}x{}, got {}x{}",
            expected.data.width, expected.data.height, actual.data.width, actual.data.height
        ));
    }
    let exp_classes: Vec<&str> = expected.data.classes.iter().map(|&id| exp_path(id)).collect();
    let act_classes: Vec<&str> = actual.data.classes.iter().map(|&id| act_path(id)).collect();
    if exp_classes != act_classes {
        return Some(format!(
            "classes palette differs: expected {:?}, got {:?}",
            exp_classes, act_classes
        ));
    }
    if expected.data.area_keys != actual.data.area_keys {
        return Some(format!(
            "area_keys differs: expected {:?}, got {:?}",
            expected.data.area_keys, actual.data.area_keys
        ));
    }
    let exp_looks: Vec<_> = expected
        .data
        .looks
        .iter()
        .map(|l| (exp_path(l.class), l.image, l.junction, l.variant))
        .collect();
    let act_looks: Vec<_> = actual
        .data
        .looks
        .iter()
        .map(|l| (act_path(l.class), l.image, l.junction, l.variant))
        .collect();
    if exp_looks != act_looks {
        return Some(format!(
            "looks palette differs ({} vs {})",
            exp_looks.len(),
            act_looks.len()
        ));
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
            return Some(format!(
                "first differing cell at ({},{}) [idx {i}]: expected {:?}, got {:?}",
                i % w,
                i / w,
                a,
                b
            ));
        }
    }
    if expected.data.columns.len() != actual.data.columns.len() {
        return Some(format!(
            "column count differs ({} vs {})",
            expected.data.columns.len(),
            actual.data.columns.len()
        ));
    }
    for (a, b) in expected.data.columns.iter().zip(&actual.data.columns) {
        if a != b {
            return Some(format!(
                "column '{}' differs (len {} vs {})",
                a.name,
                a.bytes.len(),
                b.bytes.len()
            ));
        }
    }
    let map_ids = |ids: &[TypeId], f: &(dyn Fn(TypeId) -> &'a str + 'a)| -> Vec<&'a str> {
        ids.iter().map(|&id| f(id)).collect()
    };
    if map_ids(&expected.biome_keys, exp_path) != map_ids(&actual.biome_keys, act_path) {
        return Some("biome_keys differ".into());
    }
    if map_ids(&expected.mineral_types, exp_path) != map_ids(&actual.mineral_types, act_path) {
        return Some("mineral_types differ".into());
    }
    if map_ids(&expected.mineral_floors, exp_path) != map_ids(&actual.mineral_floors, act_path) {
        return Some("mineral_floors differ".into());
    }
    if expected.gas_strings != actual.gas_strings
        || expected.scan_states != actual.scan_states
        || expected.icon_states != actual.icon_states
        || expected.junction_classes != actual.junction_classes
        || expected.image_candidates != actual.image_candidates
    {
        return Some("metadata palettes (gas/scan/icon/junction/image_candidates) differ".into());
    }
    let map_pairs = |rows: &[(u32, TypeId)], f: &(dyn Fn(TypeId) -> &'a str + 'a)| -> Vec<(u32, &'a str)> {
        rows.iter().map(|&(cell, id)| (cell, f(id))).collect()
    };
    for (label, a, b) in [
        ("objects", &expected.plans.objects, &actual.plans.objects),
        ("mobs", &expected.plans.mobs, &actual.plans.mobs),
        ("spawners", &expected.plans.spawners, &actual.plans.spawners),
        ("megafauna", &expected.plans.megafauna, &actual.plans.megafauna),
        ("anomalies", &expected.plans.anomalies, &actual.plans.anomalies),
        ("eager", &expected.plans.eager, &actual.plans.eager),
    ] {
        if map_pairs(a, exp_path) != map_pairs(b, act_path) {
            return Some(format!("plan '{label}' differs ({} vs {})", a.len(), b.len()));
        }
    }
    if expected.plans.bleed != actual.plans.bleed {
        return Some("plans.bleed differs".into());
    }
    let exp_ruins: Vec<_> = expected
        .plans
        .ruins
        .iter()
        .map(|p| (exp_path(p.kind), p.rect))
        .collect();
    let act_ruins: Vec<_> = actual
        .plans
        .ruins
        .iter()
        .map(|p| (act_path(p.kind), p.rect))
        .collect();
    if exp_ruins != act_ruins {
        return Some(format!(
            "plans.ruins differs ({} vs {})",
            exp_ruins.len(),
            act_ruins.len()
        ));
    }
    let exp_links: Vec<_> = expected
        .plans
        .links
        .iter()
        .map(|&(c, k)| (c, k.map(exp_path)))
        .collect();
    let act_links: Vec<_> = actual
        .plans
        .links
        .iter()
        .map(|&(c, k)| (c, k.map(act_path)))
        .collect();
    if exp_links != act_links {
        return Some(format!(
            "plans.links differs ({} vs {})",
            exp_links.len(),
            act_links.len()
        ));
    }
    None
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

pub(super) struct Fixture {
    pub name: &'static str,
    pub spec: PlanetSpecV2,
    pub doc_json: String,
    pub sidecar_json: String,
    pub id_to_path: BTreeMap<TypeId, String>,
    pub levels: u8,
}

impl Fixture {
    fn from_exported_triple(
        name: &'static str,
        v2_json: &str,
        recipe_json: &str,
        sidecar_json: &str,
    ) -> Self {
        let v2: Value = serde_json::from_str(v2_json).expect("valid exported v2 planet JSON");
        let recipe_val: Value =
            serde_json::from_str(recipe_json).expect("valid exported classic recipe JSON");
        let levels = recipe_val["levels"]
            .as_array()
            .expect("recipe.levels array")
            .len() as u8;
        let appearances = build_appearances(&v2);
        let mut preview_paths = PreviewPaths::new(&appearances);
        let spec = preview_paths
            .decode(&v2)
            .unwrap_or_else(|e| panic!("{name}: preview decode failed: {e}"));

        let mut id_to_path = BTreeMap::new();
        for (p, id) in preview_paths.all_paths() {
            id_to_path.insert(id, p.to_owned());
        }

        Self {
            name,
            spec,
            doc_json: recipe_json.to_owned(),
            sidecar_json: sidecar_json.to_owned(),
            id_to_path,
            levels,
        }
    }

    fn old_path_of(&self, id: TypeId) -> &str {
        self.id_to_path
            .get(&id)
            .map(String::as_str)
            .unwrap_or_else(|| panic!("{}: unmapped old-route TypeId {id}", self.name))
    }

    fn build_recipe(&self) -> LoadedClassic {
        LoadedClassic::from_sidecar(&self.doc_json, &self.sidecar_json)
            .unwrap_or_else(|e| panic!("{}: LoadedClassic::from_sidecar failed: {e}", self.name))
    }

    fn verify(&self, sizes: &[u16], seeds: &[u64], verbose: bool) {
        let loaded = self.build_recipe();
        let recipe = &loaded.recipe;
        let ctx = recipe.classic.as_ref().unwrap();
        let old_path_of = |id: TypeId| -> &str { self.old_path_of(id) };
        let rec_path_of = |id: TypeId| -> &str { loaded.path_of(id) };
        let mut passed = 0usize;
        for &size in sizes {
            for band in 0..=2u8 {
                let mut band_ore_cells = 0usize;
                for &seed in seeds {
                    let params = GenParams {
                        levels: self.levels,
                        seed,
                        width: size,
                        height: size,
                        band,
                    };
                    let classic_res = emit::generate(&self.spec, &params, &NoCx(seed));
                    let recipe_res = run::generate(recipe, size, size, band, &NoCx(seed))
                        .map_err(|e| e.to_string())
                        .and_then(|mut out| {
                            encode_classic(&mut out.layers, ctx, seed, band, &NoCx(seed))
                        });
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
                        (Ok(classic), Ok((levels, _, _, special_ore))) => {
                            assert_eq!(
                                classic.levels.len(),
                                levels.len(),
                                "{}: level count mismatch at size={size} band={band} seed={seed}",
                                self.name
                            );
                            let old_special: BTreeSet<&str> = self
                                .spec
                                .ore
                                .special_turfs(band)
                                .into_iter()
                                .map(&old_path_of)
                                .collect();
                            let rec_special: BTreeSet<&str> =
                                special_ore.iter().copied().map(&rec_path_of).collect();
                            assert_eq!(
                                rec_special, old_special,
                                "{}: special_ore mismatch at size={size} band={band} seed={seed}",
                                self.name
                            );
                            for (d, (exp, got)) in classic.levels.iter().zip(&levels).enumerate() {
                                if let Some(msg) =
                                    diff_level_by_path(exp, got, &old_path_of, &rec_path_of)
                                {
                                    panic!(
                                        "{}: path-level mismatch at size={size} band={band} seed={seed} depth={}: {msg}",
                                        self.name,
                                        d + 1
                                    );
                                }
                            }
                            let old_ph = stack_hash_by_path(&classic.levels, &old_path_of);
                            let rec_ph = stack_hash_by_path(&levels, &rec_path_of);
                            assert_eq!(
                                old_ph, rec_ph,
                                "{}: path hash mismatch at size={size} band={band} seed={seed}: classic={old_ph:016x} recipe={rec_ph:016x}",
                                self.name
                            );
                            // Assert each declared feature actually took effect (no vacuous passes).
                            let ruins_placed = levels[0].plans.ruins.len();
                            let river_cells = count_river_cells(&levels[0]);
                            let ore_cells: usize = levels
                                .iter()
                                .map(|lv| count_ore_cells(lv, &special_ore))
                                .sum();
                            band_ore_cells += ore_cells;
                            let ore_wall_cells: usize = levels
                                .iter()
                                .flat_map(|lv| {
                                    lv.data.cells.iter().map(|c| lv.data.classes[usize::from(c.class)])
                                })
                                .filter(|id| {
                                    ctx.spec.ore.walls.contains_key(id) || special_ore.contains(id)
                                })
                                .count();
                            if !self.spec.ruins.entries.is_empty()
                                && (self.spec.ruins.budget > 0. || self.spec.ruins.minerals > 0.)
                            {
                                assert!(
                                    ruins_placed > 0,
                                    "{}: expected non-zero ruins placed at size={size} band={band} seed={seed}",
                                    self.name
                                );
                            }
                            if self.spec.rivers.is_some() {
                                assert!(
                                    river_cells > 0,
                                    "{}: expected non-zero river cells at size={size} band={band} seed={seed}",
                                    self.name
                                );
                            }
                            // Overworld-heavy planets (beach mountain_height=0.95, jungle=0.85)
                            // can legitimately generate 0 or very few rock walls on a small 123x123
                            // seed; enforce per-run ore whenever rock walls exist, plus per-(size,band).
                            if !self.spec.ore.walls.is_empty() && ore_wall_cells >= 200 {
                                assert!(
                                    ore_cells > 0,
                                    "{}: expected non-zero ore cells (walls={ore_wall_cells}) at size={size} band={band} seed={seed}",
                                    self.name
                                );
                            }
                            if self.levels == 1
                                && !self.spec.wide_docks.is_empty()
                                && usize::from(size) * usize::from(size) > CLASSIC_SURFACE_AREA
                            {
                                let berth_cells = verify_wide_berths(
                                    &levels[0],
                                    &self.spec.wide_docks,
                                    self.name,
                                );
                                assert!(
                                    berth_cells > 0,
                                    "{}: expected wide berths cleared at size={size} band={band} seed={seed}",
                                    self.name
                                );
                            }
                            for d in 0..usize::from(self.levels).saturating_sub(1) {
                                assert!(
                                    !levels[d].plans.links.is_empty(),
                                    "{}: expected non-zero stack links from level {} at size={size} band={band} seed={seed}",
                                    self.name,
                                    d + 1
                                );
                            }
                            passed += 1;
                            if verbose {
                                println!(
                                    "PASS planet={} levels={} size={} band={} seed={} path_hash={:016x} ruins={} rivers={} ore={} objects={} mobs={} links={}",
                                    self.name,
                                    self.levels,
                                    size,
                                    band,
                                    seed,
                                    rec_ph,
                                    ruins_placed,
                                    river_cells,
                                    ore_cells,
                                    levels.iter().map(|l| l.plans.objects.len()).sum::<usize>(),
                                    levels.iter().map(|l| l.plans.mobs.len()).sum::<usize>(),
                                    levels.iter().map(|l| l.plans.links.len()).sum::<usize>(),
                                );
                            }
                        }
                    }
                }
                if !self.spec.ore.walls.is_empty() {
                    assert!(
                        band_ore_cells > 0,
                        "{}: expected non-zero ore cells across seeds at size={size} band={band}",
                        self.name
                    );
                }
            }
        }
        // Confirm worker-pool determinism matches single-threaded NoCx on first seed/size.
        let size = sizes[0];
        let seed = seeds[0];
        let expected_old = emit::generate(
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
        .expect("pooled reference seed generates cleanly");
        let expected_ph = stack_hash_by_path(&expected_old.levels, &old_path_of);
        let pool = JobSystem::new(4);
        let (tx, rx) = mpsc::channel();
        let r = recipe.clone();
        let id_to_path = loaded.id_to_path.clone();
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
                    let (levels, _, _, _) =
                        encode_classic(&mut out.layers, r.classic.as_ref().unwrap(), seed, 1, cx)?;
                    let p_of = |id: TypeId| -> &str { id_to_path[&id].as_str() };
                    tx.send(stack_hash_by_path(&levels, &p_of)).unwrap();
                    Ok(Box::new(()))
                }),
            },
        )
        .unwrap();
        let pooled = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(expected_ph, pooled, "{}: pooled path hash diverged", self.name);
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

fn lava_single_ruins_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "lava",
        EXPORT_LAVA_V2,
        EXPORT_LAVA_RECIPE,
        EXPORT_LAVA_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 2);
    assert_eq!(f.spec.ruins.entries.len(), 44);
    assert!(f.spec.wide_docks.is_empty());
    f
}

fn lava_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "lava_big",
        EXPORT_LAVA_BIG_V2,
        EXPORT_LAVA_BIG_RECIPE,
        EXPORT_LAVA_BIG_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 2);
    assert_eq!(f.spec.ruins.entries.len(), 44);
    assert_eq!(f.spec.wide_docks.len(), 2);
    f
}

fn snow_single_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "snow",
        EXPORT_SNOW_V2,
        EXPORT_SNOW_RECIPE,
        EXPORT_SNOW_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 13);
    assert_eq!(f.spec.ruins.entries.len(), 14);
    assert!(f.spec.wide_docks.is_empty());
    f
}

fn snow_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "snow_big",
        EXPORT_SNOW_BIG_V2,
        EXPORT_SNOW_BIG_RECIPE,
        EXPORT_SNOW_BIG_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 13);
    assert_eq!(f.spec.ruins.entries.len(), 14);
    assert_eq!(f.spec.wide_docks.len(), 2);
    f
}

fn snow_deep_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "snow_deep",
        EXPORT_SNOW_DEEP_V2,
        EXPORT_SNOW_DEEP_RECIPE,
        EXPORT_SNOW_DEEP_SIDECAR,
    );
    assert_eq!(f.levels, 3);
    assert_eq!(f.spec.terrain.biomes.len(), 13);
    assert_eq!(f.spec.ruins.entries.len(), 14);
    assert!(f.spec.wide_docks.is_empty());
    f
}

fn beach_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "beach",
        EXPORT_BEACH_V2,
        EXPORT_BEACH_RECIPE,
        EXPORT_BEACH_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 10);
    assert_eq!(f.spec.ruins.entries.len(), 6);
    f
}

fn jungle_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "jungle",
        EXPORT_JUNGLE_V2,
        EXPORT_JUNGLE_RECIPE,
        EXPORT_JUNGLE_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 10);
    assert_eq!(f.spec.ruins.entries.len(), 23);
    f
}

fn wasteland_fixture() -> Fixture {
    let f = Fixture::from_exported_triple(
        "wasteland",
        EXPORT_WASTELAND_V2,
        EXPORT_WASTELAND_RECIPE,
        EXPORT_WASTELAND_SIDECAR,
    );
    assert_eq!(f.levels, 1);
    assert_eq!(f.spec.terrain.biomes.len(), 8);
    assert_eq!(f.spec.ruins.entries.len(), 49);
    f
}

#[test]
fn single_level_ruins_classic_recipe_matches_planet_define() {
    lava_single_ruins_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_lava_single_20x3() {
    lava_single_ruins_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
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
fn snow_single_classic_recipe_matches_planet_define() {
    snow_single_fixture().verify(&[123, 255, 510], SEEDS_FAST, false);
}

#[test]
#[ignore]
fn proof_snow_single_20x3() {
    snow_single_fixture().verify(&[123, 255, 510], SEEDS_FULL, true);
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
    let mut v2: Value = serde_json::from_str(EXPORT_SNOW_DEEP_V2).unwrap();
    let mut rec: Value = serde_json::from_str(EXPORT_SNOW_DEEP_RECIPE).unwrap();
    let mut sc: Value = serde_json::from_str(EXPORT_SNOW_DEEP_SIDECAR).unwrap();
    let custom_landing = "/turf/open/floor/plating/landing_pad";
    let landing_cls = json!({
        "dense": 0, "opaque": 0, "gas": "o2=21", "turf_flags": 0,
        "indestructible_floor": 0, "smoothing_flags": 0,
        "smoothing_groups": [], "can_smooth_with": [],
        "base_icon_state": "landing", "image": 0, "icon_variants": []
    });
    v2["tile_classes"]
        .as_object_mut()
        .unwrap()
        .insert(custom_landing.into(), landing_cls.clone());
    sc["palette"]
        .as_object_mut()
        .unwrap()
        .insert(custom_landing.into(), json!("turf"));
    sc["ancestors"]
        .as_object_mut()
        .unwrap()
        .insert(custom_landing.into(), json!(lexical_ancestors(custom_landing)));
    for (_, lv) in sc["levels"].as_object_mut().unwrap().iter_mut() {
        lv["classes"]
            .as_object_mut()
            .unwrap()
            .insert(custom_landing.into(), landing_cls.clone());
    }
    for row in v2["level_specs"].as_array_mut().unwrap() {
        row.as_object_mut()
            .unwrap()
            .insert("landing_turf".into(), json!(custom_landing));
    }
    for stage in rec["stages"].as_array_mut().unwrap() {
        if stage["stage"] == "level_links" {
            for row in stage["levels"].as_array_mut().unwrap() {
                row.as_object_mut()
                    .unwrap()
                    .insert("landing_turf".into(), json!(custom_landing));
            }
        }
    }

    let v2_str = serde_json::to_string(&v2).unwrap();
    let rec_str = serde_json::to_string(&rec).unwrap();
    let sc_str = serde_json::to_string(&sc).unwrap();
    let fixture = Fixture::from_exported_triple("snow_landing_turf", &v2_str, &rec_str, &sc_str);
    fixture.verify(&[123], SEEDS_FAST, false);

    // Confirm custom landing_turf was actually placed at the link coordinates.
    let loaded = fixture.build_recipe();
    let recipe = &loaded.recipe;
    let mut out = run::generate(recipe, 123, 123, 1, &NoCx(1042)).unwrap();
    let (levels, _, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, 1, &NoCx(1042))
            .unwrap();
    assert!(!levels[0].plans.links.is_empty());
    for &(cell, _) in &levels[0].plans.links {
        for lv in &levels[..2] {
            let class_idx = usize::from(lv.data.cells[cell as usize].class);
            assert_eq!(loaded.path_of(lv.data.classes[class_idx]), custom_landing);
        }
    }
}

#[test]
fn river_biome_filter_classic_recipe_matches_planet_define() {
    let mut v2: Value = serde_json::from_str(EXPORT_SNOW_BIG_V2).unwrap();
    let mut rec: Value = serde_json::from_str(EXPORT_SNOW_BIG_RECIPE).unwrap();
    // Filter rivers to two specific surface biomes out of the 13 snow biomes.
    let allowed = [
        "/datum/biome/snow",
        "/datum/biome/snow/forest",
    ];
    v2["rivers"]
        .as_object_mut()
        .unwrap()
        .insert("biomes".into(), json!(allowed));
    for stage in rec["stages"].as_array_mut().unwrap() {
        if stage["stage"] == "rivers" {
            stage
                .as_object_mut()
                .unwrap()
                .insert("biomes".into(), json!(["snow", "snow_forest"]));
        }
    }
    let v2_str = serde_json::to_string(&v2).unwrap();
    let rec_str = serde_json::to_string(&rec).unwrap();
    let fixture = Fixture::from_exported_triple(
        "snow_river_filter",
        &v2_str,
        &rec_str,
        EXPORT_SNOW_BIG_SIDECAR,
    );
    fixture.verify(&[123], SEEDS_FAST, false);

    // Confirm rivers actually carved and every river cell belongs to an allowed biome.
    let loaded = fixture.build_recipe();
    let recipe = &loaded.recipe;
    let mut out = run::generate(recipe, 123, 123, 1, &NoCx(1042)).unwrap();
    let (levels, _, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, 1, &NoCx(1042))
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
            let b_path = loaded.path_of(lv.biome_keys[usize::from(b_idx)]);
            assert!(
                allowed.contains(&b_path),
                "river cell {c} carved outside allowed biomes: {b_path}"
            );
        }
    }
    assert!(river_count > 0, "expected filtered rivers to carve cells");
}

#[test]
fn explicit_ore_choices_and_scan_override_matches_planet_define() {
    let (paths, classes, _scans) = minimal_classic_env();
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
      "params": {"mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40]},
      "kinds": {"surface": "turfs"},
      "areas": {"surface": "/area/surface", "cave": "/area/cave"},
      "biomes": {
        "surface": {"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]},
        "cave": {"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}
      },
      "stages": [
        {
          "stage": "terrain",
          "level": "surface",
          "zoom": 25,
          "mountain_height": 0.0,
          "heat_shares": [20, 20, 20, 5, 15, 20],
          "cave_heat_shares": [25, 25, 25, 25],
          "humidity_shares": [20, 20, 20, 20, 20],
          "ca": {"fill": 65, "iterations": 4, "birth": 4, "death": 3},
          "caves": [
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"],
            ["cave","cave","cave","cave","cave"]
          ]
        },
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
         }}},
        {"stage": "fauna", "level": "surface", "mode": "classic",
         "chance": "mob_chance_mult",
         "upgrade": {"chance": "mob_upgrade"},
         "megafauna": {"bands": [1, 2]},
         "spawners": {"budget": [3, 3, 3]},
         "anomalies": {"budget": [1, 2, 3], "list": []}}
      ]
    }"#;

    let id_to_path: BTreeMap<TypeId, String> =
        paths.iter().map(|(k, &(_, id))| (id, k.clone())).collect();
    let sidecar_json = json!({
        "sidecar": 1,
        "name": "/datum/planet/ore_choices",
        "palette": {
            "/area/surface": "area",
            "/area/cave": "area",
            "/datum/biome/surface": "datum",
            "/datum/biome/cave": "datum",
            "/turf/open/floor": "turf",
            "/turf/closed/rock": "turf",
            "/turf/closed/special_a": "turf",
            "/obj/ore/iron": "obj"
        },
        "levels": {
            "surface": {
                "air": null,
                "baseturf": "/turf/open/floor",
                "classes": {
                    "/turf/open/floor": {
                        "dense": 0, "opaque": 0, "gas": null, "turf_flags": 0,
                        "indestructible_floor": 0, "smoothing_flags": 0,
                        "smoothing_groups": [], "can_smooth_with": [],
                        "base_icon_state": "", "image": 0, "icon_variants": []
                    },
                    "/turf/closed/rock": {
                        "dense": 1, "opaque": 1, "gas": null, "turf_flags": 0,
                        "mineral_floor": "/turf/open/floor", "mineral_amount": 0,
                        "indestructible_floor": 0, "smoothing_flags": 0,
                        "smoothing_groups": [], "can_smooth_with": [],
                        "base_icon_state": "", "image": 0, "icon_variants": []
                    },
                    "/turf/closed/special_a": {
                        "dense": 1, "opaque": 1, "gas": null, "turf_flags": 0,
                        "mineral_floor": "/turf/open/floor", "mineral_amount": 0,
                        "indestructible_floor": 0, "smoothing_flags": 0,
                        "smoothing_groups": [], "can_smooth_with": [],
                        "base_icon_state": "", "image": 0, "icon_variants": []
                    }
                }
            }
        },
        "smooth_areas": [null, null],
        "area_smooth_filters": [null, null],
        "mineral_scans": { "/obj/ore/iron": "rock_Iron" },
        "spawn_classes": {},
        "ancestors": {
            "/turf/open/floor": lexical_ancestors("/turf/open/floor"),
            "/turf/closed/rock": lexical_ancestors("/turf/closed/rock"),
            "/turf/closed/special_a": lexical_ancestors("/turf/closed/special_a")
        }
    })
    .to_string();
    let fixture = Fixture {
        name: "ore_choices",
        spec,
        doc_json: doc_json.into(),
        sidecar_json,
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

fn terrain_stage_json(lv: &str) -> String {
    format!(
        r#"{{"stage": "terrain", "level": "{lv}", "zoom": 25, "mountain_height": 0.5, "heat_shares": [20, 20, 20, 5, 15, 20], "cave_heat_shares": [25, 25, 25, 25], "humidity_shares": [20, 20, 20, 20, 20], "ca": {{"fill": 45, "iterations": 4, "birth": 4, "death": 3}}, "overworld": [["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"],["surface","surface","surface","surface","surface"]], "caves": [["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"],["cave","cave","cave","cave","cave"]]}}"#
    )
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
        .map(|lv| terrain_stage_json(lv))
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
        assert!(
            err.contains("loss: expected value in 10..=100"),
            "unexpected error: {err}"
        );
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
    assert!(
        err.contains("nodes: expected integer in 2..=12"),
        "unexpected error: {err}"
    );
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
    let err = try_decode_classic(&doc_zero, &paths, classes.clone(), scans.clone())
        .err()
        .expect("links_down = 0 must be rejected");
    assert!(
        err.contains("links_down") && err.contains("1..=64"),
        "unexpected error: {err}"
    );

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
    let err = try_decode_classic(&doc_single, &paths, classes.clone(), scans.clone())
        .err()
        .expect("level_links on a single-level recipe must be rejected");
    assert!(
        err.contains("level_links requires 2 or 3 levels"),
        "unexpected error: {err}"
    );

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
    let err = try_decode_classic(&doc_ruin, &paths, classes.clone(), scans.clone())
        .err()
        .expect("zero-width ruin template must be rejected");
    assert!(
        err.contains("ruin width") && err.contains("1..=65535"),
        "unexpected error: {err}"
    );

    let doc_berth = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "dock_strip", "level": "surface", "rows": 4, "berths": [{"x": 1, "y": 1, "width": 0, "height": 4}]}"#,
    );
    let err = try_decode_classic(&doc_berth, &paths, classes, scans)
        .err()
        .expect("zero-width berth must be rejected");
    assert!(
        err.contains("berth width") && err.contains("1..=65535"),
        "unexpected error: {err}"
    );
}

#[test]
fn p4_terrain_requires_biomes_section_and_known_biome_names() {
    let (paths, classes, scans) = minimal_classic_env();

    let terrain = terrain_stage_json("surface");
    let doc_no_biomes = format!(
        r#"{{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {{"min": 16, "max": 64}},
      "levels": ["surface"],
      "kinds": {{"surface": "turfs"}},
      "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
      "stages": [{terrain}]
    }}"#
    );
    let err = try_decode_classic(&doc_no_biomes, &paths, classes.clone(), scans.clone())
        .err()
        .expect("terrain without biomes section must be rejected");
    assert!(
        err.contains("non-empty biomes section is required"),
        "unexpected error: {err}"
    );

    let bad_terrain = terrain.replacen(r#"["surface","surface""#, r#"["extra","surface""#, 1);
    let doc_unknown_biome = format!(
        r#"{{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {{"min": 16, "max": 64}},
      "levels": ["surface"],
      "kinds": {{"surface": "turfs"}},
      "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
      "biomes": {{
        "surface": {{"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]}},
        "cave": {{"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}}
      }},
      "stages": [{bad_terrain}]
    }}"#
    );
    let err = try_decode_classic(&doc_unknown_biome, &paths, classes.clone(), scans.clone())
        .err()
        .expect("unknown biome in terrain matrix must be rejected");
    assert!(err.contains("unknown biome 'extra'"), "unexpected error: {err}");

    let doc_empty_biomes = format!(
        r#"{{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {{"min": 16, "max": 64}},
      "levels": ["surface"],
      "kinds": {{"surface": "turfs"}},
      "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
      "biomes": {{}},
      "stages": [{terrain}]
    }}"#
    );
    let err = try_decode_classic(&doc_empty_biomes, &paths, classes, scans)
        .err()
        .expect("empty biomes section must be rejected");
    assert!(
        err.contains("non-empty biomes section is required"),
        "unexpected error: {err}"
    );
}

#[test]
fn p6_and_stage_order_duplicates_and_when_false_enforced() {
    let (paths, classes, scans) = minimal_classic_env();
    let fauna_for = |lv: &str| {
        format!(
            r#"{{"stage": "fauna", "level": "{lv}", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {{"chance": "mob_upgrade"}}, "megafauna": {{"bands": [1, 2]}}, "spawners": {{"budget": [3, 3, 3]}}, "anomalies": {{"budget": [1, 2, 3], "list": []}}}}"#
        )
    };
    let camp_ruins = r#"{"stage": "ruins", "level": "surface", "budget": 20, "mineral_budget": 0, "templates": [{"type": "/datum/ruin/camp", "id": "camp", "width": 4, "height": 4, "cost": 5, "mineral_cost": 0, "weight": 10, "duplicates": 0, "forced": 1, "unpickable": 0, "exclude": [], "linked": []}]}"#;
    let links_stage = r#"{"stage": "level_links", "levels": [{"level": "surface", "links_down": 2, "link_spacing": 6, "link_type": "/obj/structure/stairs"}, {"level": "caverns", "links_down": 2, "link_spacing": 6}]}"#;
    let rivers_stage = r#"{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}"#;

    // Ruins and level_links appear in encoded plans alongside classic fauna (P6).
    let doc_ruins = minimal_classic_doc(
        r#"["surface"]"#,
        &format!("{camp_ruins}, {}", fauna_for("surface")),
    );
    let recipe = try_decode_classic(&doc_ruins, &paths, classes.clone(), scans.clone()).unwrap();
    let mut out = run::generate(&recipe, 64, 64, 1, &NoCx(1042)).unwrap();
    let (levels, _, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, 1, &NoCx(1042))
            .unwrap();
    assert_eq!(levels[0].plans.ruins.len(), 1);
    assert_eq!(levels[0].plans.ruins[0].kind, 300);

    let doc_links = minimal_classic_doc(
        r#"["surface", "caverns"]"#,
        &format!(
            "{links_stage}, {}, {}",
            fauna_for("surface"),
            fauna_for("caverns")
        ),
    );
    let recipe = try_decode_classic(&doc_links, &paths, classes.clone(), scans.clone()).unwrap();
    let mut out = run::generate(&recipe, 32, 32, 1, &NoCx(1042)).unwrap();
    let (levels, _, _, _) =
        encode_classic(&mut out.layers, recipe.classic.as_ref().unwrap(), 1042, 1, &NoCx(1042))
            .unwrap();
    assert_eq!(levels[0].plans.links.len(), 2);
    assert!(levels[0].plans.links.iter().all(|&(_, kind)| kind == Some(201)));

    // Out-of-order stages must be rejected at definition time.
    let err = try_decode_classic(
        &minimal_classic_doc(r#"["surface"]"#, &format!("{}, {camp_ruins}", fauna_for("surface"))),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("ruins after fauna must be rejected");
    assert!(err.contains("out of order"), "unexpected error: {err}");

    let err = try_decode_classic(
        &minimal_classic_doc(r#"["surface"]"#, &format!("{}, {rivers_stage}", fauna_for("surface"))),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("rivers after fauna must be rejected");
    assert!(err.contains("out of order"), "unexpected error: {err}");

    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns"]"#,
            &format!("{}, {}, {links_stage}", fauna_for("surface"), fauna_for("caverns")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("level_links after fauna must be rejected");
    assert!(err.contains("must precede fauna"), "unexpected error: {err}");

    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface"]"#,
            &format!("{rivers_stage}, {camp_ruins}"),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("ruins after rivers must be rejected");
    assert!(err.contains("out of order"), "unexpected error: {err}");

    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns"]"#,
            &format!("{links_stage}, {rivers_stage}"),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("rivers after level_links must be rejected");
    assert!(err.contains("must precede level_links"), "unexpected error: {err}");

    // Repeated identical level_links and repeated ruins on one level must be rejected.
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns"]"#,
            &format!("{links_stage}, {links_stage}"),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("duplicate level_links must be rejected");
    assert!(err.contains("duplicate level_links"), "unexpected error: {err}");

    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface"]"#,
            &format!("{camp_ruins}, {camp_ruins}"),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("duplicate ruins on one level must be rejected");
    assert!(err.contains("duplicate ruins"), "unexpected error: {err}");

    // Skipped (`when: 0`) ore and rivers stages must not contribute to ClassicContext or output.
    let skipped_stages = format!(
        r#"{{"stage": "ore", "when": 0, "level": "surface", "chance": [25, 25, 25], "profile": {{"/obj/ore/iron": [10, 10, 10]}}, "spread": {{"/obj/ore/iron": 15}}, "walls": {{"/turf/closed/rock": {{"specials": [["/turf/closed/special_a", 4]]}}}}}}, {{"stage": "rivers", "when": 0, "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}}, {}"#,
        fauna_for("surface")
    );
    let recipe = try_decode_classic(
        &minimal_classic_doc(r#"["surface"]"#, &skipped_stages),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .unwrap();
    let ctx = recipe.classic.as_ref().unwrap();
    assert!(ctx.spec.ore.walls.is_empty());
    assert!(ctx.spec.rivers.is_none());
    let mut out = run::generate(&recipe, 32, 32, 1, &NoCx(1042)).unwrap();
    let (_, _, _, special_ore) =
        encode_classic(&mut out.layers, ctx, 1042, 1, &NoCx(1042)).unwrap();
    assert!(special_ore.is_empty());

    // Band-gated ore (`when: "band == 2"`) reports empty special_ore on band 0, non-empty on band 2.
    let gated_ore = format!(
        r#"{{"stage": "ore", "when": "band == 2", "level": "surface", "chance": [25, 25, 25], "profile": {{"/obj/ore/iron": [10, 10, 10]}}, "spread": {{"/obj/ore/iron": 15}}, "walls": {{"/turf/closed/rock": {{"specials": [["/turf/closed/special_a", 4]]}}}}}}, {}"#,
        fauna_for("surface")
    );
    let recipe = try_decode_classic(
        &minimal_classic_doc(r#"["surface"]"#, &gated_ore),
        &paths,
        classes,
        scans,
    )
    .unwrap();
    let ctx = recipe.classic.as_ref().unwrap();
    let mut out0 = run::generate(&recipe, 32, 32, 0, &NoCx(1042)).unwrap();
    let (_, _, _, special0) = encode_classic(&mut out0.layers, ctx, 1042, 0, &NoCx(1042)).unwrap();
    assert!(special0.is_empty());
    let mut out2 = run::generate(&recipe, 32, 32, 2, &NoCx(1042)).unwrap();
    let (_, _, _, special2) = encode_classic(&mut out2.layers, ctx, 1042, 2, &NoCx(1042)).unwrap();
    assert!(special2.contains(&104));
}

#[test]
fn fix7_ignored_classic_keys_and_noop_scatter_rejected() {
    let (paths, classes, scans) = minimal_classic_env();

    // 1. No-op scatter (rolls mode) must be rejected.
    let doc_scatter = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "scatter", "level": "surface", "order": "scan", "where": "1", "rolls": [{"chance": "biome.flora.chance", "pick": "biome.flora.list", "as": "object"}]}"#,
    );
    let err = try_decode_classic(&doc_scatter, &paths, classes.clone(), scans.clone())
        .err()
        .expect("no-op scatter rolls stage must be rejected");
    assert!(err.contains("unknown key 'rolls'"), "unexpected error: {err}");

    // 2. terrain.areas must be rejected.
    let doc_terrain_areas = minimal_classic_doc(r#"["surface"]"#, "").replace(
        r#""zoom": 25,"#,
        r#""zoom": 25, "areas": {"surface": "surface", "cave": "cave"},"#,
    );
    let err = try_decode_classic(&doc_terrain_areas, &paths, classes.clone(), scans.clone())
        .err()
        .expect("terrain.areas must be rejected");
    assert!(err.contains("unknown key 'areas'"), "unexpected error: {err}");

    // 3. ore.amount and ore.walls mixing choices+specials must be rejected.
    for (bad_ore, expected_err) in [
        (
            r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "amount": [1, 3], "walls": {"/turf/closed/rock": {"specials": []}}}"#,
            "unknown key 'amount'",
        ),
        (
            r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": [], "choices": [[["/obj/ore/iron", 1]], [["/obj/ore/iron", 1]], [["/obj/ore/iron", 1]]]}}}"#,
            "unknown key 'specials'",
        ),
    ] {
        let doc = minimal_classic_doc(r#"["surface"]"#, bad_ore);
        let err = try_decode_classic(&doc, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("bad ore stage must be rejected: {bad_ore}"));
        assert!(
            err.contains(expected_err),
            "expected '{expected_err}' for {bad_ore}, got: {err}"
        );
    }

    // 4. dock_strip.berths[].name must be rejected.
    let doc_berth_name = minimal_classic_doc(
        r#"["surface"]"#,
        r#"{"stage": "dock_strip", "level": "surface", "rows": 4, "berths": [{"name": "primary", "x": 1, "y": 1, "width": 4, "height": 4}]}"#,
    );
    let err = try_decode_classic(&doc_berth_name, &paths, classes.clone(), scans.clone())
        .err()
        .expect("dock_strip.berths[].name must be rejected");
    assert!(err.contains("unknown key 'name'"), "unexpected error: {err}");

    // 5. ruins.{theme, tries, margin, repair} must be rejected.
    for (extra, key_name) in [
        (r#""theme": "classic", "#, "theme"),
        (r#""tries": 100, "#, "tries"),
        (r#""margin": 22, "#, "margin"),
        (r#""repair": 1, "#, "repair"),
    ] {
        let stage = format!(
            r#"{{"stage": "ruins", "level": "surface", {extra}"budget": 10, "mineral_budget": 0}}"#
        );
        let doc = minimal_classic_doc(r#"["surface"]"#, &stage);
        let err = try_decode_classic(&doc, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("ignored ruins key must be rejected: {extra}"));
        let expected = format!("unknown key '{key_name}'");
        assert!(
            err.contains(&expected),
            "expected '{expected}' for {extra}, got: {err}"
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
    for (needle, replacement, expected_err) in [
        (r#""mode": "classic""#, r#""mode": "classic", "where": "1""#, "unknown key 'where'"),
        (r#""mode": "classic""#, r#""mode": "classic", "pick": "biome.mobs.list""#, "unknown key 'pick'"),
        (r#""mode": "classic""#, r#""mode": "classic", "avoid": "no_ruin""#, "unknown key 'avoid'"),
        (r#""chance": "mob_chance_mult""#, r#""chance": "biome.mobs.chance * mob_chance_mult""#, "chance: unknown level 'biome'"),
        (r#""upgrade": {"chance": "mob_upgrade"}"#, r#""upgrade": {"chance": "mob_upgrade", "pick": "biome.dangerous"}"#, "unknown key 'pick'"),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "marker": "megafauna"}"#, "unknown key 'marker'"),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "rerolls": 10}"#, "unknown key 'rerolls'"),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "pick": "biome.megafauna"}"#, "unknown key 'pick'"),
        (r#""megafauna": {"bands": [1, 2]}"#, r#""megafauna": {"bands": [1, 2], "max": 1}"#, "unknown key 'max'"),
        (r#""spawners": {"budget": [3, 3, 3]}"#, r#""spawners": {"budget": [3, 3, 3], "parent": "/obj/structure/stairs"}"#, "unknown key 'parent'"),
        (r#""spawners": {"budget": [3, 3, 3]}"#, r#""spawners": {"budget": [3, 3, 3], "spacing": 24}"#, "unknown key 'spacing'"),
        (r#""anomalies": {"budget": [1, 2, 3], "list": []}"#, r#""anomalies": {"budget": [1, 2, 3], "spacing": 20, "list": []}"#, "unknown key 'spacing'"),
        (r#""anomalies": {"budget": [1, 2, 3], "list": []}"#, r#""anomalies": {"budget": [1, 2, 3], "tries": 400, "list": []}"#, "unknown key 'tries'"),
    ] {
        let bad_fauna = valid_fauna.replace(needle, replacement);
        let doc = minimal_classic_doc(r#"["surface"]"#, &bad_fauna);
        let err = try_decode_classic(&doc, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("ignored fauna key must be rejected: {replacement}"));
        assert!(
            err.contains(expected_err),
            "expected '{expected_err}' for {replacement}, got: {err}"
        );
    }
}

#[test]
fn rev195c_section5_classic_document_completeness_and_restrictions() {
    let (paths, classes, scans) = minimal_classic_env();
    let fauna_for = |lv: &str| {
        format!(
            r#"{{"stage": "fauna", "level": "{lv}", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {{"chance": "mob_upgrade"}}, "megafauna": {{"bands": [1, 2]}}, "spawners": {{"budget": [3, 3, 3]}}, "anomalies": {{"budget": [1, 2, 3], "list": []}}}}"#
        )
    };
    let links_2 = r#"{"stage": "level_links", "levels": [{"level": "surface", "links_down": 2, "link_spacing": 6}, {"level": "caverns", "links_down": 2, "link_spacing": 6}]}"#;

    // 1. 2-level and 3-level stacks without level_links must be rejected.
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns"]"#,
            &format!("{}, {}", fauna_for("surface"), fauna_for("caverns")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("2-level stack without level_links must be rejected");
    assert!(
        err.contains("classic stack with 2 levels requires a level_links stage"),
        "unexpected error: {err}"
    );

    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns", "deep"]"#,
            &format!(
                "{}, {}, {}",
                fauna_for("surface"),
                fauna_for("caverns"),
                fauna_for("deep")
            ),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("3-level stack without level_links must be rejected");
    assert!(
        err.contains("classic stack with 3 levels requires a level_links stage"),
        "unexpected error: {err}"
    );

    // 2. Band-gated or disabled level_links must be rejected.
    for when in [r#""band >= 1""#, "0"] {
        let gated_links = format!(
            r#"{{"stage": "level_links", "when": {when}, "levels": [{{"level": "surface", "links_down": 2, "link_spacing": 6}}, {{"level": "caverns", "links_down": 2, "link_spacing": 6}}]}}"#
        );
        let err = try_decode_classic(
            &minimal_classic_doc(
                r#"["surface", "caverns"]"#,
                &format!(
                    "{gated_links}, {}, {}",
                    fauna_for("surface"),
                    fauna_for("caverns")
                ),
            ),
            &paths,
            classes.clone(),
            scans.clone(),
        )
        .err()
        .unwrap_or_else(|| panic!("gated level_links ({when}) must be rejected"));
        assert!(
            err.contains("level_links stage must be active in every band"),
            "unexpected error for when={when}: {err}"
        );
    }

    // 3. More than 3 levels must be rejected.
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns", "deep", "abyss"]"#,
            &format!(
                "{}, {}, {}, {}",
                fauna_for("surface"),
                fauna_for("caverns"),
                fauna_for("deep"),
                fauna_for("abyss")
            ),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("4-level classic recipe must be rejected");
    assert!(
        err.contains("classic recipes support 1 to 3 levels, got 4"),
        "unexpected error: {err}"
    );

    // 4. Band-gated or disabled terrain must be rejected, and missing terrain on a level must be rejected.
    for when in [r#""band >= 1""#, "0"] {
        let doc = minimal_classic_doc(r#"["surface"]"#, &fauna_for("surface")).replacen(
            r#""stage": "terrain""#,
            &format!(r#""stage": "terrain", "when": {when}"#),
            1,
        );
        let err = try_decode_classic(&doc, &paths, classes.clone(), scans.clone())
            .err()
            .unwrap_or_else(|| panic!("gated terrain ({when}) must be rejected"));
        assert!(
            err.contains("terrain stage must be active in every band"),
            "unexpected error for when={when}: {err}"
        );
    }

    let doc_missing_caverns_terrain = format!(
        r#"{{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {{"min": 16, "max": 255}},
      "levels": ["surface", "caverns"],
      "params": {{"mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40]}},
      "kinds": {{"surface": "turfs", "caverns": "turfs"}},
      "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
      "biomes": {{
        "surface": {{"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]}},
        "cave": {{"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}}
      }},
      "stages": [{}, {}]
    }}"#,
        terrain_stage_json("surface"),
        fauna_for("surface")
    );
    let err = try_decode_classic(
        &doc_missing_caverns_terrain,
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("missing terrain on caverns must be rejected");
    assert!(
        err.contains("level 'caverns': missing terrain stage"),
        "unexpected error: {err}"
    );

    // 5. Missing fauna (single-level or on a stack level) and band-gated fauna must be rejected.
    let err = try_decode_classic(
        &minimal_classic_doc(r#"["surface"]"#, ""),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("single-level classic doc without fauna must be rejected");
    assert!(
        err.contains("level 'surface': missing classic fauna stage"),
        "unexpected error: {err}"
    );

    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns"]"#,
            &format!("{links_2}, {}", fauna_for("surface")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("stack missing fauna on caverns must be rejected");
    assert!(
        err.contains("level 'caverns': missing classic fauna stage"),
        "unexpected error: {err}"
    );

    let gated_fauna = fauna_for("surface").replacen(
        r#""mode": "classic""#,
        r#""when": "band == 2", "mode": "classic""#,
        1,
    );
    let err = try_decode_classic(
        &minimal_classic_doc(r#"["surface"]"#, &gated_fauna),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("band-gated fauna must be rejected");
    assert!(
        err.contains("fauna stage must be active in every band"),
        "unexpected error: {err}"
    );

    // 6. Non-classic stages inside a classic document must be rejected (even with when: 0).
    let non_classic_fields = r#"{"stage": "fields", "level": "surface", "set": [["no_ruin", "0"]]}"#;
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface"]"#,
            &format!("{non_classic_fields}, {}", fauna_for("surface")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("non-classic fields stage inside classic doc must be rejected");
    assert!(
        err.contains("stage 2 (fields): non-classic stage is not allowed in a classic recipe"),
        "unexpected error: {err}"
    );

    let skipped_non_classic =
        r#"{"stage": "fields", "when": 0, "level": "surface", "set": [["no_ruin", "0"]]}"#;
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface"]"#,
            &format!("{skipped_non_classic}, {}", fauna_for("surface")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("when: 0 non-classic stage inside classic doc must be rejected");
    assert!(
        err.contains("stage 2 (fields): non-classic stage is not allowed in a classic recipe"),
        "unexpected error: {err}"
    );

    let authored_fauna = r#"{"stage": "fauna", "level": "surface", "where": "1", "step": [4, 4], "chance": 0.1, "cap": 10, "tables": [{"kinds": ["/turf/open/floor"], "default": "/obj/ore/iron", "rows": [{"below": 1, "mob": "/obj/ore/iron"}]}]}"#;
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface"]"#,
            &format!("{authored_fauna}, {}", fauna_for("surface")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("authored fauna stage inside classic doc must be rejected");
    assert!(
        err.contains("stage 2 (fauna): non-classic stage is not allowed in a classic recipe"),
        "unexpected error: {err}"
    );

    // 7. Ruins stage below the surface must be rejected.
    let caverns_ruins = r#"{"stage": "ruins", "level": "caverns", "budget": 10, "mineral_budget": 0}"#;
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface", "caverns"]"#,
            &format!(
                "{caverns_ruins}, {links_2}, {}, {}",
                fauna_for("surface"),
                fauna_for("caverns")
            ),
        ),
        &paths,
        classes,
        scans,
    )
    .err()
    .expect("ruins stage on caverns must be rejected");
    assert!(
        err.contains("ruins stage is only allowed on surface level 'surface', not 'caverns'"),
        "unexpected error: {err}"
    );
}

#[test]
fn rev195c_section35_duplicates_ore_before_terrain_and_band_gated_rivers() {
    let (paths, classes, scans) = minimal_classic_env();
    let fauna_surf = r#"{"stage": "fauna", "level": "surface", "mode": "classic", "chance": "mob_chance_mult", "upgrade": {"chance": "mob_upgrade"}, "megafauna": {"bands": [1, 2]}, "spawners": {"budget": [3, 3, 3]}, "anomalies": {"budget": [1, 2, 3], "list": []}}"#;
    let ore_stage = r#"{"stage": "ore", "level": "surface", "chance": [8, 12, 16], "profile": {"/obj/ore/iron": [10, 10, 10]}, "spread": {"/obj/ore/iron": 20}, "walls": {"/turf/closed/rock": {"specials": [["/turf/closed/special_a", 4]]}}}"#;
    let dock_stage = r#"{"stage": "dock_strip", "level": "surface", "rows": 4}"#;
    let rivers_stage = r#"{"stage": "rivers", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}"#;

    // Duplicate terrain, ore, dock_strip, rivers, and fauna stages on one level.
    let err = try_decode_classic(
        &minimal_classic_doc(
            r#"["surface"]"#,
            &format!("{}, {fauna_surf}", terrain_stage_json("surface")),
        ),
        &paths,
        classes.clone(),
        scans.clone(),
    )
    .err()
    .expect("duplicate terrain must be rejected");
    assert!(
        err.contains("duplicate terrain stage on level 'surface'"),
        "unexpected error: {err}"
    );

    for (label, extra, expected) in [
        (
            "duplicate ore",
            format!("{ore_stage}, {ore_stage}, {fauna_surf}"),
            "duplicate ore stage on level 'surface'",
        ),
        (
            "duplicate dock_strip",
            format!("{dock_stage}, {dock_stage}, {fauna_surf}"),
            "duplicate dock_strip stage on level 'surface'",
        ),
        (
            "duplicate rivers",
            format!("{rivers_stage}, {rivers_stage}, {fauna_surf}"),
            "duplicate rivers stage on level 'surface'",
        ),
        (
            "duplicate fauna",
            format!("{fauna_surf}, {fauna_surf}"),
            "duplicate fauna stage on level 'surface'",
        ),
    ] {
        let err = try_decode_classic(
            &minimal_classic_doc(r#"["surface"]"#, &extra),
            &paths,
            classes.clone(),
            scans.clone(),
        )
        .err()
        .unwrap_or_else(|| panic!("{label} must be rejected"));
        assert!(
            err.contains(expected),
            "expected '{expected}' for {label}, got: {err}"
        );
    }

    // Ore before terrain must be rejected.
    let doc_ore_first = format!(
        r#"{{
      "recipe": 1,
      "name": "/datum/planet/test",
      "sizes": {{"min": 16, "max": 255}},
      "levels": ["surface"],
      "params": {{"mob_chance_mult": [1, 1.3, 1.6], "mob_upgrade": [0, 20, 40]}},
      "kinds": {{"surface": "turfs"}},
      "areas": {{"surface": "/area/surface", "cave": "/area/cave"}},
      "biomes": {{
        "surface": {{"key": "/datum/biome/surface", "open": [["/turf/open/floor", 1]]}},
        "cave": {{"key": "/datum/biome/cave", "open": [["/turf/open/floor", 1]], "closed": [["/turf/closed/rock", 1]]}}
      }},
      "stages": [{ore_stage}, {}, {fauna_surf}]
    }}"#,
        terrain_stage_json("surface")
    );
    let err = try_decode_classic(&doc_ore_first, &paths, classes.clone(), scans.clone())
        .err()
        .expect("ore before terrain must be rejected");
    assert!(
        err.contains("ore requires terrain first on level 'surface'"),
        "unexpected error: {err}"
    );

    // Band-gated rivers (`when: "band == 2"`): band 0 has 0 river cells and matches old route
    // with rivers = None; band 2 has >0 river cells and matches old route with rivers = Some(...).
    let gated_rivers = r#"{"stage": "rivers", "when": "band == 2", "level": "surface", "turf": "/turf/open/lava", "nodes": 4, "spread": 25, "loss": 11, "detour": 20}"#;
    let doc = minimal_classic_doc(
        r#"["surface"]"#,
        &format!("{gated_rivers}, {fauna_surf}"),
    );
    let recipe = try_decode_classic(&doc, &paths, classes.clone(), scans).unwrap();
    let ctx = recipe.classic.as_ref().unwrap();
    assert_eq!(ctx.rivers_bands, [false, false, true]);

    let floor = paths["/turf/open/floor"].1;
    let rock = paths["/turf/closed/rock"].1;
    let lava = paths["/turf/open/lava"].1;
    let b_surf = paths["/datum/biome/surface"].1;
    let b_cave = paths["/datum/biome/cave"].1;
    let mut base_spec = PlanetSpecV2::new(PlanetSpec {
        v: 2,
        name: "/datum/planet/test".into(),
        mountain_height: 0.5,
        perlin_zoom: 25.,
        heat_shares: vec![20., 20., 20., 5., 15., 20.],
        cave_heat_shares: vec![25.; 4],
        humidity_shares: vec![20.; 5],
        ca: CaParams {
            initial_closed_chance: 45,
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
        overworld: vec![vec![0; 5]; 6],
        caves: vec![vec![1; 5]; 4],
    })
    .unwrap();
    base_spec.tile_classes = classes;
    base_spec.bands = ZoneBand::defaults();
    base_spec.population.insert(b_surf, BiomePopulation::default());
    base_spec.population.insert(b_cave, BiomePopulation::default());

    // Band 0: rivers skipped (0 river cells, exact match with rivers = None).
    let p0 = GenParams {
        levels: 1,
        seed: 1042,
        width: 64,
        height: 64,
        band: 0,
    };
    let old0 = emit::generate(&base_spec, &p0, &NoCx(1042)).unwrap();
    let mut out0 = run::generate(&recipe, 64, 64, 0, &NoCx(1042)).unwrap();
    let (rec0, rec0_hash, _, _) =
        encode_classic(&mut out0.layers, ctx, 1042, 0, &NoCx(1042)).unwrap();
    assert_eq!(count_river_cells(&rec0[0]), 0, "band 0 must carve 0 river cells");
    assert_eq!(rec0_hash, old0.hash, "band 0 hash must match old route without rivers");
    assert!(
        old0.levels[0] == rec0[0],
        "band 0 level must match old route without rivers: {}",
        describe_diff(&old0.levels[0], &rec0[0])
    );

    // Band 2: rivers active (>0 river cells, exact match with rivers = Some(...)).
    let mut spec_rivers = base_spec;
    spec_rivers.rivers = Some(crate::engine::planet::spec::RiverSpec {
        turf_type: lava,
        node_count: 4,
        spread_chance: 25.,
        spread_loss: 11.,
        detour_chance: 20.,
        biomes: None,
    });
    let p2 = GenParams {
        levels: 1,
        seed: 1042,
        width: 64,
        height: 64,
        band: 2,
    };
    let old2 = emit::generate(&spec_rivers, &p2, &NoCx(1042)).unwrap();
    let mut out2 = run::generate(&recipe, 64, 64, 2, &NoCx(1042)).unwrap();
    let (rec2, rec2_hash, _, _) =
        encode_classic(&mut out2.layers, ctx, 1042, 2, &NoCx(1042)).unwrap();
    assert!(
        count_river_cells(&rec2[0]) > 0,
        "band 2 must carve river cells"
    );
    assert_eq!(rec2_hash, old2.hash, "band 2 hash must match old route with rivers");
    assert!(
        old2.levels[0] == rec2[0],
        "band 2 level must match old route with rivers: {}",
        describe_diff(&old2.levels[0], &rec2[0])
    );
}

// Stored old-route path-canonical hashes (captured from PreviewPaths::decode + emit::generate)
// across all seven committed game-adapter pairs at sizes 123, 255, 510 and bands 0..=2.
// Because `stack_hash_by_path` hashes every TypeId by its DM path string, these values remain
// reproducible after PreviewPaths / .v2.json are removed in Step 4c and match VM `parse_v2`.
const STORED_OLD_ROUTE_PATH_HASHES: &[(&str, u16, u8, u64, u64)] = &[
    ("lava", 123, 0, 1042, 0xe58de3b45129d872),
    ("lava", 123, 1, 1042, 0x83c9edc54c2316a7),
    ("lava", 123, 2, 1042, 0x23b77b3be789ceb1),
    ("lava", 255, 0, 1042, 0x89011ccc6aa013d6),
    ("lava", 255, 1, 1042, 0x996b34783232faed),
    ("lava", 255, 2, 1042, 0x17b91be3b6ed481e),
    ("lava", 510, 0, 1042, 0xdff7414253d74119),
    ("lava", 510, 1, 1042, 0xfc1367c92a56c565),
    ("lava", 510, 2, 1042, 0xbc5b87e1abdb4064),
    ("lava_big", 123, 0, 1042, 0xe58de3b45129d872),
    ("lava_big", 123, 1, 1042, 0x83c9edc54c2316a7),
    ("lava_big", 123, 2, 1042, 0x23b77b3be789ceb1),
    ("lava_big", 255, 0, 1042, 0x89011ccc6aa013d6),
    ("lava_big", 255, 1, 1042, 0x996b34783232faed),
    ("lava_big", 255, 2, 1042, 0x17b91be3b6ed481e),
    ("lava_big", 510, 0, 1042, 0x512534cbe5c2ae32),
    ("lava_big", 510, 1, 1042, 0x9c5e478de132f54b),
    ("lava_big", 510, 2, 1042, 0xdbee1e0d5d567abc),
    ("snow", 123, 0, 1042, 0x16209da2fb3ea9ae),
    ("snow", 123, 1, 1042, 0x3c38d3a7a5753255),
    ("snow", 123, 2, 1042, 0x51fc69ba7d61e9fc),
    ("snow", 255, 0, 1042, 0x7cca9206d55e5a90),
    ("snow", 255, 1, 1042, 0x865d187a0a246c3d),
    ("snow", 255, 2, 1042, 0x216570f9c1d2def2),
    ("snow", 510, 0, 1042, 0xd01625bcb78b6b87),
    ("snow", 510, 1, 1042, 0x3215759a3833bdb3),
    ("snow", 510, 2, 1042, 0x6e5bb754b85e5238),
    ("snow_big", 123, 0, 1042, 0x16209da2fb3ea9ae),
    ("snow_big", 123, 1, 1042, 0x3c38d3a7a5753255),
    ("snow_big", 123, 2, 1042, 0x51fc69ba7d61e9fc),
    ("snow_big", 255, 0, 1042, 0x7cca9206d55e5a90),
    ("snow_big", 255, 1, 1042, 0x865d187a0a246c3d),
    ("snow_big", 255, 2, 1042, 0x216570f9c1d2def2),
    ("snow_big", 510, 0, 1042, 0x36c24a807dc1bea7),
    ("snow_big", 510, 1, 1042, 0x4c32e7e3c8bafbaa),
    ("snow_big", 510, 2, 1042, 0x46c3d0a9d341b080),
    ("snow_deep", 123, 0, 1042, 0x36cce2be3f2608f2),
    ("snow_deep", 123, 1, 1042, 0xa17aefdcd00316e8),
    ("snow_deep", 123, 2, 1042, 0x03dc04ce0c155897),
    ("snow_deep", 255, 0, 1042, 0x66e48ef3567a67af),
    ("snow_deep", 255, 1, 1042, 0x66f7b4d6d43a7102),
    ("snow_deep", 255, 2, 1042, 0x8613f84999991e58),
    ("snow_deep", 510, 0, 1042, 0xbffc6208aee4aeac),
    ("snow_deep", 510, 1, 1042, 0x5de7d9749baa9f06),
    ("snow_deep", 510, 2, 1042, 0x0353fca2060ae36b),
    ("beach", 123, 0, 1042, 0xa9124f8dd875a5df),
    ("beach", 123, 1, 1042, 0x150d5b15d3aa13da),
    ("beach", 123, 2, 1042, 0x5b12d226525431be),
    ("beach", 255, 0, 1042, 0x8ec654b037030d4b),
    ("beach", 255, 1, 1042, 0x11f44cf4e310ad0f),
    ("beach", 255, 2, 1042, 0x10bf8a79bdf906f7),
    ("beach", 510, 0, 1042, 0x7cf35b081b481d1b),
    ("beach", 510, 1, 1042, 0x0c8ce16f79345b87),
    ("beach", 510, 2, 1042, 0x9abe1a1b59b2e2db),
    ("jungle", 123, 0, 1042, 0xfc8c331fab321cc2),
    ("jungle", 123, 1, 1042, 0xc9df6c525bcfc16d),
    ("jungle", 123, 2, 1042, 0xae92cf9161aa9546),
    ("jungle", 255, 0, 1042, 0xc759985533cae713),
    ("jungle", 255, 1, 1042, 0xba539f0520bb1710),
    ("jungle", 255, 2, 1042, 0xd876932c013bc483),
    ("jungle", 510, 0, 1042, 0x75935374479e6680),
    ("jungle", 510, 1, 1042, 0xec70e269ee4f7c25),
    ("jungle", 510, 2, 1042, 0xc7a4a47d658d467d),
    ("wasteland", 123, 0, 1042, 0x1faf842ea35d6a76),
    ("wasteland", 123, 1, 1042, 0x09e037cbae939f23),
    ("wasteland", 123, 2, 1042, 0xb5f9b517932bb2cb),
    ("wasteland", 255, 0, 1042, 0x94c4ddd7f12dde19),
    ("wasteland", 255, 1, 1042, 0x1e01321b089200ce),
    ("wasteland", 255, 2, 1042, 0xcfe18c315a52af49),
    ("wasteland", 510, 0, 1042, 0x852aee1f33f9c4e6),
    ("wasteland", 510, 1, 1042, 0x10ac43f0a111ca7b),
    ("wasteland", 510, 2, 1042, 0x11cbc94b9be27cb0),
];

#[test]
fn stored_old_route_path_hashes_all_committed_pairs() {
    let fixtures: BTreeMap<&str, (Fixture, LoadedClassic)> = [
        lava_single_ruins_fixture(),
        lava_fixture(),
        snow_single_fixture(),
        snow_fixture(),
        snow_deep_fixture(),
        beach_fixture(),
        jungle_fixture(),
        wasteland_fixture(),
    ]
    .into_iter()
    .map(|f| {
        let loaded = f.build_recipe();
        (f.name, (f, loaded))
    })
    .collect();

    assert_eq!(STORED_OLD_ROUTE_PATH_HASHES.len(), 8 * 3 * 3);
    for &(name, size, band, seed, expected) in STORED_OLD_ROUTE_PATH_HASHES {
        let (f, loaded) = &fixtures[name];
        let old_path_of = |id: TypeId| -> &str { f.old_path_of(id) };
        let rec_path_of = |id: TypeId| -> &str { loaded.path_of(id) };
        let params = GenParams {
            levels: f.levels,
            seed,
            width: size,
            height: size,
            band,
        };
        let old = emit::generate(&f.spec, &params, &NoCx(seed))
            .unwrap_or_else(|e| panic!("{name} ({size} b{band} s{seed}): old route failed: {e}"));
        let old_ph = stack_hash_by_path(&old.levels, &old_path_of);
        assert_eq!(
            old_ph, expected,
            "{name} ({size} b{band} s{seed}): old-route path hash drifted: got {old_ph:#018x}, expected {expected:#018x}"
        );
        assert!(
            !old.levels[0].plans.ruins.is_empty(),
            "{name} ({size} b{band} s{seed}): expected non-zero ruins"
        );
        if f.levels > 1 {
            assert!(
                !old.levels[0].plans.links.is_empty(),
                "{name} ({size} b{band} s{seed}): expected non-zero stack links"
            );
        }
        // Standalone sidecar recipe route (zero .v2.json input) must match every size 123/255/510.
        let ctx = loaded.recipe.classic.as_ref().unwrap();
        let mut out = run::generate(&loaded.recipe, size, size, band, &NoCx(seed))
            .unwrap_or_else(|e| panic!("{name} ({size} b{band} s{seed}): recipe failed: {e}"));
        let (rec_levels, _, _, _) =
            encode_classic(&mut out.layers, ctx, seed, band, &NoCx(seed)).unwrap();
        let rec_ph = stack_hash_by_path(&rec_levels, &rec_path_of);
        assert_eq!(
            rec_ph, expected,
            "{name} ({size} b{band} s{seed}): sidecar recipe path hash drifted: got {rec_ph:#018x}, expected {expected:#018x}"
        );
    }
}

#[test]
fn sidecar_standalone_rejects_bad_version_and_conflicting_level_classes() {
    let mut bad_ver: Value = serde_json::from_str(EXPORT_LAVA_SIDECAR).unwrap();
    bad_ver["sidecar"] = json!(2);
    let err = LoadedClassic::from_sidecar(EXPORT_LAVA_RECIPE, &bad_ver.to_string())
        .err()
        .expect("unsupported sidecar version must be rejected");
    assert!(
        err.contains("unsupported sidecar version 2"),
        "unexpected error: {err}"
    );

    let mut conflict: Value = serde_json::from_str(EXPORT_SNOW_DEEP_SIDECAR).unwrap();
    let first_turf = conflict["levels"]["caverns"]["classes"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    conflict["levels"]["caverns"]["classes"][&first_turf]["gas"] = json!("co2=99");
    let err = LoadedClassic::from_sidecar(EXPORT_SNOW_DEEP_RECIPE, &conflict.to_string())
        .err()
        .expect("conflicting per-level sidecar tile_classes must be rejected");
    assert!(
        err.contains("conflicting tile class definition across levels"),
        "unexpected error: {err}"
    );
}
